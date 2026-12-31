//! Tests for this fork's defaults: fixed target and build directories and
//! the build-dir garbage collector. The rest of the testsuite runs with
//! `__CARGO_FORK_DEFAULTS_OPT_OUT=1`; these tests remove it.

use std::fs;
use std::path::PathBuf;

use crate::prelude::*;
use cargo_test_support::registry::Package;
use cargo_test_support::{
    Execs, Project, basic_lib_manifest, basic_manifest, git, paths, project, str,
};

fn fork_cargo(p: &Project, args: &str) -> Execs {
    let mut execs = p.cargo(args);
    execs.env_remove("__CARGO_FORK_DEFAULTS_OPT_OUT");
    execs
}

/// The shared build-dir of the `foo` project.
fn shared_build_dir() -> PathBuf {
    let targets = paths::cargo_home().join("targets");
    let mut dirs = fs::read_dir(&targets)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.file_name().unwrap().to_str().unwrap().starts_with("foo-"))
        .collect::<Vec<_>>();
    assert_eq!(dirs.len(), 1, "{dirs:?}");
    dirs.pop().unwrap()
}

#[cargo_test]
fn target_dir_cannot_be_moved() {
    let p = project()
        .file("src/main.rs", "fn main() {}")
        .file(
            ".cargo/config.toml",
            r#"
            [build]
            build-dir = "config-build-dir"
            "#,
        )
        .build();

    fork_cargo(&p, "build --target-dir flag-dir")
        .env("CARGO_TARGET_DIR", "env-dir")
        .with_stderr_data(str![[r#"
[WARNING] ignoring the configured target directory (--target-dir, CARGO_TARGET_DIR, build.target-dir); this cargo always uses `./target`
[WARNING] ignoring the configured build directory (build.build-dir); this cargo always uses `~/.cargo/targets`
[COMPILING] foo v0.0.1 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();

    assert!(p.bin("foo").is_file());
    for dir in ["flag-dir", "env-dir", "config-build-dir"] {
        assert!(!p.root().join(dir).exists(), "{dir} was created");
    }
    assert!(shared_build_dir().join("debug/build").is_dir());
    assert!(!p.root().join("target/debug/build").exists());
}

#[cargo_test]
fn gc_keeps_two_incremental_dirs_per_crate() {
    let p = project().file("src/main.rs", "fn main() {}").build();
    fork_cargo(&p, "build").run();

    let incremental = shared_build_dir().join("debug/incremental");
    for id in ["a", "b", "c", "d"] {
        let dir = incremental.join(format!("bar-{id}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("s-session"), "").unwrap();
    }
    fork_cargo(&p, "build")
        .env("CARGO_BUILD_GC_FREQUENCY", "always")
        .run();

    let left = fs::read_dir(&incremental)
        .unwrap()
        .filter(|e| {
            let name = e.as_ref().unwrap().file_name();
            name.to_str().unwrap().starts_with("bar-")
        })
        .count();
    assert_eq!(left, 2);
}

#[cargo_test]
fn gc_records_build_sizes() {
    let p = project().file("src/main.rs", "fn main() {}").build();
    fork_cargo(&p, "build").run();
    fork_cargo(&p, "build").run();

    let sizes = fs::read_to_string(shared_build_dir().join(".cargo-gc-sizes")).unwrap();
    assert_eq!(sizes.lines().count(), 2, "{sizes}");
}

#[cargo_test]
fn gc_collects_orphan_outputs_and_keeps_live_build() {
    fn backdate_tree(dir: &std::path::Path, time: filetime::FileTime) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                backdate_tree(&path, time);
            } else if meta.is_file() {
                let _ = filetime::set_file_mtime(&path, time);
            }
        }
    }

    let p = project()
        .file("src/main.rs", r#"fn main() { println!("hello"); }"#)
        .build();
    fork_cargo(&p, "build").run();

    let bin = p.bin("foo");
    let pdb = bin.with_extension("pdb");
    let dep = bin.with_extension("d");
    assert!(bin.is_file());
    let had_pdb = pdb.is_file();
    let had_dep = dep.is_file();

    // Plant genuine stale orphan sibling outputs (nlink == 1, no build unit)
    // alongside the live build to prove orphan GC actually ran end-to-end.
    let stale_bin = p.bin("stale_bin");
    let stale_pdb = stale_bin.with_extension("pdb");
    let stale_dep = stale_bin.with_extension("d");
    let stale_bin_dep_target = stale_bin.to_str().unwrap().replace(' ', "\\ ");
    fs::write(&stale_bin, "stale bin").unwrap();
    fs::write(&stale_pdb, "stale pdb").unwrap();
    fs::write(&stale_dep, format!("{stale_bin_dep_target}: src/main.rs\n")).unwrap();

    let now = filetime::FileTime::now().unix_seconds();
    let older_src = filetime::FileTime::from_unix_time(now - 3 * 24 * 3600, 0);
    let old = filetime::FileTime::from_unix_time(now - 2 * 24 * 3600, 0);
    filetime::set_file_mtime(p.root().join("Cargo.toml"), older_src).unwrap();
    filetime::set_file_mtime(p.root().join("src/main.rs"), older_src).unwrap();
    backdate_tree(&shared_build_dir(), old);
    for path in [&bin, &stale_bin, &stale_pdb, &stale_dep] {
        filetime::set_file_mtime(path, old).unwrap();
    }
    if had_pdb {
        filetime::set_file_mtime(&pdb, old).unwrap();
    }
    if had_dep {
        filetime::set_file_mtime(&dep, old).unwrap();
    }

    fork_cargo(&p, "build")
        .env("CARGO_BUILD_GC_FREQUENCY", "always")
        .run();
    assert!(!stale_bin.exists(), "orphan binary was not removed by GC");
    #[cfg(all(target_os = "windows", target_env = "msvc"))]
    assert!(!stale_pdb.exists(), "orphan pdb was not removed by GC");
    #[cfg(not(all(target_os = "windows", target_env = "msvc")))]
    assert!(
        stale_pdb.exists(),
        "unrelated pdb should not be removed on non-msvc targets"
    );
    assert!(!stale_dep.exists(), "orphan dep-info was not removed by GC");
    assert!(bin.is_file(), "live output was removed by build GC");
    if had_pdb {
        assert!(pdb.is_file(), "live pdb was removed by build GC");
    }
    if had_dep {
        assert!(dep.is_file(), "live dep-info was removed by build GC");
    }

    fork_cargo(&p, "run")
        .env("CARGO_BUILD_GC_FREQUENCY", "always")
        .with_stdout_data("hello\n")
        .run();
    assert!(bin.is_file(), "live output was removed during cargo run");
}

#[cargo_test]
fn gc_keeps_build_script_outputs_above_out_dir() {
    let p = project()
        .file(
            "build.rs",
            r#"
            use std::{env, fs, path::PathBuf};

            fn main() {
                println!("cargo:rerun-if-changed=build.rs");
                let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
                // rusty_v8 walks up three levels to write its native archive.
                let obj = out.ancestors().nth(3).unwrap().join("gn_out/obj");
                fs::create_dir_all(&obj).unwrap();
                let generated = obj.join("generated.txt");
                fs::write(&generated, "generated by build.rs").unwrap();
                println!("cargo:rustc-env=GENERATED={}", generated.display());
            }
            "#,
        )
        .file(
            "src/lib.rs",
            r#"
            #[test]
            fn generated_file_is_available() {
                assert_eq!(include_str!(env!("GENERATED")), "generated by build.rs");
            }
            "#,
        )
        .build();

    // The check runs the build script and GC. The test reuses the script's output.
    fork_cargo(&p, "check").env("CARGO_SHARED_DEPS", "0").run();
    fork_cargo(&p, "test").env("CARGO_SHARED_DEPS", "0").run();
}

#[cargo_test]
fn check_and_build_share_registry_dependencies() {
    Package::new("bar", "1.0.0")
        .file("src/lib.rs", "pub fn bar() {}")
        .publish();
    let p = project()
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "foo"
            version = "0.1.0"
            edition = "2015"

            [dependencies]
            bar = "1.0"
            "#,
        )
        .file("src/main.rs", "fn main() { bar::bar(); }")
        .build();

    // `bar` is built, not only checked, so the build below reuses it.
    fork_cargo(&p, "check")
        .with_stderr_data(str![[r#"
[UPDATING] `dummy-registry` index
[LOCKING] 1 package to highest compatible version
[DOWNLOADING] crates ...
[DOWNLOADED] bar v1.0.0 (registry `dummy-registry`)
[COMPILING] bar v1.0.0
[CHECKING] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    fork_cargo(&p, "build")
        .with_stderr_data(str![[r#"
[COMPILING] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();

    // Opting out checks it again.
    fork_cargo(&p, "check")
        .env("CARGO_CHECK_SHARED_DEPS", "0")
        .with_stderr_data(str![[r#"
[CHECKING] bar v1.0.0
[CHECKING] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn registry_dependencies_of_a_patched_crate_are_checked() {
    Package::new("bar", "1.0.0")
        .file("src/lib.rs", "pub struct Bar;")
        .publish();
    Package::new("baz", "1.0.0")
        .dep("bar", "1.0")
        .file("src/lib.rs", "pub fn bar() -> bar::Bar { bar::Bar }")
        .publish();
    Package::new("qux", "1.0.0")
        .file("src/lib.rs", "pub fn qux() {}")
        .publish();
    let p = project()
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "foo"
            version = "0.1.0"
            edition = "2015"

            [dependencies]
            bar = "1.0"
            baz = "1.0"
            qux = "1.0"

            [patch.crates-io]
            bar = { path = "bar" }
            "#,
        )
        .file(
            "src/lib.rs",
            "pub fn bar() -> bar::Bar { qux::qux(); baz::bar() }",
        )
        .file("bar/Cargo.toml", &basic_manifest("bar", "1.0.0"))
        .file("bar/src/lib.rs", "pub struct Bar;")
        .build();

    // `baz` links the patched `bar`, so it is checked against the same `bar`
    // as `foo`; `qux` links nothing local and is still built.
    fork_cargo(&p, "check")
        .with_stderr_data(
            str![[r#"
[UPDATING] `dummy-registry` index
[LOCKING] 3 packages to highest compatible versions
[DOWNLOADING] crates ...
[DOWNLOADED] baz v1.0.0 (registry `dummy-registry`)
[DOWNLOADED] qux v1.0.0 (registry `dummy-registry`)
[CHECKING] bar v1.0.0 ([ROOT]/foo/bar)
[CHECKING] baz v1.0.0
[COMPILING] qux v1.0.0
[CHECKING] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s

"#]]
            .unordered(),
        )
        .run();
    fork_cargo(&p, "build")
        .with_stderr_data(
            str![[r#"
[COMPILING] bar v1.0.0 ([ROOT]/foo/bar)
[COMPILING] baz v1.0.0
[COMPILING] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s

"#]]
            .unordered(),
        )
        .run();
}

/// A git repository `foo` with a library member `bar`, and a worktree of it.
fn repo_with_worktree(main: &str) -> (Project, PathBuf) {
    let p = git::new("foo", |p| {
        p.file(
            "Cargo.toml",
            r#"
            [package]
            name = "foo"
            version = "0.1.0"
            edition = "2015"

            [dependencies]
            bar = { path = "bar" }

            [workspace]
            "#,
        )
        .file("src/main.rs", main)
        .file("bar/Cargo.toml", &basic_lib_manifest("bar"))
        .file("bar/src/lib.rs", "pub fn bar() -> u32 { 1 }")
        .file("bar/tests/t.rs", "#[test] fn t() {}")
    });
    let repo = git2::Repository::open(p.root()).unwrap();
    let worktree = paths::root().join("wt");
    repo.worktree("wt", &worktree, Some(&git2::WorktreeAddOptions::new()))
        .unwrap();
    (p, worktree)
}

#[cargo_test]
fn clones_of_one_remote_share_a_build_dir() {
    let (p, _wt) = repo_with_worktree("fn main() { println!(\"{}\", bar::bar()); }");
    let upstream = p.root().to_str().unwrap().to_owned();
    // Two clones of the same remote, each with its own `.git`, as a tool
    // cloning a repository into every worktree would make.
    let clones = ["clone-a", "clone-b"].map(|name| {
        let dir = paths::root().join(name);
        let repo = git2::Repository::clone(&upstream, &dir).unwrap();
        repo.remote_set_url("origin", "git@example.com:org/foo.git")
            .unwrap();
        dir
    });
    git2::Repository::open(&clones[1])
        .unwrap()
        .remote_set_url("origin", "https://example.com/org/foo")
        .unwrap();

    fork_cargo(&p, "build")
        .cwd(&clones[0])
        .with_stderr_data(str![[r#"
[COMPILING] bar v0.5.0 ([ROOT]/clone-a/bar)
[COMPILING] foo v0.1.0 ([ROOT]/clone-a)
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    // Same files in the other clone: nothing to build.
    fork_cargo(&p, "build")
        .cwd(&clones[1])
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    shared_build_dir();
    assert!(
        clones[1]
            .join(format!("target/debug/foo{}", std::env::consts::EXE_SUFFIX))
            .is_file()
    );
}

#[cargo_test]
fn gc_preserves_queued_units_in_another_worktree() {
    use std::process::{Child, Command, Output, Stdio};

    struct Build {
        child: Option<Child>,
        stdout: PathBuf,
        stderr: PathBuf,
    }

    impl Build {
        fn spawn(mut command: Command, name: &str) -> Self {
            let stdout = paths::root().join(format!("{name}.stdout"));
            let stderr = paths::root().join(format!("{name}.stderr"));
            command
                .stdout(Stdio::from(fs::File::create(&stdout).unwrap()))
                .stderr(Stdio::from(fs::File::create(&stderr).unwrap()));
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                command.process_group(0);
            }
            Self {
                child: Some(command.spawn().unwrap()),
                stdout,
                stderr,
            }
        }

        fn wait(mut self) -> Output {
            let status =
                cargo_test_support::retry(600, || self.child.as_mut().unwrap().try_wait().unwrap());
            self.child.take();
            Output {
                status,
                stdout: fs::read(&self.stdout).unwrap(),
                stderr: fs::read(&self.stderr).unwrap(),
            }
        }
    }

    impl Drop for Build {
        fn drop(&mut self) {
            if let Some(child) = &mut self.child {
                #[cfg(unix)]
                unsafe {
                    libc::kill(-(child.id() as i32), libc::SIGKILL);
                }
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    let (p, wt) = repo_with_worktree("fn main() { println!(\"{}\", bar::bar()); }");
    let script = r#"
        fn main() {
            if let Some(dir) = std::env::var_os("BARRIER_DIR") {
                let dir = std::path::PathBuf::from(dir);
                std::fs::write(dir.join("ready"), "").unwrap();
                let start = std::time::Instant::now();
                while !dir.join("release").exists() {
                    assert!(start.elapsed().as_secs() < 60, "barrier timed out");
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
        }
    "#;
    fs::write(p.root().join("bar/build.rs"), script).unwrap();
    fs::write(wt.join("bar/build.rs"), script).unwrap();
    fs::write(wt.join("bar/src/lib.rs"), "pub fn bar() -> u32 { 2 }").unwrap();
    let barrier = paths::root().join("barrier");
    fs::create_dir(&barrier).unwrap();

    let mut first = Build::spawn(
        fork_cargo(&p, "build -j1")
            .env("BARRIER_DIR", &barrier)
            .build_command(),
        "first",
    );
    cargo_test_support::retry(600, || {
        assert!(
            first.child.as_mut().unwrap().try_wait().unwrap().is_none(),
            "build exited before barrier"
        );
        barrier.join("ready").exists().then_some(())
    });

    // All units are prepared, but foo's dirty job has released its unit lock
    // while it waits for bar's build script. Collect from the other worktree.
    let second = Build::spawn(
        fork_cargo(&p, "build -p bar")
            .cwd(&wt)
            .env("CARGO_BUILD_GC_FREQUENCY", "always")
            .env("CARGO_BUILD_GC_MAX_UNUSED", "0 seconds")
            .env("CARGO_BUILD_GC_MAX_SIZE", "0")
            .build_command(),
        "second",
    );
    let second = second.wait();
    fs::write(barrier.join("release"), "").unwrap();
    let first = first.wait();
    cargo_test_support::execs().run_output(&second);
    cargo_test_support::execs().run_output(&first);
    assert!(p.bin("foo").is_file());
}

#[cargo_test]
fn worktrees_share_workspace_units() {
    let (p, wt) = repo_with_worktree("fn main() { println!(\"{}\", bar::bar()); }");
    fork_cargo(&p, "build")
        .with_stderr_data(str![[r#"
[COMPILING] bar v0.5.0 ([ROOT]/foo/bar)
[COMPILING] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();

    // Same files: nothing to build.
    fork_cargo(&p, "build")
        .cwd(&wt)
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();

    // An edit in one worktree leaves the other one's units alone.
    fs::write(wt.join("bar/src/lib.rs"), "pub fn bar() -> u32 { 2 }").unwrap();
    fork_cargo(&p, "run")
        .cwd(&wt)
        .with_stdout_data("2\n")
        .with_stderr_data(str![[r#"
[COMPILING] bar v0.5.0 ([ROOT]/wt/bar)
[COMPILING] foo v0.1.0 ([ROOT]/wt)
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s
[RUNNING] `target/debug/foo[EXE]`

"#]])
        .run();
    fork_cargo(&p, "run")
        .with_stdout_data("1\n")
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s
[RUNNING] `target/debug/foo[EXE]`

"#]])
        .run();

    // Going back to earlier files reuses their units.
    fs::write(wt.join("bar/src/lib.rs"), "pub fn bar() -> u32 { 1 }").unwrap();
    fork_cargo(&p, "run")
        .cwd(&wt)
        .with_stdout_data("1\n")
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s
[RUNNING] `target/debug/foo[EXE]`

"#]])
        .run();

    // Editing a test only rebuilds that test.
    fs::write(wt.join("bar/tests/t.rs"), "#[test] fn t2() {}").unwrap();
    fork_cargo(&p, "build")
        .cwd(&wt)
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();

    // Opting out keeps the checkout in the hash.
    fork_cargo(&p, "build")
        .cwd(&wt)
        .env("CARGO_SHARE_WORKSPACE_UNITS", "0")
        .with_stderr_data(str![[r#"
[COMPILING] bar v0.5.0 ([ROOT]/wt/bar)
[COMPILING] foo v0.1.0 ([ROOT]/wt)
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

/// Writes `file` in both checkouts.
fn write_both(p: &Project, wt: &std::path::Path, file: &str, contents: &str) {
    fs::write(p.root().join(file), contents).unwrap();
    fs::write(wt.join(file), contents).unwrap();
}

#[cargo_test]
fn worktrees_share_path_independent_build_scripts() {
    let (p, wt) = repo_with_worktree("fn main() { println!(\"{}\", bar::DATA); }");
    // Watches a file outside its package by absolute path, as scripts
    // joining `CARGO_MANIFEST_DIR` do.
    let script = r#"
        fn main() {
            let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
            let data = std::path::Path::new(&dir).join("../data.txt");
            println!("cargo:rerun-if-changed={}", data.display());
            let data = std::fs::read_to_string(&data).unwrap();
            println!("cargo:rustc-env=DATA={}", data.trim());
        }
    "#;
    write_both(&p, &wt, "bar/build.rs", script);
    write_both(
        &p,
        &wt,
        "bar/src/lib.rs",
        "pub const DATA: &str = env!(\"DATA\");",
    );
    write_both(&p, &wt, "data.txt", "1");
    fork_cargo(&p, "build")
        .with_stderr_data(str![[r#"
[COMPILING] bar v0.5.0 ([ROOT]/foo/bar)
[COMPILING] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();

    // Same files: the other worktree reuses the run, bar and foo.
    fork_cargo(&p, "run")
        .cwd(&wt)
        .with_stdout_data("1\n")
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s
[RUNNING] `target/debug/foo[EXE]`

"#]])
        .run();

    // Collecting from one worktree keeps what the other uses.
    fork_cargo(&p, "build")
        .cwd(&wt)
        .env("CARGO_BUILD_GC_FREQUENCY", "always")
        .env("CARGO_BUILD_GC_MAX_UNUSED", "0 seconds")
        .env("CARGO_BUILD_GC_MAX_SIZE", "0")
        .run();
    fork_cargo(&p, "build")
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();

    // A watched file that differs gets units of its own: neither worktree
    // rebuilds the other's.
    fs::write(wt.join("data.txt"), "2").unwrap();
    fork_cargo(&p, "run")
        .cwd(&wt)
        .with_stdout_data("2\n")
        .with_stderr_data(str![[r#"
[COMPILING] bar v0.5.0 ([ROOT]/wt/bar)
[COMPILING] foo v0.1.0 ([ROOT]/wt)
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s
[RUNNING] `target/debug/foo[EXE]`

"#]])
        .run();
    fork_cargo(&p, "run")
        .with_stdout_data("1\n")
        .with_stderr_data(NOTHING_TO_COMPILE)
        .run();
    fork_cargo(&p, "run")
        .cwd(&wt)
        .with_stdout_data("2\n")
        .with_stderr_data(NOTHING_TO_COMPILE)
        .run();

    // The same files again: the same units again.
    fs::write(wt.join("data.txt"), "1").unwrap();
    fork_cargo(&p, "run")
        .cwd(&wt)
        .with_stdout_data("1\n")
        .with_stderr_data(NOTHING_TO_COMPILE)
        .run();
}

#[cargo_test]
fn worktrees_keep_build_scripts_naming_the_checkout() {
    let (p, wt) = repo_with_worktree("fn main() { println!(\"{}\", bar::ROOT); }");
    let script = r#"
        fn main() {
            println!("cargo:rerun-if-changed=build.rs");
            let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
            println!("cargo:rustc-env=ROOT={dir}");
        }
    "#;
    write_both(&p, &wt, "bar/build.rs", script);
    write_both(
        &p,
        &wt,
        "bar/src/lib.rs",
        "pub const ROOT: &str = env!(\"ROOT\");",
    );
    fork_cargo(&p, "run")
        .with_stdout_data("[ROOT]/foo/bar\n")
        .run();
    fork_cargo(&p, "run")
        .with_stdout_data("[ROOT]/foo/bar\n")
        .with_stderr_data(NOTHING_TO_COMPILE)
        .run();

    fork_cargo(&p, "run")
        .cwd(&wt)
        .with_stdout_data("[ROOT]/wt/bar\n")
        .with_stderr_data(str![[r#"
[COMPILING] bar v0.5.0 ([ROOT]/wt/bar)
[COMPILING] foo v0.1.0 ([ROOT]/wt)
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s
[RUNNING] `target/debug/foo[EXE]`

"#]])
        .run();
    fork_cargo(&p, "build")
        .cwd(&wt)
        .env("CARGO_BUILD_GC_FREQUENCY", "always")
        .run();
    fork_cargo(&p, "run")
        .with_stdout_data("[ROOT]/foo/bar\n")
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s
[RUNNING] `target/debug/foo[EXE]`

"#]])
        .run();

    // Once the script stops naming it, the worktrees share the crate again.
    let script = r#"
        fn main() {
            println!("cargo:rerun-if-changed=build.rs");
            println!("cargo:rustc-env=ROOT=none");
        }
    "#;
    write_both(&p, &wt, "bar/build.rs", script);
    fork_cargo(&p, "run").with_stdout_data("none\n").run();
    fork_cargo(&p, "run")
        .cwd(&wt)
        .with_stdout_data("none\n")
        .with_stderr_data(NOTHING_TO_COMPILE)
        .run();
}

/// An environment variable a script watches may differ between worktrees too.
#[cargo_test]
fn worktrees_with_other_variables_keep_their_build_scripts() {
    let (p, wt) = repo_with_worktree("fn main() { println!(\"{}\", bar::V); }");
    let script = r#"
        fn main() {
            println!("cargo:rerun-if-env-changed=BAR_V");
            println!("cargo:rustc-env=V={}", std::env::var("BAR_V").unwrap());
        }
    "#;
    write_both(&p, &wt, "bar/build.rs", script);
    write_both(
        &p,
        &wt,
        "bar/src/lib.rs",
        "pub const V: &str = env!(\"V\");",
    );
    let run = |dir: &std::path::Path, v: &str| {
        let mut run = fork_cargo(&p, "run");
        run.cwd(dir)
            .env("BAR_V", v)
            .with_stdout_data(format!("{v}\n"));
        run
    };
    run(&p.root(), "1").run();
    run(&wt, "2").run();
    run(&p.root(), "1")
        .with_stderr_data(NOTHING_TO_COMPILE)
        .run();
    run(&wt, "2").with_stderr_data(NOTHING_TO_COMPILE).run();
    run(&wt, "1").with_stderr_data(NOTHING_TO_COMPILE).run();
}

/// The output of a `cargo run` that compiles nothing.
const NOTHING_TO_COMPILE: &str = "\
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s
[RUNNING] `target/debug/foo[EXE]`
";

/// Cargo runs a script that watches a missing file on every build, so its
/// output must not reach another worktree.
#[cargo_test]
fn worktrees_do_not_share_build_scripts_watching_a_missing_file() {
    let (p, wt) = repo_with_worktree("fn main() { println!(\"{}\", bar::V); }");
    let script = r#"
        fn main() {
            println!("cargo:rerun-if-changed=../missing.txt");
            let v = std::fs::read_to_string("../v.txt").unwrap();
            println!("cargo:rustc-env=V={}", v.trim());
        }
    "#;
    write_both(&p, &wt, "bar/build.rs", script);
    write_both(
        &p,
        &wt,
        "bar/src/lib.rs",
        "pub const V: &str = env!(\"V\");",
    );
    fs::write(p.root().join("v.txt"), "main").unwrap();
    fs::write(wt.join("v.txt"), "wt").unwrap();
    fork_cargo(&p, "run").with_stdout_data("main\n").run();
    fork_cargo(&p, "run").with_stdout_data("main\n").run();
    fork_cargo(&p, "run")
        .cwd(&wt)
        .with_stdout_data("wt\n")
        .run();
    fork_cargo(&p, "run").with_stdout_data("main\n").run();
}

/// What a script learns from Git is about its checkout, though in a linked
/// worktree the files it watches are outside of it.
#[cargo_test]
fn worktrees_do_not_share_build_scripts_watching_git() {
    let (p, wt) = repo_with_worktree("fn main() { println!(\"{}\", bar::HEAD); }");
    let script = r#"
        fn main() {
            let git = std::path::PathBuf::from(std::fs::read_to_string("../git-dir.txt").unwrap());
            println!("cargo:rerun-if-changed={}", git.join("HEAD").display());
            let head = std::fs::read_to_string(git.join("HEAD")).unwrap();
            println!("cargo:rustc-env=HEAD={}", head.trim());
        }
    "#;
    write_both(&p, &wt, "bar/build.rs", script);
    write_both(
        &p,
        &wt,
        "bar/src/lib.rs",
        "pub const HEAD: &str = env!(\"HEAD\");",
    );
    let wt2 = paths::root().join("wt2");
    let repo = git2::Repository::open(p.root()).unwrap();
    repo.worktree("wt2", &wt2, Some(&git2::WorktreeAddOptions::new()))
        .unwrap();
    for file in ["bar/build.rs", "bar/src/lib.rs"] {
        fs::copy(p.root().join(file), wt2.join(file)).unwrap();
    }
    for dir in [&wt, &wt2] {
        let git_dir = git2::Repository::open(dir).unwrap().path().to_owned();
        fs::write(dir.join("git-dir.txt"), git_dir.to_str().unwrap()).unwrap();
    }
    for (dir, head) in [(&wt, "wt"), (&wt2, "wt2"), (&wt, "wt")] {
        fork_cargo(&p, "run")
            .cwd(dir)
            .with_stdout_data(format!("ref: refs/heads/{head}\n"))
            .run();
    }
}

/// `build.rs` itself compiled with the checkout's path.
#[cargo_test]
fn worktrees_keep_build_scripts_compiled_with_the_checkout() {
    let (p, wt) = repo_with_worktree("fn main() { println!(\"{}\", bar::DATA); }");
    let script = r#"
        fn main() {
            let data = concat!(env!("CARGO_MANIFEST_DIR"), "/data.txt");
            println!("cargo:rerun-if-changed={data}");
            println!("cargo:rustc-env=DATA={}", std::fs::read_to_string(data).unwrap());
        }
    "#;
    write_both(&p, &wt, "bar/build.rs", script);
    write_both(&p, &wt, "bar/data.txt", "1");
    write_both(
        &p,
        &wt,
        "bar/src/lib.rs",
        "pub const DATA: &str = env!(\"DATA\");",
    );
    fork_cargo(&p, "build").run();
    fork_cargo(&p, "build").cwd(&wt).run();
    for dir in [&p.root(), &wt] {
        fork_cargo(&p, "run")
            .cwd(dir)
            .with_stdout_data("1\n")
            .with_stderr_data(NOTHING_TO_COMPILE)
            .run();
    }
}

/// Generated code often holds paths as string literals, with `\` escaped or
/// written as `/`.
#[cargo_test]
fn worktrees_do_not_share_generated_code_naming_the_checkout() {
    let (p, wt) = repo_with_worktree("fn main() { println!(\"{}\", bar::DATA); }");
    let script = r##"
        fn main() {
            println!("cargo:rerun-if-changed=build.rs");
            let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
            let data = std::path::Path::new(&dir).join("data.txt");
            let data = if cfg!(feature = "slashes") {
                format!("{:?}", data.to_str().unwrap().replace('\\', "/"))
            } else {
                format!("{data:?}")
            };
            let out = std::env::var("OUT_DIR").unwrap();
            std::fs::write(
                std::path::Path::new(&out).join("gen.rs"),
                format!("pub const DATA: &str = include_str!({data});"),
            )
            .unwrap();
        }
    "##;
    let manifest = format!("{}\n[features]\nslashes = []\n", basic_lib_manifest("bar"));
    write_both(&p, &wt, "bar/Cargo.toml", &manifest);
    write_both(&p, &wt, "bar/build.rs", script);
    write_both(
        &p,
        &wt,
        "bar/src/lib.rs",
        "include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));",
    );
    fs::write(p.root().join("bar/data.txt"), "main").unwrap();
    fs::write(wt.join("bar/data.txt"), "main").unwrap();
    for args in ["run", "run --features bar/slashes"] {
        fork_cargo(&p, args).with_stdout_data("main\n").run();
        fork_cargo(&p, args)
            .cwd(&wt)
            .with_stderr_contains("[COMPILING] bar v0.5.0 ([ROOT]/wt/bar)")
            .with_stdout_data("main\n")
            .run();
    }
}

#[cargo_test]
fn worktrees_share_incremental_caches() {
    let (p, wt) = repo_with_worktree("fn main() { bar::bar(); }");
    fork_cargo(&p, "build").env("CARGO_INCREMENTAL", "1").run();
    fs::write(wt.join("bar/src/lib.rs"), "pub fn bar() -> u32 { 2 }").unwrap();
    let mut build = fork_cargo(&p, "build");
    build
        .cwd(&wt)
        .env("CARGO_INCREMENTAL", "1")
        .arg("-v")
        .with_stderr_contains("[..] -Zremap-cwd-prefix=.[..]");
    if cfg!(any(unix, windows)) {
        // rustc writes through a link that stays the same across edits.
        build.with_stderr_contains(
            "[..]--out-dir [ROOT]/home/.cargo/targets/foo-[..]/debug/.out/bar-[..]",
        );
    }
    if !cargo_test_support::is_nightly() {
        build.with_stderr_contains("[..] -Zallow-features= [..]");
    }
    build.run();

    let bar_dirs = fs::read_dir(shared_build_dir().join("debug/incremental"))
        .unwrap()
        .filter(|e| {
            let name = e.as_ref().unwrap().file_name();
            name.to_str().unwrap().starts_with("bar-")
        })
        .count();
    assert_eq!(bar_dirs, 1);
}

/// The object files in the incremental cache of `krate`. rustc hard links the
/// ones it reuses into the next session, so they keep their inode.
#[cfg(target_os = "linux")]
fn incremental_objects(krate: &str) -> std::collections::BTreeSet<u64> {
    use std::os::unix::fs::MetadataExt;
    let incremental = shared_build_dir().join("debug/incremental");
    glob::glob(&format!("{}/{krate}-*/*/*.o", incremental.display()))
        .unwrap()
        .map(|path| fs::metadata(path.unwrap()).unwrap().ino())
        .collect()
}

/// `bar` depends on `baz`, and its tests on `bar` itself, and all have enough
/// modules for several codegen units.
#[cfg(target_os = "linux")]
fn repo_with_tests_of_a_library() -> Project {
    let modules = |body: &str| {
        (0..8)
            .map(|i| {
                format!("pub mod m{i} {{ #[inline(never)] pub fn f() -> u32 {{ {body} }} }}\n")
            })
            .collect::<String>()
    };
    git::new("foo", |p| {
        p.file(
            "Cargo.toml",
            r#"
            [workspace]
            members = ["bar", "baz", "mac"]
            "#,
        )
        .file(
            "bar/Cargo.toml",
            r#"
            [package]
            name = "bar"
            version = "0.1.0"
            edition = "2021"

            [features]
            extra = []

            [dependencies]
            baz = { path = "../baz" }

            [dev-dependencies]
            bar = { path = ".", features = ["extra"] }
            "#,
        )
        .file(
            "bar/src/lib.rs",
            &format!("{}#[test] fn t() {{}}\n", modules("baz::baz()")),
        )
        .file(
            "bar/tests/t.rs",
            &format!(
                "{}#[test] fn t() {{ assert_eq!(m0::f(), EXPECTED) }}\nconst EXPECTED: u32 = 1;",
                modules("bar::m0::f()")
            ),
        )
        .file(
            "baz/Cargo.toml",
            r#"
            [package]
            name = "baz"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            mac = { path = "../mac" }
            "#,
        )
        .file(
            "baz/src/lib.rs",
            "#[inline(never)] pub fn baz() -> u32 { mac::one!() }",
        )
        .file(
            "mac/Cargo.toml",
            r#"
            [package]
            name = "mac"
            version = "0.1.0"
            edition = "2021"

            [lib]
            proc-macro = true
            "#,
        )
        .file(
            "mac/src/lib.rs",
            r#"
            #[proc_macro]
            pub fn one(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
                "1".parse().unwrap()
            }
            "#,
        )
    })
}

// rustc looks at where a library is in every codegen unit of an executable
// with debuginfo, on targets that embed debugger scripts.
#[cfg(target_os = "linux")]
#[cargo_test]
fn tests_are_not_codegened_again_after_an_edit_below() {
    let p = repo_with_tests_of_a_library();
    let test = |args: &str| {
        fork_cargo(&p, args)
            .env("CARGO_INCREMENTAL", "1")
            .env("CARGO_PROFILE_DEV_DEBUG", "1")
            .run()
    };
    test("test -p bar --no-run");
    let unit_tests = incremental_objects("bar");
    let integration_tests = incremental_objects("t");
    assert!(unit_tests.len() >= 16, "{unit_tests:?}");
    assert!(integration_tests.len() >= 8, "{integration_tests:?}");

    // A direct and an indirect dependency, and a proc macro.
    for (file, contents) in [
        (
            "bar/src/lib.rs",
            p.read_file("bar/src/lib.rs")
                .replacen("{ baz::baz() }", "{ baz::baz() + 1 }", 1),
        ),
        (
            "baz/src/lib.rs",
            "#[inline(never)] pub fn baz() -> u32 { mac::one!() + 1 }".to_string(),
        ),
        (
            "mac/src/lib.rs",
            p.read_file("mac/src/lib.rs").replace("\"1\"", "\"2\""),
        ),
    ] {
        let unit_tests = incremental_objects("bar");
        let integration_tests = incremental_objects("t");
        p.change_file(file, &contents);
        test("test -p bar --no-run");
        // The lib and its tests each codegen the edited module, and the tests
        // their list of tests.
        let again = incremental_objects("bar").difference(&unit_tests).count();
        assert!(again <= 4, "{file}: {again} of {}", unit_tests.len());
        let again = incremental_objects("t")
            .difference(&integration_tests)
            .count();
        assert_eq!(again, 0, "{file}: of {}", integration_tests.len());

        // No link keeps a library in use whose unit is gone.
        let out_links = shared_build_dir().join("debug/.out");
        for list in glob::glob(&format!("{}/*.deps/.cargo-linked", out_links.display())).unwrap() {
            let list = fs::read_to_string(list.unwrap()).unwrap();
            let files: Vec<PathBuf> = serde_json::from_str(&list).unwrap();
            assert!(!files.is_empty());
            for file in files {
                assert!(file.exists(), "{}", file.display());
            }
        }
    }

    // The tests run what was built last: 2 (macro) + 1 (baz) + 1 (bar).
    p.change_file(
        "bar/tests/t.rs",
        &p.read_file("bar/tests/t.rs").replace("u32 = 1", "u32 = 4"),
    );
    test("test -p bar");
}

#[cargo_test]
fn stable_crates_cannot_use_features() {
    if cargo_test_support::is_nightly() {
        return;
    }
    let (p, _wt) = repo_with_worktree("#![feature(rustc_attrs)] fn main() {}");
    fork_cargo(&p, "build")
        .with_status(101)
        .with_stderr_contains(
            "[..]the feature `rustc_attrs` is not in the list of allowed features",
        )
        .run();
}

#[cargo_test]
fn crates_reading_their_path_are_not_shared() {
    let (p, wt) = repo_with_worktree(
        "fn main() { bar::bar(); println!(\"{}\", env!(\"CARGO_MANIFEST_DIR\")); }",
    );
    fork_cargo(&p, "run")
        .with_stdout_data(str![[r#"
[ROOT]/foo

"#]])
        .run();
    fork_cargo(&p, "run")
        .cwd(&wt)
        .with_stdout_data(str![[r#"
[ROOT]/wt

"#]])
        .with_stderr_data(str![[r#"
[COMPILING] foo v0.1.0 ([ROOT]/wt)
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s
[RUNNING] `target/debug/foo[EXE]`

"#]])
        .run();
}

#[cargo_test]
fn self_update_needs_a_release_build() {
    let p = project().file("src/lib.rs", "").build();
    fork_cargo(&p, "self-update")
        .with_status(101)
        .with_stderr_data(str![[r#"
[ERROR] this cargo is not a release build of huacnlee/cargo; install a release with `curl -fsSL https://huacnlee.github.io/cargo/install.sh | sh` (Windows: `irm https://huacnlee.github.io/cargo/install.ps1 | iex`)

"#]])
        .run();
}

/// Cargos build the same two shared registry crates in opposite orders.
/// Each holds a shared lock on the crate it built until it exits, so neither
/// may block on an exclusive lock for the other's crate: that deadlocked.
#[cargo_test]
fn parallel_builds_of_shared_deps_do_not_deadlock() {
    // Each Cargo must also reuse the runs of the build scripts, whatever they
    // watch: a missing file makes `b` dirty in every build.
    let watched = [
        (
            "a",
            r#"
            println!("cargo::rerun-if-changed=build.rs");
            println!("cargo::rerun-if-env-changed=SETTING");
            "#,
        ),
        ("b", r#"println!("cargo::rerun-if-changed=missing");"#),
    ];
    for (name, watched) in watched {
        Package::new(name, "1.0.0")
            .file("src/lib.rs", "")
            // Keeps each Cargo busy long enough for the other to plan
            // this crate as dirty too.
            .file(
                "build.rs",
                &format!(
                    "fn main() {{ \
                         std::thread::sleep(std::time::Duration::from_secs(2)); \
                         {watched} \
                     }}"
                ),
            )
            .publish();
    }
    // `first` is built first: more units depend on it.
    let project_with = |dir: &str, first: &str| {
        project()
            .at(dir)
            .file(
                "Cargo.toml",
                &format!(
                    r#"
                    [package]
                    name = "{dir}"
                    version = "0.1.0"
                    edition = "2015"

                    [dependencies]
                    a = "1.0"
                    b = "1.0"
                    up1 = {{ path = "up1" }}
                    up2 = {{ path = "up2" }}
                    "#
                ),
            )
            .file("src/lib.rs", "")
            .file(
                "up1/Cargo.toml",
                &format!(
                    "[package]\nname = \"up1\"\nversion = \"0.1.0\"\nedition = \"2015\"\n\
                     [dependencies]\n{first} = \"1.0\"\n"
                ),
            )
            .file("up1/src/lib.rs", "")
            .file(
                "up2/Cargo.toml",
                &format!(
                    "[package]\nname = \"up2\"\nversion = \"0.1.0\"\nedition = \"2015\"\n\
                     [dependencies]\nup1 = {{ path = \"../up1\" }}\n"
                ),
            )
            .file("up2/src/lib.rs", "")
            .build()
    };
    let one = project_with("one", "a");
    let two = project_with("two", "b");
    let three = project_with("three", "a");
    for p in [&one, &two, &three] {
        fork_cargo(p, "fetch").run();
    }

    let builds = [&one, &two, &three].map(|p| (p, fork_cargo(p, "build -j1")));
    build_in_parallel(builds);
}

/// Cargos that build the same shared crates for the first time at once run
/// each build script one at a time in one `OUT_DIR`: another run would
/// overwrite files the first, or the crate built from it, reads.
#[cargo_test]
fn parallel_builds_run_a_shared_build_script_one_at_a_time() {
    // What the script watches decides its fingerprint after the run.
    let crates = [
        ("a", ""),
        (
            "b",
            r#"
            println!("cargo::rerun-if-changed=build.rs");
            println!("cargo::rerun-if-env-changed=SETTING");
            "#,
        ),
        // Dirty in every build.
        ("c", r#"println!("cargo::rerun-if-changed=missing");"#),
    ];
    for (name, watched) in crates {
        Package::new(name, "1.0.0")
            .file(
                "src/lib.rs",
                r#"include!(concat!(env!("OUT_DIR"), "/value.rs"));"#,
            )
            .file(
                "build.rs",
                &format!(
                    r#"
                    use std::fs;
                    use std::io::Write;
                    use std::path::PathBuf;

                    fn main() {{
                        let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
                        let running = out.join("running");
                        fs::OpenOptions::new().write(true).create_new(true).open(&running)
                            .expect("the script already runs in this OUT_DIR");
                        // Empty for a while, as the output of a C compiler is.
                        let mut value = fs::File::create(out.join("value.rs")).unwrap();
                        std::thread::sleep(std::time::Duration::from_secs(2));
                        value.write_all(b"pub const VALUE: u32 = 1;").unwrap();
                        fs::remove_file(running).unwrap();
                        {watched}
                    }}
                    "#
                ),
            )
            .publish();
    }
    let project_with = |dir: &str| {
        project()
            .at(dir)
            .file(
                "Cargo.toml",
                &format!(
                    "[package]\nname = \"{dir}\"\nversion = \"0.1.0\"\nedition = \"2015\"\n\
                     [dependencies]\na = \"1.0\"\nb = \"1.0\"\nc = \"1.0\"\n"
                ),
            )
            .file(
                "src/main.rs",
                "extern crate a; extern crate b; extern crate c;\n\
                 fn main() { assert_eq!(a::VALUE + b::VALUE + c::VALUE, 3); }",
            )
            .build()
    };
    let projects = ["one", "two", "three"].map(project_with);
    for p in &projects {
        fork_cargo(p, "fetch").run();
    }
    let [one, two, three] = &projects;
    build_in_parallel([one, two, three].map(|p| (p, fork_cargo(p, "build"))));
}

/// Runs `builds` of the projects at the same time and waits for all of them
/// to succeed, or fails the test if they have not after a long time: a
/// deadlock hangs forever.
fn build_in_parallel<const N: usize>(mut builds: [(&Project, Execs); N]) {
    use std::process::Child;
    use std::time::{Duration, Instant};

    let log = |p: &Project| p.root().join("build.log");
    let mut children: Vec<Child> = builds
        .iter_mut()
        .map(|(p, execs)| {
            let mut cmd = execs.build_command();
            cmd.env("CARGO_LOG", "cargo::compiler::locking=trace")
                .stdout(std::process::Stdio::null())
                .stderr(std::fs::File::create(log(p)).unwrap());
            cmd.spawn().unwrap()
        })
        .collect();
    // Loaded CI machines need far more than the ~10s these builds take on an
    // idle one.
    let deadline = Instant::now() + Duration::from_secs(180);
    let mut done = [false; N];
    while !done.iter().all(|d| *d) {
        if Instant::now() > deadline {
            for c in &mut children {
                let _ = c.kill();
            }
            for (p, _) in &builds {
                let log = std::fs::read_to_string(log(p)).unwrap_or_default();
                // The first fingerprint mismatch per unit tells why a Cargo
                // never reuses what another one built.
                let mut seen = cargo_util::collections::HashSet::default();
                eprintln!("--- {} (fingerprint mismatches) ---", p.root().display());
                for line in log.lines() {
                    let Some((_, rest)) = line.split_once("fingerprint of ") else {
                        continue;
                    };
                    let unit = rest.split(" is ").next().unwrap_or_default();
                    if seen.insert(unit.to_owned()) {
                        eprintln!("{line}");
                    }
                }
                let tail: Vec<_> = log.lines().rev().take(10).collect();
                eprintln!("--- {} (last lines) ---", p.root().display());
                for line in tail.into_iter().rev() {
                    eprintln!("{line}");
                }
            }
            panic!("parallel builds sharing the build-dir deadlocked");
        }
        for (child, done) in children.iter_mut().zip(&mut done) {
            if !*done {
                if let Some(status) = child.try_wait().unwrap() {
                    assert!(status.success(), "build failed: {status}");
                    *done = true;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Two worktrees of the same workspace compile the same two content-keyed
/// shared workspace crates (`a` and `b`) in opposite orders concurrently.
/// Without `lock_or_reuse` on content-keyed workspace units, each holds a
/// shared lock on the crate it built and blocks forever on an exclusive lock
/// for the other.
#[cargo_test]
#[cfg(unix)]
fn parallel_builds_of_shared_workspace_units_do_not_deadlock() {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::process::Child;
    use std::time::{Duration, Instant};

    let p = git::new("ws", |p| {
        p.file(
            "Cargo.toml",
            r#"
            [workspace]
            members = ["a", "b", "up_a1", "up_a2", "up_b1", "up_b2", "app_a", "app_b"]
            resolver = "2"
            "#,
        )
        .file("a/Cargo.toml", &basic_lib_manifest("a"))
        .file("a/src/lib.rs", "pub fn a() -> u32 { 1 }\n")
        .file("b/Cargo.toml", &basic_lib_manifest("b"))
        .file("b/src/lib.rs", "pub fn b() -> u32 { 2 }\n")
        .file(
            "up_a1/Cargo.toml",
            "[package]\nname = \"up_a1\"\nversion = \"0.1.0\"\nedition = \"2015\"\n[dependencies]\na = { path = \"../a\" }\n",
        )
        .file("up_a1/src/lib.rs", "pub fn f() -> u32 { a::a() }\n")
        .file(
            "up_a2/Cargo.toml",
            "[package]\nname = \"up_a2\"\nversion = \"0.1.0\"\nedition = \"2015\"\n[dependencies]\nup_a1 = { path = \"../up_a1\" }\n",
        )
        .file("up_a2/src/lib.rs", "pub fn f() -> u32 { up_a1::f() }\n")
        .file(
            "up_b1/Cargo.toml",
            "[package]\nname = \"up_b1\"\nversion = \"0.1.0\"\nedition = \"2015\"\n[dependencies]\nb = { path = \"../b\" }\n",
        )
        .file("up_b1/src/lib.rs", "pub fn f() -> u32 { b::b() }\n")
        .file(
            "up_b2/Cargo.toml",
            "[package]\nname = \"up_b2\"\nversion = \"0.1.0\"\nedition = \"2015\"\n[dependencies]\nup_b1 = { path = \"../up_b1\" }\n",
        )
        .file("up_b2/src/lib.rs", "pub fn f() -> u32 { up_b1::f() }\n")
        .file(
            "app_a/Cargo.toml",
            "[package]\nname = \"app_a\"\nversion = \"0.1.0\"\nedition = \"2015\"\n[dependencies]\na = { path = \"../a\" }\nb = { path = \"../b\" }\nup_a2 = { path = \"../up_a2\" }\n",
        )
        .file(
            "app_a/src/lib.rs",
            "pub fn f() -> u32 { a::a() + b::b() + up_a2::f() }\n",
        )
        .file(
            "app_b/Cargo.toml",
            "[package]\nname = \"app_b\"\nversion = \"0.1.0\"\nedition = \"2015\"\n[dependencies]\na = { path = \"../a\" }\nb = { path = \"../b\" }\nup_b2 = { path = \"../up_b2\" }\n",
        )
        .file(
            "app_b/src/lib.rs",
            "pub fn f() -> u32 { a::a() + b::b() + up_b2::f() }\n",
        )
    });
    let repo = git2::Repository::open(p.root()).unwrap();
    let wt = paths::root().join("ws-wt");
    repo.worktree("ws-wt", &wt, Some(&git2::WorktreeAddOptions::new()))
        .unwrap();

    // Slow down `a` and `b` compiles so both Cargos plan both as dirty before
    // either finishes its first unit.
    let wrapper = paths::root().join("slow-rustc.sh");
    std::fs::write(
        &wrapper,
        "#!/bin/sh\nprev=\"\"\nfor arg in \"$@\"; do\n  if [ \"$prev\" = \"--crate-name\" ] && { [ \"$arg\" = \"a\" ] || [ \"$arg\" = \"b\" ]; }; then\n    sleep 1\n  fi\n  prev=\"$arg\"\ndone\nexec \"$@\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();

    let spawn = |cwd: &Path, pkg: &str| -> Child {
        let mut cmd = fork_cargo(&p, &format!("build -p {pkg} -j1")).build_command();
        cmd.current_dir(cwd)
            .env("RUSTC_WRAPPER", &wrapper)
            .env("CARGO_LOG", "cargo::compiler::locking=trace")
            .stdout(std::process::Stdio::null())
            .stderr(std::fs::File::create(cwd.join("build.log")).unwrap());
        cmd.spawn().unwrap()
    };

    let dirs = [p.root(), wt.clone()];
    let mut children = [spawn(&dirs[0], "app_a"), spawn(&dirs[1], "app_b")];
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut done = [false; 2];
    while !done.iter().all(|d| *d) {
        if Instant::now() > deadline {
            for c in &mut children {
                let _ = c.kill();
            }
            for dir in &dirs {
                let log = std::fs::read_to_string(dir.join("build.log")).unwrap_or_default();
                let tail: Vec<_> = log.lines().rev().take(15).collect();
                eprintln!("--- {} (last lines) ---", dir.display());
                for line in tail.into_iter().rev() {
                    eprintln!("{line}");
                }
            }
            panic!("parallel worktree builds of shared workspace units deadlocked");
        }
        for (child, done) in children.iter_mut().zip(&mut done) {
            if !*done {
                if let Some(status) = child.try_wait().unwrap() {
                    assert!(status.success(), "build failed: {status}");
                    *done = true;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A Cargo that finds a crate dirty, but reuses it because another Cargo built
/// it meanwhile, must not drop the warnings that one cached: it shows them
/// itself, and so does every later build.
#[cargo_test]
#[cfg(unix)]
fn warnings_of_a_crate_built_by_another_cargo_are_kept() {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::time::{Duration, Instant};

    let p = git::new("ws", |p| {
        p.file(
            "Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2015\"\n\
             [dependencies]\na = { path = \"a\" }\n\
             [workspace]\n",
        )
        .file("src/lib.rs", "extern crate a;")
        .file("a/Cargo.toml", &basic_lib_manifest("a"))
        .file("a/src/lib.rs", "fn never_called() {}")
    });
    let repo = git2::Repository::open(p.root()).unwrap();
    let wt = paths::root().join("ws-wt");
    repo.worktree("ws-wt", &wt, Some(&git2::WorktreeAddOptions::new()))
        .unwrap();

    // Compiles `a` only once told to.
    let started = paths::root().join("started");
    let go = paths::root().join("go");
    let wrapper = paths::root().join("rustc.sh");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\n\
             case \"$*\" in *\"--crate-name a \"*)\n\
             touch '{}'\n\
             while [ ! -e '{}' ]; do sleep 0.05; done;;\n\
             esac\n\
             exec \"$@\"\n",
            started.display(),
            go.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();

    let logs = ["one", "two"].map(|name| paths::root().join(format!("{name}.log")));
    let spawn = |dir: &Path, log: &Path| {
        fork_cargo(&p, "build")
            .build_command()
            .current_dir(dir)
            .env("RUSTC_WRAPPER", &wrapper)
            .stdout(std::process::Stdio::null())
            .stderr(fs::File::create(log).unwrap())
            .spawn()
            .unwrap()
    };
    let wait_until = |what: &str, done: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !done() {
            if Instant::now() > deadline {
                // Let the builds end.
                fs::write(&go, "").unwrap();
                print_log_tails(&[("one", logs[0].clone()), ("two", logs[1].clone())]);
                panic!("timed out waiting until {what}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let mut one = spawn(&p.root(), &logs[0]);
    wait_until("the first Cargo compiles `a`", &|| started.exists());
    let mut two = spawn(&wt, &logs[1]);
    wait_until("the second Cargo waits for `a`", &|| {
        fs::read_to_string(&logs[1]).is_ok_and(|log| log.contains("waiting for file lock on a "))
    });
    fs::write(&go, "").unwrap();
    assert!(one.wait().unwrap().success());
    assert!(two.wait().unwrap().success());

    for log in &logs {
        let log = fs::read_to_string(log).unwrap();
        assert!(log.contains("`never_called` is never used"), "{log}");
    }
    fork_cargo(&p, "build")
        .cwd(wt)
        .env("RUSTC_WRAPPER", &wrapper)
        .with_stderr_contains("[WARNING] function `never_called` is never used")
        .with_stderr_contains("[FRESH] a [..]")
        .arg("-v")
        .run();
}

/// Two worktrees build the workspace crates `x` and `y` at the same time, in
/// opposite orders: one builds `x` before `y`, the other `y` before `x`. Each
/// holds the crate it built until it exits, so if it could not be used by the
/// other, both would wait forever. `seed` runs in the first worktree before
/// that. `linkers` are those of each worktree.
///
/// Returns both worktrees, with the arguments that built them.
#[cfg(unix)]
fn build_worktrees_in_opposite_orders(
    script: Option<&str>,
    lib: &str,
    seed: Option<&str>,
    linkers: [&str; 2],
) -> (Project, [(PathBuf, &'static str); 2]) {
    use std::os::unix::fs::PermissionsExt;

    let p = git::new("ws", |mut p| {
        p = p.file(
            "Cargo.toml",
            r#"
            [workspace]
            members = ["x", "y", "ux1", "ux2", "uy1", "uy2"]
            resolver = "2"
            "#,
        );
        for (name, dep) in [
            ("x", None),
            ("y", None),
            ("ux1", Some("x")),
            ("ux2", Some("ux1")),
            ("uy1", Some("y")),
            ("uy2", Some("uy1")),
        ] {
            let mut manifest = basic_manifest(name, "0.1.0");
            if let Some(dep) = dep {
                manifest += &format!("[dependencies]\n{dep} = {{ path = \"../{dep}\" }}\n");
                p = p.file(
                    format!("{name}/src/lib.rs"),
                    &format!("extern crate {dep};"),
                );
            } else {
                p = p.file(format!("{name}/src/lib.rs"), lib);
                if let Some(script) = script {
                    p = p.file(format!("{name}/build.rs"), script);
                }
            }
            p = p.file(format!("{name}/Cargo.toml"), &manifest);
        }
        p
    });
    let wt = paths::root().join("ws-wt");
    git2::Repository::open(p.root())
        .unwrap()
        .worktree("ws-wt", &wt, Some(&git2::WorktreeAddOptions::new()))
        .unwrap();
    if let Some(seed) = seed {
        fork_cargo(&p, seed).run();
    }

    for (dir, linker) in [(p.root(), linkers[0]), (wt.clone(), linkers[1])] {
        if !linker.is_empty() {
            let host = cargo_test_support::rustc_host();
            fs::create_dir(dir.join(".cargo")).unwrap();
            fs::write(
                dir.join(".cargo/config.toml"),
                format!("[target.{host}]\nlinker = \"{linker}\"\n"),
            )
            .unwrap();
        }
    }

    // Both Cargos plan `x` and `y` as dirty before either has built one.
    let wrapper = paths::root().join("slow-rustc.sh");
    fs::write(
        &wrapper,
        "#!/bin/sh\ncase \"$*\" in *\"--crate-name x \"* | *\"--crate-name y \"*) sleep 2 ;; esac\n\
         exec \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();

    let log = |name: &str| paths::root().join(format!("{name}.log"));
    // The crate with more dependents builds first.
    let builds = [
        (p.root(), "build -j1 -p ux2 -p y"),
        (wt, "build -j1 -p uy2 -p x"),
    ];
    let mut children = [("xy", &builds[0]), ("yx", &builds[1])].map(|(name, (dir, args))| {
        fork_cargo(&p, args)
            .cwd(dir)
            .env("RUSTC_WRAPPER", &wrapper)
            .env("CARGO_LOG", "cargo::compiler::locking=trace")
            .build_command()
            .stdout(std::process::Stdio::null())
            .stderr(fs::File::create(log(name)).unwrap())
            .spawn()
            .unwrap()
    });
    wait_for_builds(&mut children, || {
        print_log_tails(&[("xy", log("xy")), ("yx", log("yx"))]);
    });
    (p, builds)
}

/// The run of a build script that any checkout can use.
#[cfg(unix)]
#[cargo_test]
fn parallel_worktree_builds_with_build_scripts_do_not_deadlock() {
    let script = r#"fn main() { println!("cargo::rerun-if-changed=build.rs"); }"#;
    let (p, builds) = build_worktrees_in_opposite_orders(Some(script), "", None, ["", ""]);
    // What each built stays fresh, though one could now use the other's.
    for (dir, args) in builds {
        fork_cargo(&p, args)
            .cwd(dir)
            .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s

"#]])
            .run();
    }
}

/// A script without `rerun-if-*` watches the mtimes of its checkout, so no
/// other checkout can use its run, nor what depends on it.
#[cfg(unix)]
#[cargo_test]
fn parallel_worktree_builds_with_build_scripts_of_one_checkout_do_not_deadlock() {
    let script = r#"
        fn main() {
            let root = std::env::var("CARGO_MANIFEST_DIR").unwrap();
            println!("cargo::rustc-env=ROOT={root}");
        }
    "#;
    let lib = "pub const ROOT: &str = env!(\"ROOT\");";
    let (p, builds) = build_worktrees_in_opposite_orders(Some(script), lib, None, ["", ""]);
    for (dir, args) in builds {
        fork_cargo(&p, args)
            .cwd(dir)
            .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s

"#]])
            .run();
    }
}

/// A build only claims the runs it makes. Here it follows the record of a run
/// for other inputs, whose output was collected, to one that is fresh.
#[cargo_test]
fn claims_of_other_build_script_runs_do_not_rebuild() {
    let (p, wt) = repo_with_worktree("fn main() { bar::bar(); }");
    // Outside of the package, so it only tells the runs apart.
    let script = r#"fn main() { println!("cargo::rerun-if-changed=../data.txt"); }"#;
    write_both(&p, &wt, "bar/build.rs", script);
    for data in ["1", "2"] {
        write_both(&p, &wt, "data.txt", data);
        fork_cargo(&p, "build").run();
    }
    let runs = fs::read_dir(shared_build_dir().join("debug/build/bar"))
        .unwrap()
        .filter(|entry| entry.as_ref().unwrap().path().join("run").exists())
        .count();
    assert_eq!(runs, 1, "the first run was not collected");
    let claims = fs::read_dir(shared_build_dir().join(".cargo-variants"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "lock"))
        .map(|path| {
            let file = fs::File::options().write(true).open(path).unwrap();
            file.try_lock().unwrap();
            file
        })
        .collect::<Vec<_>>();
    assert_eq!(claims.len(), 2);
    for dir in [p.root(), wt] {
        fork_cargo(&p, "build")
            .cwd(dir)
            .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s

"#]])
            .run();
    }
}

/// Crates that include code their build script generated can be reused by
/// another checkout that uses the same run of the script.
#[cfg(unix)]
#[cargo_test]
fn parallel_worktree_builds_with_generated_code_do_not_deadlock() {
    let script = r#"
        fn main() {
            println!("cargo::rerun-if-changed=build.rs");
            let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
            std::fs::write(out.join("generated.rs"), "pub fn f() {}").unwrap();
        }
    "#;
    let lib = "include!(concat!(env!(\"OUT_DIR\"), \"/generated.rs\"));";
    // Runs the scripts, but does not build the libraries.
    let seed = Some("check -p x -p y");
    build_worktrees_in_opposite_orders(Some(script), lib, seed, ["", ""]);
}

/// The linker goes into the fingerprint of every unit, so neither checkout
/// can use what the other built.
#[cfg(unix)]
#[cargo_test]
fn parallel_worktree_builds_with_another_linker_do_not_deadlock() {
    // Libraries are not linked, so the linkers need not exist.
    build_worktrees_in_opposite_orders(None, "", None, ["one", "two"]);
}

/// Two worktrees build the same crate at the same time with other values of a
/// variable it reads with `option_env!`. Neither may take the other's build of
/// the crate, nor of the binary that links it.
#[cfg(unix)]
#[cargo_test]
fn parallel_builds_with_other_variables_do_not_share_units() {
    use std::os::unix::fs::PermissionsExt;

    let p = git::new("ws", |p| {
        p.file(
            "Cargo.toml",
            r#"
            [workspace]
            members = ["a", "app"]
            resolver = "2"
            "#,
        )
        .file("a/Cargo.toml", &basic_lib_manifest("a"))
        .file(
            "a/src/lib.rs",
            "pub fn a() -> &'static str { option_env!(\"FORK_TEST_VAR\").unwrap_or(\"unset\") }\n",
        )
        .file(
            "app/Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2015\"\n[dependencies]\na = { path = \"../a\" }\n",
        )
        .file(
            "app/src/main.rs",
            "extern crate a;\nfn main() { println!(\"{}\", a::a()); }\n",
        )
    });
    let repo = git2::Repository::open(p.root()).unwrap();
    let wt = paths::root().join("ws-wt");
    repo.worktree("ws-wt", &wt, Some(&git2::WorktreeAddOptions::new()))
        .unwrap();

    // Both Cargos plan `a` as dirty before either has built it.
    let wrapper = paths::root().join("slow-rustc.sh");
    fs::write(
        &wrapper,
        "#!/bin/sh\ncase \"$*\" in *\"--crate-name a \"*) sleep 2 ;; esac\nexec \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();

    let builds = [(p.root(), "one"), (wt, "two")].map(|(dir, value)| {
        let child = fork_cargo(&p, "build -p app -j1")
            .build_command()
            .current_dir(&dir)
            .env("RUSTC_WRAPPER", &wrapper)
            .env("FORK_TEST_VAR", value)
            .spawn()
            .unwrap();
        (dir, value, child)
    });
    for (dir, value, mut child) in builds {
        assert!(child.wait().unwrap().success());
        let output = std::process::Command::new(dir.join("target/debug/app"))
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), value);
    }
}

/// Two Cargos build the shared registry crates `a` and `b` to different
/// fingerprints, `set(execs, 1)` configuring one and `set(execs, 2)` the
/// other. Each finds fresh, and so holds until it exits, the crate that the
/// other has to build: if both fingerprints shared a unit directory, each
/// would wait for the other to exit.
fn parallel_builds_with_different_settings(set: impl Fn(&mut Execs, u32)) {
    for name in ["a", "b"] {
        Package::new(name, "1.0.0")
            .file("src/lib.rs", "")
            .file(
                "build.rs",
                r#"fn main() { println!("cargo::rerun-if-env-changed=SETTING"); }"#,
            )
            .publish();
    }
    let manifest = |name: &str, deps: &str| {
        format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2015\"\n\
             [dependencies]\n{deps}\n"
        )
    };
    // Build `a` with the first settings and `b` with the second.
    for (setting, dep) in [(1, "a"), (2, "b")] {
        let dir = format!("seed-{dep}");
        let p = project()
            .at(&dir)
            .file("Cargo.toml", &manifest(&dir, &format!("{dep} = \"1.0\"")))
            .file("src/lib.rs", "")
            .build();
        let mut execs = fork_cargo(&p, "build");
        set(&mut execs, setting);
        execs.run();
    }
    // `slow` runs first (`-j1`, more units depend on it), so that both
    // Cargos have planned their build, and locked what they found fresh,
    // before either goes on to `a` and `b`.
    let project_with =
        |dir: &str| {
            project()
            .at(dir)
            .file(
                "Cargo.toml",
                &manifest(
                    dir,
                    "a = \"1.0\"\nb = \"1.0\"\nup1 = { path = \"up1\" }\nup2 = { path = \"up2\" }",
                ),
            )
            .file("src/lib.rs", "")
            .file("slow/Cargo.toml", &basic_manifest("slow", "0.1.0"))
            .file("slow/src/lib.rs", "")
            .file(
                "slow/build.rs",
                "fn main() { std::thread::sleep(std::time::Duration::from_secs(3)); }",
            )
            .file(
                "up1/Cargo.toml",
                &manifest("up1", "slow = { path = \"../slow\" }"),
            )
            .file("up1/src/lib.rs", "")
            .file("up2/Cargo.toml", &manifest("up2", "up1 = { path = \"../up1\" }"))
            .file("up2/src/lib.rs", "")
            .build()
        };
    let one = project_with("one");
    let two = project_with("two");
    let builds = [(&one, 1), (&two, 2)].map(|(p, setting)| {
        fork_cargo(p, "fetch").run();
        let mut execs = fork_cargo(p, "build -j1");
        set(&mut execs, setting);
        (p, execs)
    });
    build_in_parallel(builds);
}

#[cargo_test]
fn parallel_builds_with_other_flags_do_not_wait_for_each_other() {
    // `--remap-path-prefix` keeps `RUSTFLAGS` out of the directory of a unit
    // by default, but not out of its fingerprint.
    parallel_builds_with_different_settings(|execs, setting| {
        execs.env(
            "CARGO_ENCODED_RUSTFLAGS",
            format!("--remap-path-prefix=/setting={setting}"),
        );
    });
}

#[cargo_test]
fn parallel_builds_with_other_watched_variables_do_not_wait_for_each_other() {
    // `a` and `b` watch `SETTING`, so its value goes into their fingerprints
    // once their build scripts ran.
    parallel_builds_with_different_settings(|execs, setting| {
        execs.env("SETTING", setting.to_string());
    });
}

/// Units in the shared build-dir of workspaces whose settings differ, here
/// the linker, have their own directories. Otherwise each would rebuild the
/// other's, and parallel builds of them could wait for each other forever.
#[cargo_test]
fn shared_deps_built_with_another_linker_get_their_own_units() {
    Package::new("bar", "1.0.0")
        .file("src/lib.rs", "")
        .publish();
    let p = project()
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "foo"
            version = "0.1.0"
            edition = "2015"

            [dependencies]
            bar = "1.0"
            "#,
        )
        .file("src/lib.rs", "extern crate bar;")
        .build();
    // Libraries are not linked, so the linker need not exist.
    let linker = format!(
        "target.{}.linker=\"no-such-linker\"",
        cargo_test_support::rustc_host()
    );
    fork_cargo(&p, "build").run();
    fork_cargo(&p, "build --config")
        .arg(&linker)
        .with_stderr_data(str![[r#"
[COMPILING] bar v1.0.0
[COMPILING] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    // Neither replaced the other's `bar`. (The workspace keeps one unit of
    // `foo` per slot, see `build_dir_gc`.)
    for args in ["build", "build --config"] {
        let mut execs = fork_cargo(&p, args);
        if args.ends_with("--config") {
            execs.arg(&linker);
        }
        execs
            .with_stderr_data(str![[r#"
[COMPILING] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s

"#]])
            .run();
    }
    let units = paths::cargo_home().join("targets/shared-deps/debug/build/bar");
    assert_eq!(
        fs::read_dir(&units)
            .unwrap()
            .filter(|e| e.as_ref().unwrap().path().is_dir())
            .count(),
        2
    );
}

/// The run of a shared build script, and what depends on it, has a directory
/// per value of the environment variables the script watches.
#[cargo_test]
fn shared_build_script_runs_get_a_unit_per_watched_value() {
    Package::new("bar", "1.0.0")
        .file("src/lib.rs", "")
        .file(
            "build.rs",
            r#"fn main() { println!("cargo::rerun-if-env-changed=BAR_MODE"); }"#,
        )
        .publish();
    let p = project()
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "foo"
            version = "0.1.0"
            edition = "2015"

            [dependencies]
            bar = "1.0"
            "#,
        )
        .file("src/lib.rs", "extern crate bar;")
        .build();
    fork_cargo(&p, "build").env("BAR_MODE", "1").run();
    fork_cargo(&p, "build")
        .env("BAR_MODE", "2")
        .with_stderr_data(str![[r#"
[COMPILING] bar v1.0.0
[COMPILING] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    // Neither replaced the other's `bar`.
    for mode in ["1", "2"] {
        fork_cargo(&p, "build")
            .env("BAR_MODE", mode)
            .with_stderr_data(str![[r#"
[COMPILING] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s

"#]])
            .run();
    }
    let units = paths::cargo_home().join("targets/shared-deps/debug/build/bar");
    let runs = fs::read_dir(&units)
        .unwrap()
        .filter(|e| e.as_ref().unwrap().path().join("run").is_dir())
        .count();
    assert_eq!(runs, 2);
}

/// Waits until every child succeeds. A deadlock hangs forever, so after a
/// deadline, or when a child fails, this kills and reaps every child, runs
/// `report` and panics.
fn wait_for_builds(children: &mut [std::process::Child], report: impl FnOnce()) {
    use std::time::{Duration, Instant};

    // Loaded CI machines need far more than the ~10s these builds take on an
    // idle one.
    let deadline = Instant::now() + Duration::from_secs(180);
    let mut done = vec![false; children.len()];
    let failure = loop {
        if done.iter().all(|d| *d) {
            return;
        }
        if Instant::now() > deadline {
            break "parallel builds of one checkout deadlocked".to_string();
        }
        let mut failed = None;
        for (child, done) in children.iter_mut().zip(&mut done) {
            if !*done {
                if let Some(status) = child.try_wait().unwrap() {
                    if status.success() {
                        *done = true;
                    } else {
                        failed = Some(format!("build failed: {status}"));
                        break;
                    }
                }
            }
        }
        if let Some(failed) = failed {
            break failed;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    for c in children.iter_mut() {
        let _ = c.kill();
        let _ = c.wait();
    }
    report();
    panic!("{failure}");
}

/// Prints the last lines of each log, for `wait_for_builds` to report.
fn print_log_tails(logs: &[(&str, PathBuf)]) {
    for (name, path) in logs {
        let log = fs::read_to_string(path).unwrap_or_default();
        let tail: Vec<_> = log.lines().rev().take(10).collect();
        eprintln!("--- {name} (last lines) ---");
        for line in tail.into_iter().rev() {
            eprintln!("{line}");
        }
    }
}

/// Two Cargos build one workspace at the same time, in opposite orders: one
/// builds `x` before `y`, the other `y` before `x`. Each holds a shared lock
/// on the crate it built until it exits, so without a lock for the whole
/// checkout each waits for an exclusive lock on the other's crate.
#[cargo_test]
fn parallel_builds_of_workspace_crates_do_not_deadlock() {
    use std::process::Child;

    let member = |name: &str, dep: Option<&str>| {
        let deps = dep
            .map(|d| format!("{d} = {{ path = \"../{d}\" }}\n"))
            .unwrap_or_default();
        (
            format!("{name}/Cargo.toml"),
            format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2015\"\n\
                 [dependencies]\n{deps}"
            ),
        )
    };
    let mut p = project().file(
        "Cargo.toml",
        r#"
        [workspace]
        members = ["x", "y", "ux1", "ux2", "uy1", "uy2"]
        resolver = "2"
        "#,
    );
    for (name, dep) in [
        ("x", None),
        ("y", None),
        ("ux1", Some("x")),
        ("ux2", Some("ux1")),
        ("uy1", Some("y")),
        ("uy2", Some("uy1")),
    ] {
        let (manifest, contents) = member(name, dep);
        p = p
            .file(&manifest, &contents)
            .file(&format!("{name}/src/lib.rs"), "");
    }
    // Keeps each Cargo busy long enough for the other to plan these crates
    // as dirty too.
    for name in ["x", "y"] {
        p = p.file(
            &format!("{name}/build.rs"),
            "fn main() { std::thread::sleep(std::time::Duration::from_secs(2)); }",
        );
    }
    let p = p.build();

    let log = |name: &str| p.root().join(format!("{name}.log"));
    let spawn = |name: &str, args: &str| -> Child {
        let mut cmd = fork_cargo(&p, args).build_command();
        cmd.stdout(std::process::Stdio::null())
            .stderr(std::fs::File::create(log(name)).unwrap());
        cmd.spawn().unwrap()
    };
    // The crate with more dependents builds first: `x` for one, `y` for the
    // other.
    let mut children = [
        spawn("xy", "check -j1 -p ux2 -p y"),
        spawn("yx", "check -j1 -p uy2 -p x"),
    ];
    wait_for_builds(&mut children, || {
        print_log_tails(&[("xy", log("xy")), ("yx", log("yx"))]);
    });
}

/// Two worktrees of one repository share a build folder, but each has its
/// own checkout lock, so their builds still run at the same time: each build
/// script waits until the other one has started, and a build that waited for
/// the other build to end would time out.
#[cargo_test]
fn worktrees_build_at_the_same_time() {
    let (p, wt) = repo_with_worktree("fn main() { println!(\"{}\", bar::bar()); }");
    // Each checkout has its own `bar` build script and `bar` sources, so
    // their units differ and neither build waits for the other's.
    let script = |name: &str, other: &str| {
        format!(
            r#"
            // {name}
            fn main() {{
                let dir = std::path::PathBuf::from(std::env::var_os("MARKERS_DIR").unwrap());
                std::fs::write(dir.join("{name}.started"), "").unwrap();
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
                while !dir.join("{other}.started").exists() {{
                    assert!(
                        std::time::Instant::now() < deadline,
                        "{other} never started: the builds did not run at the same time"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }}
            }}
            "#
        )
    };
    fs::write(p.root().join("bar/build.rs"), script("foo", "wt")).unwrap();
    fs::write(wt.join("bar/build.rs"), script("wt", "foo")).unwrap();
    fs::write(wt.join("bar/src/lib.rs"), "pub fn bar() -> u32 { 2 }").unwrap();
    let markers = paths::root().join("markers");
    fs::create_dir(&markers).unwrap();

    let log = |name: &str| paths::root().join(format!("{name}.log"));
    let spawn = |name: &str, cwd: &std::path::Path| {
        let mut cmd = fork_cargo(&p, "build -j1")
            .cwd(cwd)
            .env("MARKERS_DIR", &markers)
            .build_command();
        cmd.stdout(std::process::Stdio::null())
            .stderr(fs::File::create(log(name)).unwrap());
        cmd.spawn().unwrap()
    };
    let mut children = [spawn("foo", p.root().as_path()), spawn("wt", &wt)];
    wait_for_builds(&mut children, || {
        print_log_tails(&[("foo", log("foo")), ("wt", log("wt"))]);
    });
}

/// A build script that runs Cargo on its own checkout does not wait for the
/// checkout lock that the Cargo running it holds.
#[cargo_test]
fn nested_cargo_in_a_build_script_does_not_wait_for_its_parent() {
    let p = project()
        .file(
            "Cargo.toml",
            r#"
            [workspace]
            members = ["outer", "inner"]
            resolver = "2"
            "#,
        )
        .file("inner/Cargo.toml", &basic_manifest("inner", "0.1.0"))
        .file("inner/src/lib.rs", "")
        .file(
            "outer/Cargo.toml",
            r#"
            [package]
            name = "outer"
            version = "0.1.0"
            edition = "2015"
            build = "build.rs"
            "#,
        )
        .file("outer/src/lib.rs", "")
        .file(
            "outer/build.rs",
            r#"
            fn main() {
                let status = std::process::Command::new(std::env::var_os("CARGO").unwrap())
                    .args(["check", "-p", "inner"])
                    .status()
                    .unwrap();
                assert!(status.success(), "nested cargo failed: {status}");
            }
            "#,
        )
        .build();

    let log = p.root().join("outer.log");
    let mut cmd = fork_cargo(&p, "check -p outer").build_command();
    cmd.stdout(std::process::Stdio::null())
        .stderr(fs::File::create(&log).unwrap());
    let mut children = [cmd.spawn().unwrap()];
    wait_for_builds(&mut children, || {
        print_log_tails(&[("outer", log.clone())]);
    });
}

/// A build script overridden in the config never runs, so it leaves no record
/// of what it depends on. That must not make it, and what depends on it, dirty.
#[cargo_test]
fn overridden_build_scripts_stay_fresh() {
    let p = git::new("ws", |p| {
        p.file(
            "Cargo.toml",
            r#"
            [package]
            name = "foo"
            version = "0.1.0"
            edition = "2015"
            links = "foo"
            build = "build.rs"
            "#,
        )
        .file("build.rs", "fn main() { panic!(\"overridden\") }")
        .file("src/lib.rs", "")
        .file(
            ".cargo/config.toml",
            &format!(
                "[target.{}.foo]\nrustc-cfg = [\"overridden\"]\n",
                cargo_test_support::rustc_host()
            ),
        )
    });
    let repo = git2::Repository::open(p.root()).unwrap();
    let wt = paths::root().join("ws-wt");
    repo.worktree("ws-wt", &wt, Some(&git2::WorktreeAddOptions::new()))
        .unwrap();

    fork_cargo(&p, "build").run();
    for dir in [p.root(), wt] {
        fork_cargo(&p, "build -v")
            .cwd(dir)
            .with_stderr_contains("[FRESH] foo v0.1.0 ([..])")
            .with_stderr_does_not_contain("[DIRTY] [..]")
            .run();
    }
}

/// A symlink (Unix) or directory junction (Windows) pointing to the test's
/// `CARGO_HOME`, so two Cargo processes can reach the same physical
/// `shared-deps` directory through different `CARGO_HOME` spellings.
#[cfg(any(unix, windows))]
struct CargoHomeAlias(PathBuf);

#[cfg(any(unix, windows))]
impl CargoHomeAlias {
    fn new(name: &str) -> Self {
        let target = paths::cargo_home();
        fs::create_dir_all(&target).unwrap();
        let alias = paths::root().join(name);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &alias).unwrap();
        #[cfg(windows)]
        {
            // `cmd /C mklink` parses `/` as a switch; normalize separators.
            let link_arg = alias.to_string_lossy().replace('/', "\\");
            let target_arg = target.to_string_lossy().replace('/', "\\");
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J", &link_arg, &target_arg])
                .output()
                .unwrap();
            assert!(
                status.status.success(),
                "mklink /J failed: {}",
                String::from_utf8_lossy(&status.stderr)
            );
        }
        Self(alias)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

#[cfg(any(unix, windows))]
impl Drop for CargoHomeAlias {
    fn drop(&mut self) {
        #[cfg(unix)]
        let _ = fs::remove_file(&self.0);
        #[cfg(windows)]
        let _ = fs::remove_dir(&self.0);
    }
}

/// Two builds reaching the same physical `shared-deps` through different
/// `CARGO_HOME` spellings (such as a symlink or Windows directory junction)
/// hash different source paths into `Fingerprint::path`. Giving each spelling
/// its own unit directory prevents them from overwriting each other in place.
#[cargo_test]
#[cfg(any(unix, windows))]
fn shared_deps_via_cargo_home_alias_get_their_own_units() {
    Package::new("bar", "1.0.0")
        .file("src/lib.rs", "pub fn bar() -> i32 { 1 }")
        .publish();
    let p = project()
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "foo"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            bar = "1.0"
            "#,
        )
        .file("src/lib.rs", "pub fn foo() -> i32 { bar::bar() }")
        .build();
    let alias = CargoHomeAlias::new("cargo-home-alias");

    fork_cargo(&p, "build").run();
    fork_cargo(&p, "build")
        .env("CARGO_HOME", alias.path())
        .with_stderr_data(str![[r#"
[COMPILING] bar v1.0.0
[COMPILING] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();

    // Neither build overwrote the other's `bar` unit in `shared-deps`, and
    // `collect_superseded` kept both spellings' `foo` units in separate slots.
    for home in [paths::cargo_home(), alias.path().to_path_buf()] {
        fork_cargo(&p, "build")
            .env("CARGO_HOME", &home)
            .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s

"#]])
            .run();
    }

    let units = paths::cargo_home().join("targets/shared-deps/debug/build/bar");
    assert_eq!(
        fs::read_dir(&units)
            .unwrap()
            .filter(|e| e.as_ref().unwrap().path().is_dir())
            .count(),
        2
    );
}

/// Concurrent builds reaching the same physical `shared-deps` via a
/// `CARGO_HOME` symlink or Windows directory junction must not deadlock
/// waiting for each other's unit locks.
#[cargo_test]
#[cfg(any(unix, windows))]
fn parallel_builds_via_cargo_home_alias_do_not_deadlock() {
    let alias = CargoHomeAlias::new("cargo-home-alias");
    let alias_path = alias.path().to_path_buf();
    parallel_builds_with_different_settings(move |execs, setting| {
        if setting == 2 {
            execs.env("CARGO_HOME", &alias_path);
        }
    });
}

/// A concurrent build using a `CARGO_HOME` alias while another Cargo is
/// between compilation and `rustdoc --test` must not overwrite a shared
/// dependency in place and break doctests with E0460/E0463.
#[cargo_test]
#[cfg(any(unix, windows))]
fn doctest_does_not_fail_when_another_cargo_uses_cargo_home_alias() {
    use std::time::{Duration, Instant};

    Package::new("dep-a", "1.0.0")
        .file("src/lib.rs", "pub fn val() -> i32 { 41 }")
        .publish();

    let ready = paths::root().join("unit-test-ready");
    let done = paths::root().join("other-build-done");

    let ws1 = project()
        .at("ws1")
        .file(
            "Cargo.toml",
            r#"
            [workspace]
            resolver = "2"
            members = ["lib1", "app1"]
            "#,
        )
        .file(
            "lib1/Cargo.toml",
            r#"
            [package]
            name = "lib1"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            dep-a = "1.0"
            "#,
        )
        .file("lib1/src/lib.rs", "pub fn from_lib1() -> i32 { dep_a::val() + 1 }")
        .file(
            "app1/Cargo.toml",
            r#"
            [package]
            name = "app1"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            lib1 = { path = "../lib1" }
            dep-a = "1.0"
            "#,
        )
        .file(
            "app1/src/sub.rs",
            "use lib1::from_lib1; pub fn go() -> i32 { from_lib1() }",
        )
        .file(
            "app1/src/lib.rs",
            &format!(
                r#"
                mod sub;
                pub fn run() -> i32 {{ sub::go() }}

                #[cfg(test)]
                mod tests {{
                    #[test]
                    fn wait_for_other_cargo() {{
                        let ready = std::path::Path::new({ready:?});
                        let done = std::path::Path::new({done:?});
                        std::fs::write(ready, "ready").unwrap();
                        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(180);
                        while !done.exists() {{
                            assert!(std::time::Instant::now() < deadline, "timed out waiting for other build");
                            std::thread::sleep(std::time::Duration::from_millis(20));
                        }}
                        assert_eq!(super::run(), 42);
                    }}
                }}
                "#
            ),
        )
        .build();

    let ws2 = project()
        .at("ws2")
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "ws2"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            dep-a = "1.0"
            "#,
        )
        .file("src/lib.rs", "pub fn val() -> i32 { dep_a::val() }")
        .build();

    let alias = CargoHomeAlias::new("cargo-home-alias");

    // Pre-build ws1 so `cargo test` enters the unit test quickly.
    fork_cargo(&ws1, "test --no-run").run();

    let log = ws1.root().join("test.log");
    let mut cmd = fork_cargo(&ws1, "test -p app1").build_command();
    cmd.stdout(fs::File::create(ws1.root().join("test.out")).unwrap())
        .stderr(fs::File::create(&log).unwrap());
    let mut child = cmd.spawn().unwrap();

    // Wait until `ws1` has finished `compile()`, dropped its unit locks, and
    // started its unit test before `Doc-tests app1`.
    let deadline = Instant::now() + Duration::from_secs(180);
    while !ready.exists() {
        if let Some(status) = child.try_wait().unwrap() {
            let err = fs::read_to_string(&log).unwrap_or_default();
            panic!("ws1 exited before unit test started ({status}):\n{err}");
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for ws1 unit test"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // Build both `ws2` (other workspace) and `ws1` (same checkout, exercising
    // `collect_superseded`) via the aliased `CARGO_HOME` with bounded timeouts.
    // Without `src_path_hash` in `unit_settings_hash` and `CARGO_HOME` spelling
    // in `collect_superseded`'s slot, these either overwrite `dep-a` in place
    // with a new SVH or delete `ws1`'s `lib1` unit out from under `Doc-tests app1`.
    let run_with_timeout = |proj: &Project, name: &str| {
        let other_log = proj.root().join(format!("{name}.log"));
        let mut cmd = fork_cargo(proj, "build")
            .env("CARGO_HOME", alias.path())
            .build_command();
        cmd.stdout(std::process::Stdio::null())
            .stderr(fs::File::create(&other_log).unwrap());
        let mut other = [cmd.spawn().unwrap()];
        wait_for_builds(&mut other, || {
            print_log_tails(&[(name, other_log.clone())]);
        });
    };
    let other_result = std::panic::catch_unwind(|| {
        run_with_timeout(&ws2, "ws2-alias");
        run_with_timeout(&ws1, "ws1-same-checkout-alias");
    });
    fs::write(&done, "done").unwrap();
    let status = child.wait().unwrap();
    other_result.unwrap();

    let stderr = fs::read_to_string(&log).unwrap_or_default();
    assert!(
        status.success(),
        "ws1 `cargo test -p app1` failed ({status}):\n{stderr}"
    );
    assert!(
        stderr.contains("Doc-tests app1"),
        "expected Doc-tests app1 to run:\n{stderr}"
    );
}

/// With `trim-paths = "object"`, `src_path` is remapped before hashing into
/// both `Fingerprint::path` and `unit_settings_hash`, so builds via a
/// `CARGO_HOME` alias do not panic during metadata computation and share a
/// single `shared-deps` unit directory.
#[cargo_test]
#[cfg(any(unix, windows))]
fn shared_deps_with_trim_paths_share_units_across_cargo_home_alias() {
    Package::new("bar", "1.0.0")
        .file("src/lib.rs", "pub fn bar() -> i32 { 1 }")
        .publish();
    let p = project()
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "foo"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            bar = "1.0"

            [profile.dev]
            trim-paths = "object"
            "#,
        )
        .file("src/lib.rs", "pub fn foo() -> i32 { bar::bar() }")
        .build();
    let alias = CargoHomeAlias::new("cargo-home-alias");

    fork_cargo(&p, "build").run();
    fork_cargo(&p, "build")
        .env("CARGO_HOME", alias.path())
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();

    let units = paths::cargo_home().join("targets/shared-deps/debug/build/bar");
    assert_eq!(
        fs::read_dir(&units)
            .unwrap()
            .filter(|e| e.as_ref().unwrap().path().is_dir())
            .count(),
        1
    );
}

/// When the workspace enables `trim-paths = "object"` but overrides
/// dependencies to `trim-paths = "none"`, the shared dependency still splits
/// `unit_id` by `CARGO_HOME` spelling, so `collect_superseded` must also keep
/// the workspace crate's slots separate across aliases.
#[cargo_test]
#[cfg(any(unix, windows))]
fn mixed_trim_paths_override_keeps_workspace_slots_separate_across_cargo_home_alias() {
    Package::new("bar", "1.0.0")
        .file("src/lib.rs", "pub fn bar() -> i32 { 1 }")
        .publish();
    let p = project()
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "foo"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            bar = "1.0"

            [profile.dev]
            trim-paths = "object"

            [profile.dev.package."*"]
            trim-paths = "none"
            "#,
        )
        .file("src/lib.rs", "pub fn foo() -> i32 { bar::bar() }")
        .build();
    let alias = CargoHomeAlias::new("cargo-home-alias");

    fork_cargo(&p, "build").run();
    fork_cargo(&p, "build")
        .env("CARGO_HOME", alias.path())
        .with_stderr_data(str![[r#"
[COMPILING] bar v1.0.0
[COMPILING] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();

    for home in [paths::cargo_home(), alias.path().to_path_buf()] {
        fork_cargo(&p, "build")
            .env("CARGO_HOME", &home)
            .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s

"#]])
            .run();
    }
}

/// Shared build script runs accessed through different `CARGO_HOME` spellings
/// keep separate unit directories and distinct `.cargo-variant` tags so GC
/// does not treat one spelling's run as superseding the other.
#[cargo_test]
#[cfg(any(unix, windows))]
fn shared_build_script_runs_via_cargo_home_alias_have_distinct_variants() {
    Package::new("bar", "1.0.0")
        .file(
            "build.rs",
            r#"
            fn main() {
                println!("cargo::rerun-if-changed=build.rs");
                println!("cargo::rustc-env=BAR_MANIFEST_DIR={}", env!("CARGO_MANIFEST_DIR"));
            }
            "#,
        )
        .file(
            "src/lib.rs",
            r#"pub fn manifest_dir() -> &'static str { env!("BAR_MANIFEST_DIR") }"#,
        )
        .publish();
    let p = project()
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "foo"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            bar = "1.0"
            "#,
        )
        .file(
            "src/lib.rs",
            "pub fn dir() -> &'static str { bar::manifest_dir() }",
        )
        .build();
    let alias = CargoHomeAlias::new("cargo-home-alias");

    fork_cargo(&p, "build").run();
    fork_cargo(&p, "build")
        .env("CARGO_HOME", alias.path())
        .with_stderr_data(str![[r#"
[COMPILING] bar v1.0.0
[COMPILING] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();

    for home in [paths::cargo_home(), alias.path().to_path_buf()] {
        fork_cargo(&p, "build")
            .env("CARGO_HOME", &home)
            .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s

"#]])
            .run();
    }

    let units = paths::cargo_home().join("targets/shared-deps/debug/build/bar");
    let run_variants: Vec<String> = fs::read_dir(&units)
        .unwrap()
        .filter_map(|e| {
            let path = e.unwrap().path();
            path.join("run")
                .is_dir()
                .then(|| fs::read_to_string(path.join(".cargo-variant")).unwrap())
        })
        .collect();
    assert_eq!(run_variants.len(), 2, "{run_variants:?}");
    assert_ne!(
        run_variants[0], run_variants[1],
        "expected distinct .cargo-variant values for each CARGO_HOME spelling"
    );
}

/// Multi-step deterministic regression distilled from concurrent state-machine
/// stress testing: warm two `CARGO_HOME` spellings with a shared `build.rs`
/// dependency and real doctests, edit workspace source mid-flight, rebuild and
/// doctest across both spellings (including concurrent build + doctest), and
/// assert zero shared-dep thrashing and unique `.cargo-variant`/`.cargo-slot`
/// markers on disk.
#[cargo_test]
#[cfg(any(unix, windows))]
fn edit_and_doctest_via_cargo_home_alias_preserve_shared_units_and_slots() {
    use std::collections::BTreeSet;
    use std::path::Path;

    Package::new("dep-a", "1.0.0")
        .file("src/lib.rs", "pub fn a() -> i32 { 10 }")
        .publish();
    Package::new("dep-build", "1.0.0")
        .file(
            "build.rs",
            r#"
            use std::{env, fs, path::PathBuf};
            fn main() {
                println!("cargo::rerun-if-changed=build.rs");
                println!("cargo::rustc-env=DEP_BUILD_VAL=7");
                let out = PathBuf::from(env::var("OUT_DIR").unwrap());
                fs::write(out.join("gen.rs"), "pub const GENERATED: i32 = 3;\n").unwrap();
            }
            "#,
        )
        .file(
            "src/lib.rs",
            r#"
            include!(concat!(env!("OUT_DIR"), "/gen.rs"));
            pub fn val() -> i32 {
                GENERATED + env!("DEP_BUILD_VAL").parse::<i32>().unwrap()
            }
            "#,
        )
        .publish();

    let lib1_src = |rev: i32| {
        format!(
            r#"/// ```
/// assert_eq!(lib1::from_lib1(), {expected});
/// ```
pub fn from_lib1() -> i32 {{
    dep_a::a() + dep_build::val() + {rev}
}}
"#,
            expected = 20 + rev,
        )
    };

    let p = project()
        .file(
            "Cargo.toml",
            r#"
            [workspace]
            resolver = "2"
            members = ["lib1", "app1"]
            "#,
        )
        .file(
            "lib1/Cargo.toml",
            r#"
            [package]
            name = "lib1"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            dep-a = "1.0"
            dep-build = "1.0"
            "#,
        )
        .file("lib1/src/lib.rs", &lib1_src(0))
        .file(
            "app1/Cargo.toml",
            r#"
            [package]
            name = "app1"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            lib1 = { path = "../lib1" }
            dep-a = "1.0"
            "#,
        )
        .file(
            "app1/src/lib.rs",
            "pub fn run() -> i32 { lib1::from_lib1() }",
        )
        .build();

    let alias = CargoHomeAlias::new("cargo-home-alias");
    let homes = [paths::cargo_home(), alias.path().to_path_buf()];

    // Step 1: Warm both CARGO_HOME spellings (build + real doctest).
    for home in &homes {
        fork_cargo(&p, "build").env("CARGO_HOME", home).run();
        fork_cargo(&p, "test --workspace --doc")
            .env("CARGO_HOME", home)
            .run();
    }

    // Step 2: Run concurrent build (alias) + doctest (real) while already warm;
    // neither may fail, deadlock, or recompile any shared dependency.
    let spawn_logged = |name: &str, args: &str, home: &Path| {
        let log = paths::root().join(format!("{name}.stderr"));
        let mut cmd = fork_cargo(&p, args).env("CARGO_HOME", home).build_command();
        cmd.stdout(std::process::Stdio::null())
            .stderr(fs::File::create(&log).unwrap());
        (cmd.spawn().unwrap(), log)
    };
    let (c_build, log_build) = spawn_logged("step2-build-alias", "build", alias.path());
    let (c_doc, log_doc) = spawn_logged(
        "step2-doc-real",
        "test --workspace --doc",
        &paths::cargo_home(),
    );
    let mut children = [c_build, c_doc];
    wait_for_builds(&mut children, || {
        print_log_tails(&[
            ("step2-build-alias", log_build.clone()),
            ("step2-doc-real", log_doc.clone()),
        ]);
    });
    for (name, log) in [
        ("step2-build-alias", &log_build),
        ("step2-doc-real", &log_doc),
    ] {
        let stderr = fs::read_to_string(log).unwrap();
        assert!(
            !stderr.contains("Compiling dep-a")
                && !stderr.contains("Compiling dep-build")
                && !stderr.contains("Compiling lib1"),
            "{name} unexpectedly recompiled warm crates:\n{stderr}"
        );
        assert!(
            !stderr.contains("E0460") && !stderr.contains("E0463"),
            "{name} hit E0460/E0463:\n{stderr}"
        );
    }

    // Step 3: Edit workspace source mid-flight; rebuilding on each spelling must
    // recompile only workspace crates (zero shared-dep or build.rs thrashing)
    // and `collect_superseded` must keep the other spelling's slot intact.
    p.change_file("lib1/src/lib.rs", &lib1_src(1));

    for home in &homes {
        fork_cargo(&p, "build")
            .env("CARGO_HOME", home)
            .with_stderr_data(str![[r#"
[COMPILING] lib1 v0.1.0 ([ROOT]/foo/lib1)
[COMPILING] app1 v0.1.0 ([ROOT]/foo/app1)
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s

"#]])
            .run();
    }
    for home in &homes {
        fork_cargo(&p, "build")
            .env("CARGO_HOME", home)
            .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s

"#]])
            .run();
    }

    // Step 4: Concurrent doctests on both spellings execute the updated doctest
    // without touching shared-deps or hitting E0460/E0463.
    let (d1, log_d1) = spawn_logged(
        "step4-doc-real",
        "test --workspace --doc",
        &paths::cargo_home(),
    );
    let (d2, log_d2) = spawn_logged("step4-doc-alias", "test --workspace --doc", alias.path());
    let mut doc_children = [d1, d2];
    wait_for_builds(&mut doc_children, || {
        print_log_tails(&[
            ("step4-doc-real", log_d1.clone()),
            ("step4-doc-alias", log_d2.clone()),
        ]);
    });
    for (name, log) in [("step4-doc-real", &log_d1), ("step4-doc-alias", &log_d2)] {
        let stderr = fs::read_to_string(log).unwrap();
        assert!(
            !stderr.contains("Compiling dep-a") && !stderr.contains("Compiling dep-build"),
            "{name} unexpectedly recompiled shared deps:\n{stderr}"
        );
        assert!(
            stderr.contains("Doc-tests lib1"),
            "{name} did not run lib1 doctest:\n{stderr}"
        );
    }

    // Step 5: Verify on-disk unit counts and marker uniqueness.
    let read_markers = |pkg_dir: &Path, marker: &str| -> (usize, Vec<String>) {
        let mut dirs = 0;
        let mut markers = Vec::new();
        if pkg_dir.is_dir() {
            for entry in fs::read_dir(pkg_dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs += 1;
                    let m = path.join(marker);
                    if m.is_file() {
                        markers.push(fs::read_to_string(m).unwrap().trim().to_string());
                    }
                }
            }
        }
        (dirs, markers)
    };

    let shared_build = paths::cargo_home().join("targets/shared-deps/debug/build");
    let (dep_a_dirs, dep_a_variants) = read_markers(&shared_build.join("dep-a"), ".cargo-variant");
    assert_eq!(dep_a_dirs, 2);
    assert_eq!(
        dep_a_variants.iter().collect::<BTreeSet<_>>().len(),
        dep_a_variants.len(),
        "dep-a .cargo-variant collision: {dep_a_variants:?}"
    );

    let (dep_build_dirs, dep_build_variants) =
        read_markers(&shared_build.join("dep-build"), ".cargo-variant");
    assert_eq!(dep_build_dirs, 6, "expected 2x(build.rs + run + lib) dirs");
    assert_eq!(dep_build_variants.len(), 6, "{dep_build_variants:?}");
    assert_eq!(
        dep_build_variants.iter().collect::<BTreeSet<_>>().len(),
        dep_build_variants.len(),
        "dep-build .cargo-variant collision: {dep_build_variants:?}"
    );

    let targets_dir = paths::cargo_home().join("targets");
    let mut lib1_dirs = 0;
    let mut lib1_slots = Vec::new();
    for entry in fs::read_dir(&targets_dir).unwrap() {
        let path = entry.unwrap().path();
        if !path.is_dir() || path.file_name().and_then(|n| n.to_str()) == Some("shared-deps") {
            continue;
        }
        let (d, mut s) = read_markers(&path.join("debug/build/lib1"), ".cargo-slot");
        lib1_dirs += d;
        lib1_slots.append(&mut s);
    }
    assert!(
        lib1_dirs <= 4,
        "lib1 dirs exceeded Build+Doctest x2 bound: {lib1_dirs}"
    );
    assert!(
        lib1_slots.len() >= 2,
        "expected at least 2 lib1 .cargo-slot files, got {lib1_slots:?}"
    );
    assert_eq!(
        lib1_slots.iter().collect::<BTreeSet<_>>().len(),
        lib1_slots.len(),
        "lib1 .cargo-slot collision: {lib1_slots:?}"
    );
}
