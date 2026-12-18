//! Management of the directory layout of a build
//!
//! The directory layout is a little tricky at times, hence a separate file to
//! house this logic. Cargo stores build artifacts in two directories: `artifact-dir` and
//! `build-dir`
//!
//! ## `artifact-dir` layout
//!
//! `artifact-dir` is where final artifacts like binaries are stored.
//! The `artifact-dir` layout is consider part of the public API and
//! cannot be easily changed.
//!
//! ```text
//! <artifact-dir>/
//!
//!     # Compilation files are grouped by build target and profile.
//!     # The target is omitted if not explicitly specified.
//!     [<target>]/<profile>/ # e.g. `debug` / `release`
//!
//!         # File used to lock the directory to prevent multiple cargo processes
//!         # from using it at the same time.
//!         .cargo-lock
//!
//!         # Root directory for all compiled examples.
//!         examples/
//!
//!     # Output from rustdoc
//!     doc/
//!
//!     # Output from `cargo package` to build a `.crate` file.
//!     package/
//! ```
//!
//! ## `build-dir` layout
//!
//! `build-dir` is where intermediate build artifacts are stored.
//! The `build-dir` layout is considered an internal implementation detail of Cargo
//! meaning that we can change this if needed. However, in reality many tools rely on
//! implementation details of Cargo so breaking changes need to be done carefully.
//!
//! Note that the build-dir layout was changed in Rust 1.100.0
//!
//! ```text
//! <build-dir>/
//!
//!     # Cache of `rustc -Vv` output for performance.
//!     .rustc-info.json
//!
//!     # Compilation files are grouped by build target and profile.
//!     # The target is omitted if not explicitly specified.
//!     [<target>]/<profile>/ # e.g. `debug` / `release`
//!
//!         # File used to lock the directory to prevent multiple cargo processes
//!         # from using it at the same time.
//!         .cargo-lock
//!
//!         # Directory used to store incremental data for the compiler (when
//!         # incremental is enabled.
//!         incremental/
//!
//!         # Main directory for storing build unit related files.
//!         # Files are organized by Cargo build unit (`$pkgname/$META`) so that
//!         # related files are stored in a single directory.
//!         build/
//!
//!             # This is the location at which the output of all files related to
//!             # a given build unit. These files are organized together so that we can
//!             # treat this directly like a single unit for locking and caching.
//!             $pkgname/
//!                 $META/
//!                     # The general purpose output directory for build units.
//!                     # For compilation units, the rustc artifact will be located here.
//!                     # For build script run units, this is the $OUT_DIR
//!                     out/
//!
//!                         # For artifact dependency units, the output is nested by the kind
//!                         artifact/$kind
//!
//!                     # Directory that holds all of the fingerprint files for the build unit.
//!                     fingerprint/
//!                         # Set of source filenames for this package.
//!                         dep-lib-$targetname
//!                         # Timestamp when this unit was last built or execution for build scripts.
//!                         lib-$targetname.timestamp
//!                         # The fingerprint hash.
//!                         lib-$targetname
//!                         # Detailed information used for logging the reason why
//!                         # something is being recompiled.
//!                         lib-$targetname.json
//!                         # The console output from the compiler. This is cached
//!                         # so that warnings can be redisplayed for "fresh" units.
//!                         output-lib-$targetname
//!
//!                     # Directory for "execution" units that spawn a process (excluding compilation with
//!                     # rustc). Contains the process execution details.
//!                     # Currently the only execution unit Cargo supports is running build script
//!                     # binaries.
//!                     run/
//!                         # Stdout output from the process.
//!                         stdout
//!                         # Stderr output from the process.
//!                         stderr
//!                         # Path to `out`, used to help when the target directory is
//!                         # moved. (build scripts)
//!                         root-output
//!
//!     # Used by `cargo package` and `cargo publish` to build a `.crate` file.
//!     package/
//!
//!     # Experimental feature for generated build scripts.
//!     .metabuild/
//! ```
//!
//! When cross-compiling, the layout is the same, except it appears in
//! `target/$TUPLE`.

use std::path::{Path, PathBuf};

use cargo_util::paths;

use crate::compiler::CompileTarget;
use crate::util::flock::is_on_nfs_mount;
use crate::util::{CargoResult, FileLock, Filesystem, short_hash, try_canonicalize};
use crate::workspace::Workspace;

/// Contains the paths of all target output locations.
///
/// See module docs for more information.
pub struct Layout {
    artifact_dir: Option<ArtifactDirLayout>,
    build_dir: BuildDirLayout,
    /// Build units of registry and git packages, shared by every workspace
    /// using the default build-dir. See [`Workspace::shared_deps_dir`].
    shared_build_dir: Option<BuildDirLayout>,
    _lock: Option<FileLock>,
}

/// Names the checkout lock file in the environment of every process a build
/// spawns, see [`lock_checkout`].
pub const CHECKOUT_LOCK_ENV: &str = "__CARGO_FORK_CHECKOUT_LOCK";

/// Takes the lock that lets one Cargo at a time build a checkout.
///
/// Fine-grain locking lets Cargos of one build-dir hold shared locks on
/// their units and take exclusive ones on the units they rebuild. Two Cargos
/// of the same checkout plan the same dirty units, so each one waits for
/// locks the other holds. Taking this lock first, before any unit lock,
/// makes them run one after the other, as the single build-dir lock of stock
/// Cargo does. Checkouts at other paths take other locks and stay parallel.
///
/// Returns `None` when fine-grain locking is off (the build-dir lock is
/// exclusive then) or the build-dir is on NFS. Otherwise returns the lock
/// file path and the lock. The lock is `None` when a Cargo up the process
/// tree, such as the one that runs this build's build script, holds it: it
/// exports the path in [`CHECKOUT_LOCK_ENV`], and waiting for it would never end.
pub fn lock_checkout(ws: &Workspace<'_>) -> CargoResult<Option<(PathBuf, Option<FileLock>)>> {
    if !ws.gctx().cli_unstable().fine_grain_locking {
        return Ok(None);
    }
    let build_root = ws.build_dir();
    // Create the directories in the order `Layout::new` does, so that the
    // outer one is still created, and excluded from backups, by this call
    // when one contains the other.
    for dir in outer_first(
        ws.target_dir().as_path_unlocked(),
        build_root.as_path_unlocked(),
    ) {
        paths::create_dir_all_excluded_from_backups_atomic(dir)?;
    }
    if is_on_nfs_mount(build_root.as_path_unlocked()) {
        return Ok(None);
    }
    let root = try_canonicalize(ws.root()).unwrap_or_else(|_| ws.root().to_path_buf());
    let name = format!(".cargo-checkout-lock-{}", short_hash(&root));
    let path = build_root.as_path_unlocked().join(&name);
    if ws.gctx().get_env_os(CHECKOUT_LOCK_ENV) == Some(path.as_os_str()) {
        return Ok(Some((path, None)));
    }
    let lock = build_root.open_rw_exclusive_create(name, ws.gctx(), "checkout")?;
    Ok(Some((path, Some(lock))))
}

impl Layout {
    /// Calculate the paths for build output, lock the build directory, and return as a Layout.
    ///
    /// This function will block if the directory is already locked.
    ///
    /// `dest` should be the final artifact directory name. Currently either
    /// "debug" or "release".
    pub fn new(
        ws: &Workspace<'_>,
        target: Option<CompileTarget>,
        dest: &str,
        must_take_artifact_dir_lock: bool,
        must_take_build_dir_lock_exclusively: bool,
    ) -> CargoResult<Layout> {
        let mut root = ws.target_dir();
        let mut build_root = ws.build_dir();
        if let Some(target) = target {
            root.push(target.short_name());
            build_root.push(target.short_name());
        }
        let profile = dest;
        let build_dest = build_root.join(dest);
        let dest = root.join(dest);
        // If the root directory doesn't already exist go ahead and create it
        // here. Use this opportunity to exclude it from backups as well if the
        // system supports it since this is a freshly created folder.
        //
        // Only the created directory is excluded, not the parents created
        // along the way, so when one root contains the other, as with a
        // `--target-dir` inside `build.build-dir`, the outer one is created
        // first.
        for dir in outer_first(root.as_path_unlocked(), build_root.as_path_unlocked()) {
            paths::create_dir_all_excluded_from_backups_atomic(dir)?;
        }

        // Now that the excluded from backups target root is created we can create the
        // actual destination (sub)subdirectory.
        paths::create_dir_all(dest.as_path_unlocked())?;

        let build_dir_lock = if is_on_nfs_mount(build_root.as_path_unlocked()) {
            None
        } else {
            if ws.gctx().cli_unstable().fine_grain_locking && !must_take_build_dir_lock_exclusively
            {
                Some(build_dest.open_ro_shared_create(
                    ".cargo-build-lock",
                    ws.gctx(),
                    "build directory",
                )?)
            } else {
                Some(build_dest.open_rw_exclusive_create(
                    ".cargo-build-lock",
                    ws.gctx(),
                    "build directory",
                )?)
            }
        };
        let build_root = build_root.into_path_unlocked();
        let build_dest = build_dest.as_path_unlocked();

        // We take a shared lock on `.cargo-lock` to make sure we don't run currently with
        // older versions of Cargo (including tools that use Cargo as a library) that don't support
        // `.cargo-build-lock`.
        let lock = if is_on_nfs_mount(root.as_path_unlocked()) {
            None
        } else {
            Some(dest.open_ro_shared_create(".cargo-lock", ws.gctx(), "artifact directory")?)
        };

        let artifact_dir = if must_take_artifact_dir_lock {
            // For now we don't do any more finer-grained locking on the artifact
            // directory, so just lock the entire thing for the duration of this
            // compile.
            let artifact_dir_lock = if is_on_nfs_mount(root.as_path_unlocked()) {
                None
            } else {
                Some(dest.open_rw_exclusive_create(
                    ".cargo-artifact-lock",
                    ws.gctx(),
                    "artifact directory",
                )?)
            };
            let root = root.into_path_unlocked();
            let dest = dest.into_path_unlocked();
            Some(ArtifactDirLayout {
                dest: dest.clone(),
                examples: dest.join("examples"),
                doc: root.join("doc"),
                timings: root.join("cargo-timings"),
                _lock: artifact_dir_lock,
            })
        } else {
            None
        };
        let shared_build_dir = match ws.shared_deps_dir() {
            Some(mut shared_root)
                if ws.gctx().cli_unstable().fine_grain_locking
                    && !must_take_build_dir_lock_exclusively =>
            {
                if let Some(target) = target {
                    shared_root.push(target.short_name());
                }
                let shared_dest = Filesystem::new(shared_root.join(profile));
                paths::create_dir_all_excluded_from_backups_atomic(&shared_root)?;
                paths::create_dir_all(shared_dest.as_path_unlocked())?;
                let lock = if is_on_nfs_mount(&shared_root) {
                    None
                } else {
                    Some(shared_dest.open_ro_shared_create(
                        ".cargo-build-lock",
                        ws.gctx(),
                        "shared build directory",
                    )?)
                };
                Some(BuildDirLayout::new(
                    shared_root,
                    shared_dest.as_path_unlocked(),
                    lock,
                ))
            }
            _ => None,
        };
        Ok(Layout {
            artifact_dir,
            shared_build_dir,
            build_dir: BuildDirLayout {
                root: build_root.clone(),
                build: build_dest.join("build"),
                incremental: build_dest.join("incremental"),
                tmp: build_root.join("tmp"),
                _lock: build_dir_lock,
            },
            _lock: lock,
        })
    }

    /// Makes sure all directories stored in the Layout exist on the filesystem.
    pub fn prepare(&mut self) -> CargoResult<()> {
        if let Some(ref mut artifact_dir) = self.artifact_dir {
            artifact_dir.prepare()?;
        }
        self.build_dir.prepare()?;
        if let Some(ref mut shared) = self.shared_build_dir {
            shared.prepare()?;
        }

        Ok(())
    }

    pub fn artifact_dir(&self) -> Option<&ArtifactDirLayout> {
        self.artifact_dir.as_ref()
    }

    pub fn build_dir(&self) -> &BuildDirLayout {
        &self.build_dir
    }

    /// The build-dir shared between workspaces, if any.
    pub fn shared_build_dir(&self) -> Option<&BuildDirLayout> {
        self.shared_build_dir.as_ref()
    }
}

/// Orders two directories so that one that contains the other comes first.
pub fn outer_first<'a>(a: &'a Path, b: &'a Path) -> [&'a Path; 2] {
    if a.starts_with(b) { [b, a] } else { [a, b] }
}

pub struct ArtifactDirLayout {
    /// The final artifact destination: `<artifact-dir>/debug` (or `release`).
    dest: PathBuf,
    /// The directory for examples
    examples: PathBuf,
    /// The directory for rustdoc output
    doc: PathBuf,
    /// The directory for --timings output
    timings: PathBuf,
    /// The lockfile for a build (`.cargo-lock`). Will be unlocked when this
    /// struct is `drop`ped.
    _lock: Option<FileLock>,
}

impl ArtifactDirLayout {
    /// Makes sure all directories stored in the Layout exist on the filesystem.
    pub fn prepare(&mut self) -> CargoResult<()> {
        paths::create_dir_all(&self.examples)?;

        Ok(())
    }
    /// Fetch the destination path for final artifacts  (`/…/target/debug`).
    pub fn dest(&self) -> &Path {
        &self.dest
    }
    /// Fetch the examples path.
    pub fn examples(&self) -> &Path {
        &self.examples
    }
    /// Fetch the doc path.
    pub fn doc(&self) -> &Path {
        &self.doc
    }
    /// Fetch the cargo-timings path.
    pub fn timings(&self) -> &Path {
        &self.timings
    }
}

pub struct BuildDirLayout {
    /// The root directory: `/path/to/build-dir`.
    /// If cross compiling: `/path/to/build-dir/$TUPLE`.
    root: PathBuf,
    /// The primary directory for build files
    build: PathBuf,
    /// The directory for incremental files
    incremental: PathBuf,
    /// The directory for temporary data of integration tests and benches
    tmp: PathBuf,
    /// The lockfile for a build (`.cargo-lock`). Will be unlocked when this
    /// struct is `drop`ped.
    ///
    /// Will be `None` when the build-dir and target-dir are the same path as we cannot
    /// lock the same path twice.
    _lock: Option<FileLock>,
}

impl BuildDirLayout {
    fn new(root: PathBuf, dest: &Path, lock: Option<FileLock>) -> BuildDirLayout {
        BuildDirLayout {
            build: dest.join("build"),
            incremental: dest.join("incremental"),
            tmp: root.join("tmp"),
            root,
            _lock: lock,
        }
    }

    /// Makes sure all directories stored in the Layout exist on the filesystem.
    pub fn prepare(&mut self) -> CargoResult<()> {
        paths::create_dir_all(&self.incremental)?;
        paths::create_dir_all(&self.build)?;

        Ok(())
    }
    /// Fetch the output path for build units.
    pub fn out(&self, pkg_dir: &str) -> PathBuf {
        let mut build_dir = self.build_unit(pkg_dir);
        // This function can be somewhat hot for packages with many dependencies, so reuse the
        // PathBuf allocation here.
        build_dir.push("out");
        build_dir
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
    /// Fetch the incremental path.
    pub fn incremental(&self) -> &Path {
        &self.incremental
    }
    /// Fetch the fingerprint path.
    pub fn fingerprint(&self, pkg_dir: &str) -> PathBuf {
        self.build_unit(pkg_dir).join("fingerprint")
    }
    /// Fetch the build path.
    pub fn build(&self) -> &Path {
        &self.build
    }
    /// Fetch the build script execution path.
    pub fn build_script_execution(&self, pkg_dir: &str) -> PathBuf {
        self.build_unit(pkg_dir).join("run")
    }
    /// Fetch the artifact path.
    pub fn artifact(&self, pkg_dir: &str, kind: &str) -> PathBuf {
        self.build_unit(pkg_dir).join("artifact").join(kind)
    }
    /// Fetch the build unit path
    pub fn build_unit(&self, pkg_dir: &str) -> PathBuf {
        self.build().join(pkg_dir)
    }
    /// Create and return the tmp path.
    pub fn prepare_tmp(&self) -> CargoResult<&Path> {
        paths::create_dir_all(&self.tmp)?;
        Ok(&self.tmp)
    }
}

pub struct SharedStorageLayout {
    /// Content addressed files partitioned by `hash[..2]/hash[2..]`.
    pub objects: PathBuf,
    /// Last used timestamps of build manifests, named by the manifest's object hash.
    /// These are the roots for garbage collecting `objects`.
    pub build_index: PathBuf,
    /// Staging area for files being inserted into `objects`.
    pub staging: PathBuf,
}

impl SharedStorageLayout {
    pub fn new(root: &Path) -> Self {
        Self {
            objects: root.join("objects"),
            build_index: root.join("build-index"),
            staging: root.join(".staging"),
        }
    }

    /// Returns the path of the object with the given hex encoded hash.
    pub fn object(&self, hash: &str) -> PathBuf {
        self.objects.join(&hash[..2]).join(&hash[2..])
    }

    /// Returns the path of the last-used timestamp for the build manifest with the given hash.
    pub fn build_index_entry(&self, hash: &str) -> PathBuf {
        self.build_index.join(&hash[..2]).join(&hash[2..])
    }
}
