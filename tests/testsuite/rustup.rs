//! Tests for Cargo's behavior under Rustup.

use std::collections::BTreeMap;
use std::env;
use std::env::consts::EXE_EXTENSION;
use std::ffi::{OsStr, OsString};
use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};

use cargo_test_support::install::assert_has_installed_exe;
use cargo_test_support::paths::{cargo_home, home, root};
use cargo_test_support::registry::Package;
use cargo_test_support::{execs, process, project, str};

use crate::prelude::*;
use crate::utils::cargo_process;

/// Helper to generate an executable.
fn make_exe(dest: &Path, name: &str, contents: &str, env: &[(&str, PathBuf)]) -> PathBuf {
    let rs_name = format!("{name}.rs");
    fs::write(
        root().join(&rs_name),
        &format!("fn main() {{ {contents} }}"),
    )
    .unwrap();
    let mut pb = process("rustc");
    env.iter().for_each(|(key, value)| {
        pb.env(key, value);
    });
    pb.arg("--edition=2021")
        .arg(root().join(&rs_name))
        .exec()
        .unwrap();
    let exe = Path::new(name).with_extension(EXE_EXTENSION);
    let output = dest.join(&exe);
    fs::rename(root().join(&exe), &output).unwrap();
    output
}

fn prepend_path(path: &Path) -> OsString {
    let mut paths = vec![path.to_path_buf()];
    paths.extend(env::split_paths(&env::var_os("PATH").unwrap_or_default()));
    env::join_paths(paths).unwrap()
}

struct RustupEnvironment {
    /// Path for ~/.cargo/bin
    cargo_bin: PathBuf,
    /// Path for ~/.rustup
    rustup_home: PathBuf,
    /// Path to the cargo executable in the toolchain directory
    /// (~/.rustup/toolchain/test-toolchain/bin/cargo.exe).
    cargo_toolchain_exe: PathBuf,
}

/// Creates an executable which prints a message and then runs the *real* rustc.
fn real_rustc_wrapper(bin_dir: &Path, message: &str) -> PathBuf {
    rustc_wrapper(bin_dir, message, None)
}

/// Like [`real_rustc_wrapper`], with `version_line` added to `rustc -vV`, so
/// that Cargo sees a compiler of its own.
fn rustc_wrapper(bin_dir: &Path, message: &str, version_line: Option<&str>) -> PathBuf {
    let real_rustc = cargo_util::paths::resolve_executable("rustc".as_ref()).unwrap();
    // The toolchain rustc needs to call the real rustc. In order to do that,
    // it needs to restore or clear the RUSTUP environment variables so that
    // if rustup is installed, it will call the correct rustc.
    let rustup_toolchain_source_setup = match std::env::var_os("RUSTUP_TOOLCHAIN_SOURCE") {
        Some(t) => format!(
            ".env(\"RUSTUP_TOOLCHAIN_SOURCE\", \"{}\")",
            t.into_string().unwrap()
        ),
        None => String::new(),
    };
    let rustup_toolchain_setup = match std::env::var_os("RUSTUP_TOOLCHAIN") {
        Some(t) => format!(
            ".env(\"RUSTUP_TOOLCHAIN\", \"{}\")",
            t.into_string().unwrap()
        ),
        None => String::new(),
    };
    let mut env = vec![("CARGO_RUSTUP_TEST_real_rustc", real_rustc)];
    let rustup_home_setup = match std::env::var_os("RUSTUP_HOME") {
        Some(h) => {
            env.push(("CARGO_RUSTUP_TEST_RUSTUP_HOME", h.into()));
            format!(".env(\"RUSTUP_HOME\", env!(\"CARGO_RUSTUP_TEST_RUSTUP_HOME\"))")
        }
        None => String::new(),
    };
    make_exe(
        bin_dir,
        "rustc",
        &format!(
            r#"
                eprintln!("{message}");
                let mut cmd = std::process::Command::new(env!("CARGO_RUSTUP_TEST_real_rustc"));
                cmd.args(std::env::args_os().skip(1))
                    {rustup_toolchain_source_setup}
                    {rustup_toolchain_setup}
                    {rustup_home_setup};
                let version_line: Option<&str> = {version_line:?};
                if let (Some(line), true) = (version_line, std::env::args().skip(1).eq(["-vV"])) {{
                    let out = cmd.output().unwrap();
                    print!("{{}}", String::from_utf8(out.stdout).unwrap());
                    println!("{{line}}");
                    std::process::exit(out.status.code().unwrap_or(2));
                }}
                let r = cmd.status();
                std::process::exit(r.unwrap().code().unwrap_or(2));
            "#
        ),
        &env,
    )
}

/// A builder for a simulated rustup environment.
///
/// The environment has `~/.cargo/bin` and `~/.rustup` directories populated
/// with some executables that simulate rustup.
struct RustupEnvironmentBuilder {
    /// Whether the cargo proxy should call the cargo under test. By default,
    /// the proxy calls an executable that panics immediately.
    proxy_calls_cargo: bool,
    /// Environment variable setup the proxy should perform.
    env: BTreeMap<String, String>,
}

impl RustupEnvironmentBuilder {
    /// Creates a new [`RustupEnvironmentBuilder`].
    fn new() -> Self {
        Self {
            proxy_calls_cargo: false,
            env: BTreeMap::new(),
        }
    }

    /// Call the cargo under test rather than an executable that panics
    /// immediately.
    pub fn call_cargo_under_test(&mut self) -> &mut Self {
        self.proxy_calls_cargo = true;
        self
    }

    /// (chainable) Sets an environment variable for the proxy.
    pub fn env<T: AsRef<str>>(&mut self, key: &str, val: T) -> &mut Self {
        self.env.insert(key.to_string(), val.as_ref().to_string());
        self
    }

    pub fn build(&mut self) -> RustupEnvironment {
        // Set up ~/.rustup/toolchains/test-toolchain/bin with a custom rustc and cargo.
        let rustup_home = home().join(".rustup");
        let toolchain_bin = rustup_home
            .join("toolchains")
            .join("test-toolchain")
            .join("bin");
        toolchain_bin.mkdir_p();
        let rustc_toolchain_exe = real_rustc_wrapper(&toolchain_bin, "real rustc running");
        let cargo_toolchain_exe = if self.proxy_calls_cargo {
            crate::utils::cargo_exe()
        } else {
            make_exe(
                &toolchain_bin,
                "cargo",
                r#"panic!("cargo toolchain should not be called");"#,
                &[],
            )
        };

        // Set up ~/.cargo/bin with a typical set of rustup proxies.
        let cargo_bin = home().join(".cargo").join("bin");
        cargo_bin.mkdir_p();

        let mut env_setup = String::new();
        for (k, v) in &self.env {
            write!(env_setup, ".env(\"{k}\", \"{v}\")").unwrap();
        }

        let rustc_proxy = make_exe(
            &cargo_bin,
            "rustc",
            &format!(
                r#"
                    let file_stem = std::path::PathBuf::from(std::env::args().next().unwrap())
                        .file_stem()
                        .map(ToOwned::to_owned)
                        .unwrap();
                    let program = match file_stem.to_str().unwrap() {{
                        "cargo" => env!("CARGO_RUSTUP_TEST_cargo_toolchain_exe"),
                        "rustc" => env!("CARGO_RUSTUP_TEST_rustc_toolchain_exe"),
                        arg => panic!("proxy only supports cargo and rustc, got {{arg:?}}"),
                    }};
                    eprintln!("`{{program}}` proxy running");
                    let r = std::process::Command::new(program)
                        .args(std::env::args_os().skip(1))
                        {env_setup}
                        .status();
                    std::process::exit(r.unwrap().code().unwrap_or(2));
            "#
            ),
            &[
                ("CARGO_RUSTUP_TEST_rustc_toolchain_exe", rustc_toolchain_exe),
                (
                    "CARGO_RUSTUP_TEST_cargo_toolchain_exe",
                    cargo_toolchain_exe.clone(),
                ),
            ],
        );
        fs::hard_link(
            &rustc_proxy,
            cargo_bin.join("cargo").with_extension(EXE_EXTENSION),
        )
        .unwrap();
        fs::hard_link(
            &rustc_proxy,
            cargo_bin.join("rustup").with_extension(EXE_EXTENSION),
        )
        .unwrap();

        RustupEnvironment {
            cargo_bin,
            rustup_home,
            cargo_toolchain_exe,
        }
    }
}

#[cargo_test]
fn typical_rustup() {
    // Test behavior under a typical rustup setup with a normal toolchain.
    let RustupEnvironment {
        cargo_bin,
        rustup_home,
        cargo_toolchain_exe,
    } = RustupEnvironmentBuilder::new().build();

    // Set up a project and run a normal cargo build.
    let p = project().file("src/lib.rs", "").build();
    // The path is modified so that cargo will call `rustc` from
    // `~/.cargo/bin/rustc to use our custom rustup proxies.
    let path = prepend_path(&cargo_bin);
    p.cargo("check")
        .env("RUSTUP_TOOLCHAIN", "test-toolchain")
        .env("RUSTUP_HOME", &rustup_home)
        .env("PATH", &path)
        .with_stderr_data(str![[r#"
[CHECKING] foo v0.0.1 ([ROOT]/foo)
real rustc running
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();

    // Do a similar test, but with a toolchain link that does not have cargo
    // (which normally would do a fallback to nightly/beta/stable).
    cargo_toolchain_exe.rm_rf();
    p.build_dir().rm_rf();

    p.cargo("check")
        .env("RUSTUP_TOOLCHAIN", "test-toolchain")
        .env("RUSTUP_HOME", &rustup_home)
        .env("PATH", &path)
        .with_stderr_data(str![[r#"
[CHECKING] foo v0.0.1 ([ROOT]/foo)
real rustc running
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn absolute_toolchain_path_bypasses_proxy() {
    let RustupEnvironment {
        cargo_bin,
        rustup_home,
        cargo_toolchain_exe: _,
    } = RustupEnvironmentBuilder::new().build();

    // Put the toolchain outside RUSTUP_HOME
    // so it won't be found through named toolchain lookup
    let toolchain_path = root().join("custom-toolchain");
    let toolchain_bin = toolchain_path.join("bin");
    toolchain_bin.mkdir_p();
    real_rustc_wrapper(&toolchain_bin, "custom toolchain rustc running");

    let p = project().file("src/lib.rs", "").build();
    let path = prepend_path(&cargo_bin);
    p.cargo("check")
        .env("RUSTUP_TOOLCHAIN", &toolchain_path)
        .env("RUSTUP_HOME", &rustup_home)
        .env("PATH", &path)
        .with_stderr_data(str![[r#"
[CHECKING] foo v0.0.1 ([ROOT]/foo)
custom toolchain rustc running
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn relative_toolchain_path_uses_proxy() {
    let RustupEnvironment {
        cargo_bin,
        rustup_home,
        cargo_toolchain_exe: _,
    } = RustupEnvironmentBuilder::new().build();

    let p = project().file("src/lib.rs", "").build();

    // Create a decoy relative toolchain in cwd to verify Cargo does not
    // resolve relative toolchain paths against the current directory.
    let decoy_bin = p.root().join("relative").join("toolchain").join("bin");
    decoy_bin.mkdir_p();
    make_exe(
        &decoy_bin,
        "rustc",
        r#"panic!("relative toolchain should not be executed");"#,
        &[],
    );

    let path = prepend_path(&cargo_bin);
    p.cargo("check")
        .env("RUSTUP_TOOLCHAIN", "relative/toolchain")
        .env("RUSTUP_HOME", &rustup_home)
        .env("PATH", &path)
        .with_stderr_data(str![[r#"
[CHECKING] foo v0.0.1 ([ROOT]/foo)
`[..]rustc[EXE]` proxy running
real rustc running
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn missing_absolute_toolchain_uses_proxy() {
    let RustupEnvironment {
        cargo_bin,
        rustup_home,
        cargo_toolchain_exe: _,
    } = RustupEnvironmentBuilder::new().build();

    let missing_toolchain = root().join("non-existent-toolchain");

    let p = project().file("src/lib.rs", "").build();
    let path = prepend_path(&cargo_bin);
    p.cargo("check")
        .env("RUSTUP_TOOLCHAIN", &missing_toolchain)
        .env("RUSTUP_HOME", &rustup_home)
        .env("PATH", &path)
        .with_stderr_data(str![[r#"
[CHECKING] foo v0.0.1 ([ROOT]/foo)
`[..]rustc[EXE]` proxy running
real rustc running
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

// This doesn't work on Windows because Cargo forces the PATH to contain the
// sysroot_libdir, which is actually `bin`, preventing the test from
// overriding the bin directory.
#[cargo_test(ignore_windows = "PATH can't be overridden on Windows")]
fn custom_calls_other_cargo() {
    // Test behavior when a custom subcommand tries to manipulate PATH to use
    // a different toolchain.
    let RustupEnvironment {
        cargo_bin,
        rustup_home,
        cargo_toolchain_exe: _,
    } = RustupEnvironmentBuilder::new().build();

    // Create a directory with a custom toolchain (outside of the rustup universe).
    let custom_bin = root().join("custom-bin");
    custom_bin.mkdir_p();
    // `cargo` points to the real cargo.
    let cargo_exe = crate::utils::cargo_exe();
    fs::hard_link(&cargo_exe, custom_bin.join(cargo_exe.file_name().unwrap())).unwrap();
    // `rustc` executes the real rustc.
    real_rustc_wrapper(&custom_bin, "custom toolchain rustc running");

    // A project that cargo-custom will try to build.
    let p = project().file("src/lib.rs", "").build();

    // Create a custom cargo subcommand.
    // This will modify PATH to a custom toolchain and call cargo from that.
    make_exe(
        &cargo_bin,
        "cargo-custom",
        r#"
            use std::env;
            use std::process::Command;

            eprintln!("custom command running");

            let mut paths = vec![std::path::PathBuf::from(env!("CARGO_RUSTUP_TEST_custom_bin"))];
            paths.extend(env::split_paths(&env::var_os("PATH").unwrap_or_default()));
            let path = env::join_paths(paths).unwrap();

            let status = Command::new("cargo")
                .arg("check")
                .current_dir(env!("CARGO_RUSTUP_TEST_project_dir"))
                .env("PATH", path)
                .status()
                .unwrap();
            assert!(status.success());
        "#,
        &[
            ("CARGO_RUSTUP_TEST_custom_bin", custom_bin),
            ("CARGO_RUSTUP_TEST_project_dir", p.root()),
        ],
    );

    cargo_process("custom")
        // Set these to simulate what would happen when running under rustup.
        // We want to make sure that cargo-custom does not try to use the
        // rustup proxies.
        .env("RUSTUP_TOOLCHAIN", "test-toolchain")
        .env("RUSTUP_HOME", &rustup_home)
        .with_stderr_data(str![[r#"
custom command running
[CHECKING] foo v0.0.1 ([ROOT]/foo)
custom toolchain rustc running
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

/// Performs a `cargo install` with a non-default toolchain in a simulated
/// rustup environment. The purpose is to verify the warning that is emitted.
#[cargo_test]
fn cargo_install_with_toolchain_source_unset() {
    cargo_install_with_toolchain_source(
        None,
        str![[r#"
[..]/cargo[EXE]` proxy running
[UPDATING] `dummy-registry` index
[DOWNLOADING] crates ...
[DOWNLOADED] foo v0.0.1 (registry `dummy-registry`)
[INSTALLING] foo v0.0.1
[COMPILING] foo v0.0.1
[FINISHED] `release` profile [optimized] target(s) in [ELAPSED]s
[INSTALLING] [ROOT]/home/.cargo/bin/foo[EXE]
[INSTALLED] package `foo v0.0.1` (executable `foo[EXE]`)
[WARNING] be sure to add `[ROOT]/home/.cargo/bin` to your PATH to be able to run the installed binaries

"#]],
    );
}

#[cargo_test]
fn cargo_install_with_toolchain_source_default() {
    cargo_install_with_toolchain_source(
        Some("default"),
        str![[r#"
[..]/cargo[EXE]` proxy running
[UPDATING] `dummy-registry` index
[DOWNLOADING] crates ...
[DOWNLOADED] foo v0.0.1 (registry `dummy-registry`)
[INSTALLING] foo v0.0.1
[COMPILING] foo v0.0.1
[FINISHED] `release` profile [optimized] target(s) in [ELAPSED]s
[INSTALLING] [ROOT]/home/.cargo/bin/foo[EXE]
[INSTALLED] package `foo v0.0.1` (executable `foo[EXE]`)
[WARNING] be sure to add `[ROOT]/home/.cargo/bin` to your PATH to be able to run the installed binaries

"#]],
    );
}

#[cargo_test]
fn cargo_install_with_toolchain_source_cli() {
    cargo_install_with_toolchain_source(
        Some("cli"),
        str![[r#"
[..]/cargo[EXE]` proxy running
[UPDATING] `dummy-registry` index
[DOWNLOADING] crates ...
[DOWNLOADED] foo v0.0.1 (registry `dummy-registry`)
[INSTALLING] foo v0.0.1
[COMPILING] foo v0.0.1
[FINISHED] `release` profile [optimized] target(s) in [ELAPSED]s
[INSTALLING] [ROOT]/home/.cargo/bin/foo[EXE]
[INSTALLED] package `foo v0.0.1` (executable `foo[EXE]`)
[WARNING] be sure to add `[ROOT]/home/.cargo/bin` to your PATH to be able to run the installed binaries

"#]],
    );
}

#[cargo_test]
fn cargo_install_with_toolchain_source_env() {
    cargo_install_with_toolchain_source(
        Some("env"),
        str![[r#"
[..]/cargo[EXE]` proxy running
[UPDATING] `dummy-registry` index
[DOWNLOADING] crates ...
[DOWNLOADED] foo v0.0.1 (registry `dummy-registry`)
[INSTALLING] foo v0.0.1
[WARNING] default toolchain implicitly overridden with `test-toolchain` by environment variable
 |
 = [HELP] use `cargo +stable install` if you meant to use the stable toolchain
 = [NOTE] rustup selects the toolchain based on the parent environment and not the environment of the package being installed
[COMPILING] foo v0.0.1
[FINISHED] `release` profile [optimized] target(s) in [ELAPSED]s
[INSTALLING] [ROOT]/home/.cargo/bin/foo[EXE]
[INSTALLED] package `foo v0.0.1` (executable `foo[EXE]`)
[WARNING] be sure to add `[ROOT]/home/.cargo/bin` to your PATH to be able to run the installed binaries

"#]],
    );
}

#[cargo_test]
fn cargo_install_with_toolchain_source_path_override() {
    cargo_install_with_toolchain_source(
        Some("path-override"),
        str![[r#"
[..]/cargo[EXE]` proxy running
[UPDATING] `dummy-registry` index
[DOWNLOADING] crates ...
[DOWNLOADED] foo v0.0.1 (registry `dummy-registry`)
[INSTALLING] foo v0.0.1
[WARNING] default toolchain implicitly overridden with `test-toolchain` by rustup directory override
 |
 = [HELP] use `cargo +stable install` if you meant to use the stable toolchain
 = [NOTE] rustup selects the toolchain based on the parent environment and not the environment of the package being installed
[COMPILING] foo v0.0.1
[FINISHED] `release` profile [optimized] target(s) in [ELAPSED]s
[INSTALLING] [ROOT]/home/.cargo/bin/foo[EXE]
[INSTALLED] package `foo v0.0.1` (executable `foo[EXE]`)
[WARNING] be sure to add `[ROOT]/home/.cargo/bin` to your PATH to be able to run the installed binaries

"#]],
    );
}

#[cargo_test]
fn cargo_install_with_toolchain_source_toolchain_file() {
    cargo_install_with_toolchain_source(
        Some("toolchain-file"),
        str![[r#"
[..]/cargo[EXE]` proxy running
[UPDATING] `dummy-registry` index
[DOWNLOADING] crates ...
[DOWNLOADED] foo v0.0.1 (registry `dummy-registry`)
[INSTALLING] foo v0.0.1
[WARNING] default toolchain implicitly overridden with `test-toolchain` by rustup toolchain file
 |
 = [HELP] use `cargo +stable install` if you meant to use the stable toolchain
 = [NOTE] rustup selects the toolchain based on the parent environment and not the environment of the package being installed
[COMPILING] foo v0.0.1
[FINISHED] `release` profile [optimized] target(s) in [ELAPSED]s
[INSTALLING] [ROOT]/home/.cargo/bin/foo[EXE]
[INSTALLED] package `foo v0.0.1` (executable `foo[EXE]`)
[WARNING] be sure to add `[ROOT]/home/.cargo/bin` to your PATH to be able to run the installed binaries

"#]],
    );
}

#[cargo_test]
fn cargo_install_with_toolchain_source_unrecognized() {
    cargo_install_with_toolchain_source(
        Some("unrecognized source"),
        str![[r#"
[..]/cargo[EXE]` proxy running
[UPDATING] `dummy-registry` index
[DOWNLOADING] crates ...
[DOWNLOADED] foo v0.0.1 (registry `dummy-registry`)
[INSTALLING] foo v0.0.1
[COMPILING] foo v0.0.1
[FINISHED] `release` profile [optimized] target(s) in [ELAPSED]s
[INSTALLING] [ROOT]/home/.cargo/bin/foo[EXE]
[INSTALLED] package `foo v0.0.1` (executable `foo[EXE]`)
[WARNING] be sure to add `[ROOT]/home/.cargo/bin` to your PATH to be able to run the installed binaries

"#]],
    );
}

fn cargo_install_with_toolchain_source(source: Option<&str>, stderr: impl snapbox::IntoData) {
    let mut builder = RustupEnvironmentBuilder::new();
    builder.call_cargo_under_test();
    builder.env("RUSTUP_TOOLCHAIN", "test-toolchain");
    if let Some(source) = source {
        builder.env("RUSTUP_TOOLCHAIN_SOURCE", source);
    }
    let RustupEnvironment {
        cargo_bin,
        rustup_home: _,
        cargo_toolchain_exe: _,
    } = builder.build();

    Package::new("foo", "0.0.1")
        .file("src/main.rs", "fn main() {{}}")
        .publish();

    let mut p = process(cargo_bin.join("cargo"));
    p.arg_line("install foo");
    execs()
        .with_process_builder(p)
        .with_stderr_data(stderr)
        .run();
    assert_has_installed_exe(cargo_home(), "foo");
}

fn setup_fork_short_toolchain_env(rustup_home: &Path) -> PathBuf {
    for name in ["a", "b"] {
        let bin = rustup_home
            .join("toolchains")
            .join(format!("{name}-test-host"))
            .join("bin");
        bin.mkdir_p();
        let id = format!("test-toolchain: {name}");
        rustc_wrapper(&bin, &format!("rustc {name} running"), Some(&id));
    }

    // `rustc` and `rustup` proxies resolving a short name the way rustup does.
    let cargo_bin = home().join(".cargo").join("bin");
    cargo_bin.mkdir_p();
    let proxy = make_exe(
        &cargo_bin,
        "rustc",
        r#"
            let mut args = std::env::args_os();
            let stem = std::path::PathBuf::from(args.next().unwrap())
                .file_stem()
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned();
            let home = std::env::var_os("RUSTUP_HOME")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| env!("CARGO_RUSTUP_TEST_rustup_home").into());
            let short = std::env::var("RUSTUP_TOOLCHAIN").expect("RUSTUP_TOOLCHAIN");
            let full = if home.join("toolchains").join(&short).exists() {
                short.clone()
            } else {
                format!("{short}-test-host")
            };
            let args: Vec<_> = args.collect();
            if stem == "rustup" {
                assert_eq!(args, ["show", "active-toolchain"]);
                if let Some(marker) = std::env::var_os("CARGO_RUSTUP_TEST_RUSTUP_CALLED") {
                    std::fs::write(marker, b"1").unwrap();
                }
                println!("{full} (overridden by environment variable RUSTUP_TOOLCHAIN)");
                return;
            }
            assert_eq!(stem, "rustc");
            eprintln!("rustc proxy running");
            let rustc = home.join("toolchains").join(&full).join("bin").join("rustc");
            let r = std::process::Command::new(rustc).args(args).status();
            std::process::exit(r.unwrap().code().unwrap_or(2));
        "#,
        &[("CARGO_RUSTUP_TEST_rustup_home", rustup_home.to_path_buf())],
    );
    fs::hard_link(
        &proxy,
        cargo_bin.join("rustup").with_extension(EXE_EXTENSION),
    )
    .unwrap();
    cargo_bin
}

/// This fork replaces the rustup `cargo` proxy, so rustup no longer sets
/// `RUSTUP_HOME` and the full toolchain name for it. Users switch toolchains
/// with a short name in `RUSTUP_TOOLCHAIN` (`1.99.1` for
/// `1.99.1-x86_64-pc-windows-msvc`). Cargo must still tell the toolchains
/// apart instead of reusing what it learned about the previous one, and with
/// it the units that one built.
#[cargo_test]
fn fork_short_toolchain_name_without_rustup_home() {
    let rustup_home = home().join(".rustup");
    let cargo_bin = setup_fork_short_toolchain_env(&rustup_home);

    let p = project().file("src/lib.rs", "").build();
    let path = prepend_path(&cargo_bin);
    let check = |toolchain: &str| {
        let mut execs = p.cargo("check");
        execs
            .env_remove("__CARGO_FORK_DEFAULTS_OPT_OUT")
            .env_remove("RUSTUP_HOME")
            .env("RUSTUP_TOOLCHAIN", toolchain)
            .env("PATH", &path);
        execs
    };
    check("a")
        .with_stderr_contains("[CHECKING] foo v0.0.1 ([ROOT]/foo)")
        .with_stderr_contains("rustc a running")
        .with_stderr_does_not_contain("rustc b running")
        .run();
    check("b")
        .with_stderr_contains("[CHECKING] foo v0.0.1 ([ROOT]/foo)")
        .with_stderr_contains("rustc b running")
        .with_stderr_does_not_contain("rustc a running")
        .run();
}

/// The rustup proxy puts the toolchain's `lib` directory on the dynamic
/// loader's search path for whatever it runs. This fork is run directly
/// instead, and Cargo then runs the toolchain's `rustc` directly too, so the
/// fork must set that path itself: on macOS the toolchain's `rust-objcopy`
/// finds `libLLVM.dylib` only through it.
#[cfg(unix)]
#[cargo_test]
fn fork_sets_toolchain_loader_path() {
    let toolchain = home()
        .join(".rustup")
        .join("toolchains")
        .join("t-test-host");
    let bin = toolchain.join("bin");
    bin.mkdir_p();
    toolchain.join("lib").mkdir_p();
    // The toolchain's `rustc` reports the first loader path entry it sees.
    let inner = bin.join("rustc-inner");
    fs::rename(real_rustc_wrapper(&bin, "rustc t running"), &inner).unwrap();
    make_exe(
        &bin,
        "rustc",
        r#"
            let var = if cfg!(target_os = "macos") {
                "DYLD_FALLBACK_LIBRARY_PATH"
            } else {
                "LD_LIBRARY_PATH"
            };
            let first = std::env::var_os(var)
                .and_then(|v| std::env::split_paths(&v).next())
                .unwrap_or_default();
            eprintln!("loader path starts with {}", first.display());
            let r = std::process::Command::new(env!("CARGO_RUSTUP_TEST_inner"))
                .args(std::env::args_os().skip(1))
                .status();
            std::process::exit(r.unwrap().code().unwrap_or(2));
        "#,
        &[("CARGO_RUSTUP_TEST_inner", inner)],
    );

    // `rustc` and `rustup` proxies, hard links of one binary as rustup's are.
    let cargo_bin = home().join(".cargo").join("bin");
    cargo_bin.mkdir_p();
    let proxy = make_exe(
        &cargo_bin,
        "rustc",
        r#"
            let mut args = std::env::args_os();
            let stem = std::path::PathBuf::from(args.next().unwrap())
                .file_stem()
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned();
            let args: Vec<_> = args.collect();
            if stem == "rustup" {
                assert_eq!(args, ["show", "active-toolchain"]);
                println!("t-test-host (default)");
                return;
            }
            let rustc = std::path::Path::new(env!("CARGO_RUSTUP_TEST_bin")).join("rustc");
            let r = std::process::Command::new(rustc).args(args).status();
            std::process::exit(r.unwrap().code().unwrap_or(2));
        "#,
        &[("CARGO_RUSTUP_TEST_bin", bin.clone())],
    );
    fs::hard_link(
        &proxy,
        cargo_bin.join("rustup").with_extension(EXE_EXTENSION),
    )
    .unwrap();

    let p = project().file("src/lib.rs", "").build();
    let path = prepend_path(&cargo_bin);
    let lib = "loader path starts with [ROOT]/home/.rustup/toolchains/t-test-host/lib";
    // Run directly: the fork pins the toolchain itself.
    p.cargo("check")
        .env_remove("__CARGO_FORK_DEFAULTS_OPT_OUT")
        .env_remove("RUSTUP_HOME")
        .env_remove("RUSTUP_TOOLCHAIN")
        .env("PATH", &path)
        .with_stderr_contains("rustc t running")
        .with_stderr_contains(lib)
        .run();
    // Toolchain already pinned, as by `rustup run` for `cargo +t`.
    p.cargo("check")
        .env_remove("__CARGO_FORK_DEFAULTS_OPT_OUT")
        .env("RUSTUP_HOME", home().join(".rustup"))
        .env("RUSTUP_TOOLCHAIN", "t-test-host")
        .env("PATH", &path)
        .arg("--release")
        .with_stderr_contains("rustc t running")
        .with_stderr_contains(lib)
        .run();
}

/// When `RUSTUP_HOME` is already set in the environment (for example an XDG
/// layout) and `RUSTUP_TOOLCHAIN` is a short name like `1.99.1` or `stable`,
/// Cargo must still resolve the full toolchain directory name so that
/// `.rustc_info.json` caching and the rustup-proxy bypass work. When
/// `RUSTUP_TOOLCHAIN` already names a toolchain directory under `RUSTUP_HOME`
/// or is an absolute path, Cargo skips invoking `rustup`.
#[cargo_test]
fn fork_short_toolchain_name_with_rustup_home() {
    let rustup_home = root().join("xdg-rustup");
    let cargo_bin = setup_fork_short_toolchain_env(&rustup_home);
    let rustup_called = root().join("rustup-called");

    let p = project().file("src/lib.rs", "").build();
    let path = prepend_path(&cargo_bin);
    let check = |toolchain: &OsStr| {
        let mut execs = p.cargo("check");
        execs
            .env_remove("__CARGO_FORK_DEFAULTS_OPT_OUT")
            .env("RUSTUP_HOME", &rustup_home)
            .env("RUSTUP_TOOLCHAIN", toolchain)
            .env("CARGO_RUSTUP_TEST_RUSTUP_CALLED", &rustup_called)
            .env("PATH", &path);
        execs
    };

    // Short name with RUSTUP_HOME set: resolves via rustup, bypasses rustc
    // proxy, and enables `.rustc_info.json` caching.
    check(OsStr::new("a"))
        .with_stderr_contains("[CHECKING] foo v0.0.1 ([ROOT]/foo)")
        .with_stderr_contains("rustc a running")
        .with_stderr_does_not_contain("rustc proxy running")
        .with_stderr_does_not_contain("rustc b running")
        .run();
    assert!(rustup_called.exists());
    let build_dir = fs::read_dir(cargo_home().join("targets"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.file_name().unwrap().to_str().unwrap().starts_with("foo-"))
        .expect("shared build dir for foo");
    assert!(build_dir.join(".rustc_info.json").is_file());

    // Switching to another short name compiles with that toolchain instead of
    // reusing the first toolchain's units.
    fs::remove_file(&rustup_called).unwrap();
    check(OsStr::new("b"))
        .with_stderr_contains("[CHECKING] foo v0.0.1 ([ROOT]/foo)")
        .with_stderr_contains("rustc b running")
        .with_stderr_does_not_contain("rustc proxy running")
        .with_stderr_does_not_contain("rustc a running")
        .run();
    assert!(rustup_called.exists());

    // Already canonical directory name under RUSTUP_HOME/toolchains: fast path
    // skips invoking `rustup` and still bypasses the `rustc` proxy.
    fs::remove_file(&rustup_called).unwrap();
    check(OsStr::new("a-test-host"))
        .with_stderr_does_not_contain("rustc proxy running")
        .run();
    assert!(!rustup_called.exists());

    // Absolute path toolchain: fast path skips invoking `rustup` and bypasses
    // the `rustc` proxy.
    let abs_toolchain = rustup_home.join("toolchains").join("a-test-host");
    check(abs_toolchain.as_os_str())
        .with_stderr_does_not_contain("rustc proxy running")
        .run();
    assert!(!rustup_called.exists());
}
