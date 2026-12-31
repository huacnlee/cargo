//! Automatic garbage collection of the build-dir.
//!
//! Every distinct set of features, profile settings, `RUSTFLAGS` or compiler
//! version produces new build units (see `compute_metadata`) instead of
//! overwriting old ones, so without cleanup the build-dir only ever grows.
//!
//! After each successful build this module:
//!
//! 1. Marks every build unit of the current unit graph as used by touching
//!    `<build-unit>/.cargo-last-use`.
//! 2. At most once per `build.gc.frequency`, collects the whole build-dir of
//!    the workspace (every `[<target>]/<profile>/` in it) as one pool. Oldest
//!    first, it removes
//!    * build units (`build/<pkg>/<hash>/`) not used for `build.gc.max-unused`,
//!    * incremental session dirs (`incremental/<crate>-<id>/`) likewise, and
//!      all but the [`KEEP_INCREMENTAL`] most recent of each crate (every
//!      checkout, feature set and profile gets its own),
//!    * leftovers from the old layout (`deps/`, `.fingerprint/`,
//!      `build/<pkg>-<hash>/`),
//!
//!    * entries of `tmp/` (`CARGO_TARGET_TMPDIR`, which tests write to and
//!      nothing cleans) unused for `build.gc.max-unused`,
//!
//!    then keeps removing the least recently used ones while the build-dir is
//!    larger than `build.gc.max-size`.
//! 3. In the same pass, removes the binaries and libraries in the target-dir
//!    (`./target/<profile>/`) that no build unit holds any more: they are
//!    hard links to a unit's outputs, so they cost nothing until the unit is
//!    collected, and then keep its whole size alive. Only files unchanged for
//!    `build.gc.max-unused` are removed; a build links them again.
//!
//! The build-dir shared by all projects for registry and git dependencies
//! (see [`Workspace::shared_deps_dir`]) is collected the same way, after the
//! build-dir of the workspace, with its own limits: units unused for
//! `build.gc.shared-max-unused` (7 days by default) are removed, then the least
//! recently used ones while it is larger than `build.gc.shared-max-size`
//! (50 GiB by default). Projects use it at different times, so a day without
//! a build of one project must not throw away its dependencies.
//!
//! A dependency is rebuilt in a new unit whenever anything below it changes
//! (a `cargo update`, another project's lockfile, a new upstream snapshot), so
//! the shared build-dir collects many variants of the same crate with the same
//! features and flags. Each unit records that variant (`.cargo-variant`); a
//! unit whose variant a newer unit has built since is removed after
//! `build.gc.max-unused` instead of `build.gc.shared-max-unused`. The newest
//! unit of each variant still waits the full week.
//!
//! In the same pass, the build-dirs of other projects in
//! `{cargo-cache-home}/targets/` are collected too, since nothing else would
//! ever collect a project that is not built again (a deleted checkout, a
//! repository you stopped working on, the worktree of a finished task):
//!
//! * a project no build has used for `build.gc.max-unused` loses its
//!   incremental dirs (they only speed up the next edit, and are usually the
//!   larger part of a project) and stale `tmp/` entries; its units stay, so
//!   coming back to it rebuilds nothing,
//! * one no build has used for `build.gc.shared-max-unused` is removed whole;
//!   its dependencies are gone from the shared build-dir by then anyway,
//! * then the least recently built ones are removed whole while all of them
//!   together are larger than `build.gc.projects-max-size` (50 GiB by
//!   default), except those built within the last 6 hours, so that working
//!   on more projects than fit does not rebuild them over and over,
//! * and while the disk has less than 5% free (at most 20 GiB), the least
//!   recently built ones go whatever their age: a full disk fails every
//!   build. `projects-max-size = "none"` turns both off.
//!
//! Directories a Cargo without this build-dir (e.g. the rustup proxy's) left
//! in the target-dir (`./target/<profile>/{deps,incremental,build,.fingerprint}`)
//! are removed once nothing has written to them for an hour: this Cargo never
//! uses them, so nothing else would remove them.
//!
//! Units of the current build are never removed, nor are units another Cargo
//! holds a lock on (`-Zfine-grain-locking` keeps a shared lock on every unit
//! a build uses), nor incremental dirs a running rustc has locked.
//! Removing anything else is always safe: at worst it is rebuilt. Only the
//! new build-dir layout is handled.
//!
//! [`Workspace::shared_deps_dir`]: crate::workspace::Workspace::shared_deps_dir

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use cargo_util::paths;
use filetime::FileTime;
use tracing::debug;

use crate::compiler::BuildRunner;
use crate::compiler::fingerprint;
use crate::compiler::locking::{GC_LOCK_FILE, is_gc_lock_file, unit_gc_lock_path};
use crate::compiler::shared_units::{self, OUT_LINKS_DIR, VARIANTS_DIR};
use crate::util::flock;
use crate::util::time_span::maybe_parse_time_span;
use crate::util::{CargoResult, HumanBytes};
use crate::workspace::features;
use crate::workspace::gc::parse_human_size;
use cargo_util::collections::{HashMap, HashSet};

/// Marker touched in every build unit used by a build.
const LAST_USE_FILE: &str = ".cargo-last-use";
/// What a path package's unit is built as apart from its files and those of
/// its dependencies, see [`collect_superseded`].
const SLOT_FILE: &str = ".cargo-slot";
/// The checkouts that used a path package's unit, one per line.
const USERS_FILE: &str = ".cargo-users";
/// The crate, target, features, profile and flags of a shared unit: what
/// stays the same when only its dependencies change.
const VARIANT_FILE: &str = ".cargo-variant";
/// Marker recording when a build-dir was last collected.
const LAST_GC_FILE: &str = ".cargo-gc-last";
/// `<unix seconds> <bytes>` lines: what each recent build used.
const BUILD_SIZES_FILE: &str = ".cargo-gc-sizes";
/// The size of a whole project build-dir when it was last measured.
const SIZE_CACHE_FILE: &str = ".cargo-gc-du";

const DEFAULT_MAX_UNUSED: Duration = Duration::from_secs(24 * 60 * 60);
const DEFAULT_SHARED_MAX_UNUSED: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const DEFAULT_SHARED_MAX_SIZE: u64 = 50 * 1024 * 1024 * 1024;
const DEFAULT_PROJECTS_MAX_SIZE: u64 = 50 * 1024 * 1024 * 1024;
/// Projects built this recently are kept over `build.gc.projects-max-size`.
const RECENT_PROJECT: Duration = Duration::from_secs(6 * 60 * 60);
/// The most free space a collection keeps on the disk, see [`min_free_space`].
const MAX_MIN_FREE_SPACE: u64 = 20 * 1024 * 1024 * 1024;
/// How long the target-dir directories of another Cargo must be left alone
/// before they are removed, so that a build running with it is not disturbed.
const FOREIGN_OUTPUTS_MAX_UNUSED: Duration = Duration::from_secs(60 * 60);
const DEFAULT_FREQUENCY: Duration = Duration::from_secs(60 * 60);
/// Shorter retry cooldown when GC left a build-dir over budget because
/// concurrent builds held locks on remaining units.
const RETRY_DELAY: Duration = Duration::from_secs(60);
/// Incremental dirs kept per crate name, the most recently used first.
const KEEP_INCREMENTAL: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq)]
enum MaxSize {
    None,
    Bytes(u64),
    /// Twice the largest build within `max-unused`: bounded by the project's
    /// own size, with room for one more configuration (e.g. `test` or another
    /// worktree), and not shrunk by a small build such as a one-crate check.
    Auto,
}

#[derive(Debug, PartialEq)]
struct GcSettings {
    max_unused: Duration,
    max_size: MaxSize,
    /// Age limit for the shared build-dir and for whole idle projects.
    shared_max_unused: Duration,
    /// Limit for the shared build-dir; `Auto` is not used there.
    shared_max_size: MaxSize,
    /// Limit for the build-dirs of all other projects together; `Auto` is not
    /// used there.
    projects_max_size: MaxSize,
    /// `None` means never collect.
    frequency: Option<Duration>,
}

impl Default for GcSettings {
    fn default() -> Self {
        GcSettings {
            max_unused: DEFAULT_MAX_UNUSED,
            max_size: MaxSize::Auto,
            shared_max_unused: DEFAULT_SHARED_MAX_UNUSED,
            shared_max_size: MaxSize::Bytes(DEFAULT_SHARED_MAX_SIZE),
            projects_max_size: MaxSize::Bytes(DEFAULT_PROJECTS_MAX_SIZE),
            frequency: Some(DEFAULT_FREQUENCY),
        }
    }
}

impl GcSettings {
    fn from_config(build_runner: &BuildRunner<'_, '_>) -> CargoResult<Option<GcSettings>> {
        let Some(cfg) = &build_runner.bcx.gctx.build_config()?.gc else {
            return Ok(Some(GcSettings::default()));
        };
        if cfg.enabled == Some(false) {
            return Ok(None);
        }
        let span = |key: &str, value: &str| {
            maybe_parse_time_span(value).ok_or_else(|| {
                anyhow::format_err!(
                    "config option `build.gc.{key}` expected a value of the form \
                     \"N seconds/minutes/days/weeks/months\", got: {value:?}"
                )
            })
        };
        let max_unused = match cfg.max_unused.as_deref() {
            None => DEFAULT_MAX_UNUSED,
            Some(s) => span("max-unused", s)?,
        };
        let max_size = match cfg.max_size.as_deref() {
            None | Some("auto") => MaxSize::Auto,
            Some("none") => MaxSize::None,
            Some(s) => MaxSize::Bytes(parse_human_size(s)?),
        };
        let shared_max_unused = match cfg.shared_max_unused.as_deref() {
            None => DEFAULT_SHARED_MAX_UNUSED,
            Some(s) => span("shared-max-unused", s)?,
        };
        let shared_max_size = match cfg.shared_max_size.as_deref() {
            None => MaxSize::Bytes(DEFAULT_SHARED_MAX_SIZE),
            Some("none") => MaxSize::None,
            Some(s) => MaxSize::Bytes(parse_human_size(s)?),
        };
        let projects_max_size = match cfg.projects_max_size.as_deref() {
            None => MaxSize::Bytes(DEFAULT_PROJECTS_MAX_SIZE),
            Some("none") => MaxSize::None,
            Some(s) => MaxSize::Bytes(parse_human_size(s)?),
        };
        let frequency = match cfg.frequency.as_deref() {
            None => Some(DEFAULT_FREQUENCY),
            Some("never") => None,
            Some("always") => Some(Duration::ZERO),
            Some(s) => Some(span("frequency", s)?),
        };
        Ok(Some(GcSettings {
            max_unused,
            max_size,
            shared_max_unused,
            shared_max_size,
            projects_max_size,
            frequency,
        }))
    }
}

/// Runs after a successful build. Never fails the build: problems are
/// reported as warnings.
pub fn run(build_runner: &BuildRunner<'_, '_>, build_start: SystemTime) {
    if let Err(e) = run_inner(build_runner, build_start) {
        let _ = build_runner
            .bcx
            .gctx
            .shell()
            .warn(format!("failed to clean the build directory: {e:#}"));
    }
}

fn run_inner(build_runner: &BuildRunner<'_, '_>, build_start: SystemTime) -> CargoResult<()> {
    build_runner.lock_manager.release_gc_locks();
    let gctx = build_runner.bcx.gctx;
    if features::is_fork_defaults_opt_out() {
        return Ok(());
    }
    let Some(settings) = GcSettings::from_config(build_runner)? else {
        return Ok(());
    };

    let now = FileTime::now();
    let files = build_runner.files();
    let mut live = HashSet::default();
    for unit in build_runner.bcx.unit_graph.keys() {
        let dir = files.build_unit_dir(unit);
        if live.insert(dir.clone()) && dir.is_dir() {
            touch(&dir.join(LAST_USE_FILE), now)?;
        }
    }

    let root = build_runner.bcx.ws.build_dir().into_path_unlocked();
    collect_superseded(build_runner, &live)?;
    record_variants(build_runner)?;
    let live_bytes = live
        .iter()
        .filter(|d| d.starts_with(&root))
        .map(|d| cargo_util::du(d, &[]).unwrap_or(0))
        .sum();
    let largest_build = record_build_size(&root, live_bytes, settings.max_unused)?;

    let Some(frequency) = settings.frequency else {
        return Ok(());
    };
    let ws = build_runner.bcx.ws;
    // (dir, max-unused, max-size, max-unused of a superseded variant)
    let mut roots = vec![(root.clone(), settings.max_unused, settings.max_size, None)];
    let shared = files
        .layouts()
        .any(|l| l.shared_build_dir().is_some())
        .then(|| ws.shared_deps_dir())
        .flatten();
    if let Some(shared) = &shared {
        roots.push((
            shared.clone(),
            settings.shared_max_unused,
            settings.shared_max_size,
            Some(settings.max_unused),
        ));
    }

    let mut removed = Removed::default();
    for (dir, max_unused, max_size, superseded_max_unused) in roots {
        let marker = dir.join(LAST_GC_FILE);
        if age(mtime(&marker)) < frequency {
            continue;
        }
        let skipped_before = removed.skipped_in_use;
        removed.skipped_in_use = false;
        let over_budget = collect(
            &dir,
            &live,
            largest_build,
            FileTime::from_system_time(build_start),
            &GcSettings {
                max_unused,
                max_size,
                ..settings
            },
            superseded_max_unused,
            &mut removed,
        )?;
        let root_skipped = removed.skipped_in_use;
        removed.skipped_in_use |= skipped_before;
        if dir == root {
            collect_variants(&root, settings.shared_max_unused)?;
            let target_dir = ws.target_dir().into_path_unlocked();
            let host_triple = build_runner.bcx.host_triple();
            let mut live_outputs = HashSet::default();
            for unit in build_runner.bcx.unit_graph.keys() {
                for output in build_runner.outputs(unit)?.iter() {
                    if let Some(ref dst) = output.hardlink
                        && output.path.exists()
                    {
                        live_outputs.insert(dst.clone());
                    }
                }
            }
            collect_orphan_outputs(
                &target_dir,
                &root,
                host_triple.as_str(),
                &live_outputs,
                settings.max_unused,
                &mut removed,
            )?;
            if !root.starts_with(&target_dir) {
                collect_foreign_outputs(&target_dir, FOREIGN_OUTPUTS_MAX_UNUSED, &mut removed)?;
            }
        }
        // When this root is still over budget because concurrent builds held
        // locks on candidate units, backdate `.cargo-gc-last` so GC retries
        // after `RETRY_DELAY` instead of sleeping the full cooldown or
        // rescanning on every immediate command.
        if over_budget && root_skipped {
            let backdate = frequency.saturating_sub(RETRY_DELAY).as_secs() as i64;
            let retry_stamp = FileTime::from_unix_time(now.unix_seconds() - backdate, 0);
            touch(&marker, retry_stamp)?;
        } else {
            touch(&marker, now)?;
        }
        if Some(&dir) == shared.as_ref()
            && let Some(targets) = dir.parent()
        {
            collect_idle_projects(
                targets,
                &[root.as_path(), dir.as_path()],
                &settings,
                &mut removed,
            )?;
        }
    }

    if removed.count > 0 || removed.projects > 0 {
        let plural = |n: usize| if n == 1 { "" } else { "s" };
        let mut what = Vec::new();
        if removed.count > 0 {
            what.push(format!(
                "{} stale build unit{}",
                removed.count,
                plural(removed.count)
            ));
        }
        if removed.projects > 0 {
            what.push(format!(
                "{} idle project{}",
                removed.projects,
                plural(removed.projects)
            ));
        }
        gctx.shell().status(
            "Cleaned",
            format!(
                "{}, {:.1} freed (build.gc)",
                what.join(" and "),
                HumanBytes(removed.bytes)
            ),
        )?;
    }
    Ok(())
}

/// Removes the records of unit variants (see `shared_units`), and the lock
/// files of claims on them, that no build has used for `max_unused`. Each is a
/// few hundred bytes, and losing a record while its units are in use rebuilds
/// them, so they are kept longer than units.
fn collect_variants(root: &Path, max_unused: Duration) -> CargoResult<()> {
    let Ok(entries) = fs::read_dir(root.join(VARIANTS_DIR)) else {
        return Ok(());
    };
    for entry in entries {
        let path = entry?.path();
        if age(mtime(&path)) > max_unused {
            // Another Cargo may have removed it.
            let _ = fs::remove_file(&path);
        }
    }
    Ok(())
}

/// Removes the units the units of path packages in this build replace.
///
/// Units of path packages are keyed by the content of their files (see
/// `shared_units`), and every unit that depends on one by its hash, so an
/// edit puts the edited crate and everything that depends on it in new
/// directories. Each unit records its slot (its `-C metadata` and flags, which
/// edits do not change) and the checkouts that used it, so this removes the other units
/// in the same slot that no other checkout has used. Those of other worktrees
/// stay until they move on themselves, or the periodic collection ages them
/// out.
fn collect_superseded(
    build_runner: &BuildRunner<'_, '_>,
    live: &HashSet<PathBuf>,
) -> CargoResult<()> {
    let ws = build_runner.bcx.ws;
    let Some(checkout) = ws.shared_build_dir_root().map(shared_units::checkout_key) else {
        return Ok(());
    };
    let files = build_runner.files();
    let mut removed = Removed::default();
    let mut untrimmed_shared_dep = HashMap::default();
    for unit in build_runner.bcx.unit_graph.keys() {
        if unit.is_std || !unit.pkg.package_id().source_id().is_path() {
            continue;
        }
        let dir = files.build_unit_dir(unit);
        if !dir.is_dir() {
            continue;
        }
        // `RUSTFLAGS` change `unit_id` but not `-C metadata`: keep a unit per
        // set of flags, as Cargo does for other packages. Also distinguish
        // `CARGO_HOME` spellings whenever any transitive `shared-deps`
        // dependency leaves `trim-paths` off (including per-package overrides
        // such as `[profile.dev.package."*"] trim-paths = "none"`), because
        // those dependencies split `unit_id` (via `dep_unit_id_hashes`) per
        // spelling and deleting the other spelling's unit would remove
        // artifacts a concurrent same-checkout `cargo test` still needs for
        // `rustdoc --test`.
        let shared_deps_spelling =
            depends_on_untrimmed_shared_dep(build_runner, unit, &mut untrimmed_shared_dep)
                .then(|| ws.shared_deps_dir());
        let slot = crate::util::to_hex(crate::util::hash_u64((
            files.metadata(unit).c_metadata().to_string(),
            &unit.rustflags,
            &unit.rustdocflags,
            build_runner.bcx.extra_args_for(unit),
            shared_deps_spelling,
        )));
        if fs::read_to_string(dir.join(SLOT_FILE)).ok().as_deref() != Some(&slot) {
            paths::write(dir.join(SLOT_FILE), &slot)?;
        }
        let users_file = dir.join(USERS_FILE);
        let users = fs::read_to_string(&users_file).unwrap_or_default();
        if !users.lines().any(|u| u == checkout) {
            paths::append(&users_file, format!("{checkout}\n").as_bytes())?;
        }
        let Some(pkg_dir) = dir.parent() else {
            continue;
        };
        for sibling in read_dirs(pkg_dir)? {
            if live.contains(&sibling)
                || fs::read_to_string(sibling.join(SLOT_FILE)).ok().as_deref() != Some(&slot)
            {
                continue;
            }
            let users = fs::read_to_string(sibling.join(USERS_FILE)).unwrap_or_default();
            if users.lines().all(|u| u == checkout) {
                remove(&sibling, Some(pkg_dir), &mut removed)?;
            }
        }
    }
    debug!(
        "build.gc removed {} superseded units, {} bytes",
        removed.count, removed.bytes
    );
    if removed.count > 0 {
        for layout in files.layouts() {
            let incremental = layout.build_dir().incremental();
            collect_out_links(incremental.parent().expect("a profile's directory"));
        }
    }
    Ok(())
}

/// Whether `unit` transitively depends on a `shared-deps` unit whose
/// `trim-paths` profile setting is `none` (so its `unit_id` depends on the
/// `CARGO_HOME` path spelling).
fn depends_on_untrimmed_shared_dep(
    build_runner: &BuildRunner<'_, '_>,
    unit: &crate::compiler::Unit,
    cache: &mut HashMap<crate::compiler::Unit, bool>,
) -> bool {
    if let Some(&cached) = cache.get(unit) {
        return cached;
    }
    let files = build_runner.files();
    let result = build_runner.unit_deps(unit).iter().any(|dep| {
        (files.is_shared_unit(&dep.unit) && dep.unit.profile.trim_paths.is_none())
            || depends_on_untrimmed_shared_dep(build_runner, &dep.unit, cache)
    });
    cache.insert(unit.clone(), result);
    result
}

/// Writes [`VARIANT_FILE`] in every unit of this build that is in the shared
/// build-dir. `-C metadata` cannot serve: it hashes the dependencies too.
fn record_variants(build_runner: &BuildRunner<'_, '_>) -> CargoResult<()> {
    let Some(shared) = build_runner.bcx.ws.shared_deps_dir() else {
        return Ok(());
    };
    let files = build_runner.files();
    for unit in build_runner.bcx.unit_graph.keys() {
        let dir = files.build_unit_dir(unit);
        if !dir.starts_with(&shared) || !dir.is_dir() {
            continue;
        }
        // The settings and watched variables that give the unit a directory
        // of its own (see `compute_metadata`): units that differ in them
        // serve different workspaces and do not replace each other.
        let settings =
            fingerprint::unit_settings_hash(build_runner, unit, &files.unit_build_root(unit))?;
        let env = if unit.mode.is_run_custom_build() {
            fingerprint::script_env_hash(&files.fingerprint_file_path(unit, ""))
        } else {
            0
        };
        let variant = crate::util::to_hex(crate::util::hash_u64((
            unit.pkg.name().as_str(),
            unit.pkg.package_id().source_id().is_git(),
            &unit.target,
            &unit.mode,
            &unit.kind,
            &unit.features,
            &unit.profile,
            &unit.rustflags,
            build_runner.bcx.extra_args_for(unit),
            &build_runner.bcx.rustc().verbose_version,
            settings,
            env,
        )));
        let file = dir.join(VARIANT_FILE);
        if fs::read_to_string(&file).ok().as_deref() != Some(&variant) {
            paths::write(&file, &variant)?;
        }
    }
    Ok(())
}

#[derive(Default)]
struct Removed {
    count: usize,
    /// Whole project build-dirs, see [`collect_idle_projects`].
    projects: usize,
    bytes: u64,
    /// Set when at least one candidate could not be removed because another
    /// Cargo held its lock.
    skipped_in_use: bool,
}

/// Something the collector may remove.
struct Candidate {
    path: PathBuf,
    last_use: FileTime,
    package: Option<PathBuf>,
}

impl Candidate {
    fn new(path: PathBuf, last_use: FileTime) -> Candidate {
        Candidate {
            path,
            last_use,
            package: None,
        }
    }
}

/// Collects one workspace's build-dir, all its targets and profiles together.
/// Returns `true` if the build-dir is still larger than `max_size` after
/// eviction.
fn collect(
    root: &Path,
    live: &HashSet<PathBuf>,
    largest_build: u64,
    build_start: FileTime,
    settings: &GcSettings,
    superseded_max_unused: Option<Duration>,
    removed: &mut Removed,
) -> CargoResult<bool> {
    let profiles = profile_dirs(root)?;
    let mut candidates = Vec::new();
    for profile in &profiles {
        for pkg in read_dirs(&profile.join("build"))? {
            if is_legacy_unit_dir(&pkg) {
                candidates.push(Candidate {
                    path: pkg.clone(),
                    last_use: mtime(&pkg),
                    package: Some(pkg.clone()),
                });
                continue;
            }
            let mut units = Vec::new();
            for unit in read_dirs(&pkg)? {
                let last_use =
                    mtime(&unit.join(LAST_USE_FILE)).max(mtime(&unit.join("fingerprint")));
                units.push((unit, last_use));
            }
            if let Some(max_unused) = superseded_max_unused {
                remove_superseded_variants(&mut units, Some(&pkg), live, max_unused, removed)?;
            }
            candidates.extend(
                units
                    .into_iter()
                    .filter(|(unit, _)| !live.contains(unit))
                    .map(|(unit, last_use)| Candidate {
                        path: unit,
                        last_use,
                        package: Some(pkg.clone()),
                    }),
            );
        }
        // rustc names these after the crate's `StableCrateId`, which Cargo does
        // not know, so they are aged by when rustc last wrote a session into
        // them. Anything written during this build belongs to it.
        let mut incremental = read_dirs(&profile.join("incremental"))?
            .into_iter()
            .map(|dir| {
                let last_use = newest_child_mtime(&dir);
                (dir, last_use)
            })
            .collect::<Vec<_>>();
        incremental.sort_by(|(a, a_use), (b, b_use)| {
            crate_name(a).cmp(crate_name(b)).then(b_use.cmp(a_use))
        });
        for (i, (dir, last_use)) in incremental.iter().enumerate() {
            let rank = incremental[..i]
                .iter()
                .filter(|(d, _)| crate_name(d) == crate_name(dir))
                .count();
            if rank >= KEEP_INCREMENTAL {
                remove(dir, None, removed)?;
            } else if *last_use < build_start {
                candidates.push(Candidate::new(dir.clone(), *last_use));
            }
        }
        for name in ["deps", ".fingerprint"] {
            let dir = profile.join(name);
            if dir.is_dir() {
                candidates.push(Candidate::new(dir.clone(), mtime(&dir)));
            }
        }
    }

    // `CARGO_TARGET_TMPDIR`: tests write there and nothing else cleans it.
    let tmp = root.join("tmp");
    tmp_candidates(&tmp, TMP_DEPTH, settings.max_unused, &mut candidates)?;

    candidates.sort_by_key(|c| c.last_use);
    let mut kept = Vec::with_capacity(candidates.len());
    for c in candidates {
        if age(c.last_use) > settings.max_unused {
            remove(&c.path, c.package.as_deref(), removed)?;
        } else {
            kept.push(c);
        }
    }

    let max_size = match settings.max_size {
        MaxSize::None => None,
        MaxSize::Bytes(n) => Some(n),
        MaxSize::Auto => Some(largest_build * 2),
    };
    let mut over_budget = false;
    if let Some(max_size) = max_size {
        let mut total = 0;
        for profile in &profiles {
            for name in ["build", "incremental", "deps", ".fingerprint"] {
                let dir = profile.join(name);
                if dir.is_dir() {
                    total += cargo_util::du(&dir, &[])?;
                }
            }
        }
        if tmp.is_dir() {
            total += cargo_util::du(&tmp, &[])?;
        }
        debug!(
            "build-dir {} is {total} bytes (limit {max_size})",
            root.display()
        );
        for c in kept {
            if total <= max_size {
                break;
            }
            total = total.saturating_sub(remove(&c.path, c.package.as_deref(), removed)?);
        }
        over_budget = total > max_size;
    }

    // Clean up orphaned per-unit GC lock files and drop empty package dirs.
    for profile in &profiles {
        collect_out_links(profile);
        for pkg in read_dirs(&profile.join("build"))? {
            cleanup_orphan_gc_locks(&pkg);
            drop_empty_package(&pkg)?;
        }
    }
    Ok(over_budget)
}

/// Removes orphaned per-unit `.<hash>.gc-lock` files (whose unit directory is
/// already gone) and stale package-level `.cargo-gc-lock` files when unlocked.
fn cleanup_orphan_gc_locks(pkg: &Path) {
    let Ok(entries) = fs::read_dir(pkg) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !is_gc_lock_file(&name) || name == GC_LOCK_FILE {
            continue;
        }
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let unit_name = name_str
            .strip_prefix('.')
            .and_then(|s| s.strip_suffix(".gc-lock"));
        if unit_name.is_some_and(|u| pkg.join(u).exists()) {
            continue;
        }
        let lock_path = entry.path();
        if let Ok(file) = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
        {
            if flock::try_lock_exclusive(&file).is_ok()
                && super::locking::is_current_lock(&file, &lock_path)
                && unit_name.is_none_or(|u| !pkg.join(u).exists())
            {
                let _ = fs::remove_file(&lock_path);
            }
        }
    }
}

/// Removes `build/<pkg>/` and its lock when no unit is left in it and no
/// builder holds the lock. Another Cargo may remove or refill the package at
/// any moment: that is a reason to skip it, never to fail the run. A builder
/// waiting on the removed lock file locks the new one (see
/// `locking::open_current_lock`).
fn drop_empty_package(pkg: &Path) -> CargoResult<()> {
    let file = match fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(pkg.join(GC_LOCK_FILE))
    {
        Ok(file) => file,
        Err(e) => {
            debug!("build.gc skipping {}: {e}", pkg.display());
            return Ok(());
        }
    };
    drop_empty_package_with_file(pkg, file)
}

fn drop_empty_package_with_file(pkg: &Path, file: fs::File) -> CargoResult<()> {
    match flock::try_lock_exclusive(&file) {
        Ok(()) => {
            if !super::locking::is_current_lock(&file, &pkg.join(GC_LOCK_FILE)) {
                return Ok(());
            }
            if has_package_content(pkg).is_ok_and(|content| !content) {
                for result in [fs::remove_file(pkg.join(GC_LOCK_FILE)), fs::remove_dir(pkg)] {
                    if let Err(e) = result {
                        use std::io::ErrorKind::{DirectoryNotEmpty, NotFound};
                        if !matches!(e.kind(), NotFound | DirectoryNotEmpty) {
                            return Err(e.into());
                        }
                        debug!("build.gc skipping {}: {e}", pkg.display());
                        break;
                    }
                }
            }
            Ok(())
        }
        Err(fs::TryLockError::WouldBlock) => Ok(()),
        Err(fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

/// How deep [`tmp_candidates`] looks into `tmp/`. A test suite usually keeps
/// one directory per test a few levels down (Cargo's own:
/// `tmp/cit/testsuite/<module>/<test>`), and only some of them run again.
const TMP_DEPTH: usize = 4;

/// Adds the directories in `dir` that nothing was written to for
/// `max_unused`; looks into the others, `depth` levels at most. Files are
/// left alone: a directory holding only stale files goes as a whole.
fn tmp_candidates(
    dir: &Path,
    depth: usize,
    max_unused: Duration,
    candidates: &mut Vec<Candidate>,
) -> CargoResult<()> {
    for entry in read_dirs(dir)? {
        let last_use = newest_mtime_within(&entry, max_unused);
        if age(last_use) > max_unused {
            candidates.push(Candidate::new(entry, last_use));
        } else if depth > 1 {
            tmp_candidates(&entry, depth - 1, max_unused, candidates)?;
        }
    }
    Ok(())
}

/// Removes the units of one package (`build/<pkg>/`) that a newer unit of the
/// same variant ([`VARIANT_FILE`]) has replaced and that no build has used for
/// `max_unused`, and drops them from `units`.
fn remove_superseded_variants(
    units: &mut Vec<(PathBuf, FileTime)>,
    package: Option<&Path>,
    live: &HashSet<PathBuf>,
    max_unused: Duration,
    removed: &mut Removed,
) -> CargoResult<()> {
    if units.len() < 2 {
        return Ok(());
    }
    let mut newest: cargo_util::collections::HashMap<String, FileTime> = Default::default();
    let variants: Vec<Option<String>> = units
        .iter()
        .map(|(unit, last_use)| {
            let variant = fs::read_to_string(unit.join(VARIANT_FILE)).ok()?;
            let use_ = if live.contains(unit) {
                FileTime::now()
            } else {
                *last_use
            };
            let entry = newest.entry(variant.clone()).or_insert(use_);
            *entry = (*entry).max(use_);
            Some(variant)
        })
        .collect();
    let mut kept = Vec::with_capacity(units.len());
    for ((unit, last_use), variant) in units.drain(..).zip(variants) {
        let superseded = variant.is_some_and(|v| newest[&v] > last_use)
            && !live.contains(&unit)
            && age(last_use) > max_unused;
        if superseded && remove(&unit, package, removed)? > 0 {
            continue;
        }
        if unit.exists() {
            kept.push((unit, last_use));
        }
    }
    *units = kept;
    Ok(())
}

#[cfg_attr(not(any(unix, windows)), allow(dead_code))]
fn file_link_count(path: &Path, meta: &fs::Metadata) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = path;
        Some(meta.nlink())
    }
    #[cfg(windows)]
    {
        use std::fs::OpenOptions;
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;

        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
            GetFileInformationByHandle,
        };

        let _ = meta;
        let file = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .ok()?;
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return None;
        }
        Some(info.nNumberOfLinks as u64)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, meta);
        None
    }
}

#[cfg(any(unix, windows))]
fn same_volume(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let (Ok(meta_a), Ok(meta_b)) = (fs::metadata(a), fs::metadata(b)) else {
            return false;
        };
        meta_a.dev() == meta_b.dev()
    }
    #[cfg(windows)]
    {
        use std::fs::OpenOptions;
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;

        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, GetFileInformationByHandle,
        };

        fn volume_serial_number(path: &Path) -> Option<u32> {
            let file = OpenOptions::new()
                .access_mode(0)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(path)
                .ok()?;
            let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
            if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
                return None;
            }
            (info.dwVolumeSerialNumber != 0).then_some(info.dwVolumeSerialNumber)
        }

        matches!(
            (volume_serial_number(a), volume_serial_number(b)),
            (Some(vol_a), Some(vol_b)) if vol_a == vol_b
        )
    }
}

#[cfg(any(unix, windows))]
fn is_real_dir(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        meta.is_dir()
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;

        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

        meta.is_dir() && (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) == 0
    }
}

#[cfg(any(unix, windows))]
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum DepInfoKey {
    #[cfg(windows)]
    CaseInsensitive(String),
    Exact(std::ffi::OsString),
}

#[cfg(any(unix, windows))]
fn live_output_key(path: &Path) -> DepInfoKey {
    let normalized: PathBuf = path.components().collect();
    #[cfg(windows)]
    if let Some(s) = normalized.to_str() {
        return DepInfoKey::CaseInsensitive(s.to_ascii_lowercase());
    }
    DepInfoKey::Exact(normalized.into_os_string())
}

#[cfg(any(unix, windows))]
fn exact_dep_info_key(stem: &std::ffi::OsStr) -> DepInfoKey {
    #[cfg(windows)]
    if let Some(s) = stem.to_str() {
        return DepInfoKey::CaseInsensitive(s.to_ascii_lowercase());
    }
    DepInfoKey::Exact(stem.to_os_string())
}

#[cfg(any(unix, windows))]
fn has_extension(path: &Path, ext: &str) -> bool {
    let Some(actual) = path.extension() else {
        return false;
    };
    #[cfg(windows)]
    {
        actual.to_str().is_some_and(|s| s.eq_ignore_ascii_case(ext))
    }
    #[cfg(not(windows))]
    {
        actual == std::ffi::OsStr::new(ext)
    }
}

#[cfg(any(unix, windows))]
fn parse_dep_info_target_name(dep_info_path: &Path) -> Option<String> {
    use std::io::{BufRead, BufReader};

    let file = fs::File::open(dep_info_path).ok()?;
    let mut line = String::new();
    let read = BufReader::new(file).read_line(&mut line).ok()?;
    if read == 0 {
        return None;
    }
    let line = line.trim_end_matches(['\r', '\n']);
    let lhs = line
        .split_once(": ")
        .map(|(lhs, _)| lhs)
        .or_else(|| line.strip_suffix(':'))?;
    let unescaped = lhs.replace("\\ ", " ");
    let target_name = unescaped
        .rsplit(['/', '\\'])
        .next()
        .filter(|name| !name.is_empty() && *name != "." && *name != "..")?;
    let expected_dep = Path::new(target_name).with_extension("d");
    let expected_name = expected_dep.file_name()?;
    let actual_name = dep_info_path.file_name()?;
    if exact_dep_info_key(expected_name) != exact_dep_info_key(actual_name) {
        return None;
    }
    Some(target_name.to_string())
}

#[cfg(any(unix, windows))]
fn target_uses_pdb(triple: &str) -> bool {
    triple.ends_with("-msvc") || triple.ends_with("-uefi")
}

#[cfg(any(unix, windows))]
fn expected_output_names_for_dep_info(target_name: &str, allow_pdb: bool) -> Vec<String> {
    let mut names = vec![target_name.to_string(), format!("{target_name}.dwp")];
    let target_path = Path::new(target_name);
    let target_stem = target_path.file_stem().and_then(|s| s.to_str());
    if let Some(ext) = target_path.extension().and_then(|s| s.to_str()) {
        if allow_pdb
            && (ext.eq_ignore_ascii_case("exe")
                || ext.eq_ignore_ascii_case("dll")
                || ext.eq_ignore_ascii_case("efi"))
            && let Some(stem) = target_stem
        {
            names.push(format!("{}.pdb", stem.replace('-', "_")));
        }
        if ext.eq_ignore_ascii_case("dll") {
            names.push(format!("{target_name}.lib"));
            names.push(format!("{target_name}.exp"));
            names.push(format!("{target_name}.a"));
            let has_lib_prefix = target_name
                .get(..3)
                .is_some_and(|p| p.eq_ignore_ascii_case("lib"));
            if !has_lib_prefix {
                names.push(format!("lib{target_name}.a"));
            }
        } else if ext.eq_ignore_ascii_case("js")
            && let Some(stem) = target_stem
        {
            let normalized = stem.replace('-', "_");
            names.push(format!("{normalized}.wasm"));
            names.push(format!("{normalized}.wasm.map"));
        }
    }
    names
}

/// Removes the outputs Cargo linked into the target-dir
/// (`[<target>/]<profile>/[examples/]`) that no build unit holds any more and
/// that have not changed for `max_unused`, with their dep-info files.
///
/// Outputs are hard links to a unit's files, so one with a single link is all
/// that is left of a unit the collector removed. When the target-dir and
/// build-dir are on different volumes Cargo must copy instead of hard-linking,
/// so every output has a single link and this pass is skipped. Outputs of the
/// build that just ran (`live_outputs`) are never removed even if they are
/// single-link copies with an old mtime.
fn collect_orphan_outputs(
    target_dir: &Path,
    build_dir: &Path,
    host_triple: &str,
    live_outputs: &HashSet<PathBuf>,
    max_unused: Duration,
    removed: &mut Removed,
) -> CargoResult<()> {
    #[cfg(any(unix, windows))]
    {
        collect_orphan_outputs_with(
            target_dir,
            build_dir,
            host_triple,
            live_outputs,
            max_unused,
            removed,
            same_volume,
        )
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (
            target_dir,
            build_dir,
            host_triple,
            live_outputs,
            max_unused,
            removed,
        );
        Ok(())
    }
}

#[cfg(any(unix, windows))]
fn collect_orphan_outputs_with(
    target_dir: &Path,
    build_dir: &Path,
    host_triple: &str,
    live_outputs: &HashSet<PathBuf>,
    max_unused: Duration,
    removed: &mut Removed,
    is_same_volume: impl Fn(&Path, &Path) -> bool,
) -> CargoResult<()> {
    use std::ffi::OsStr;

    use cargo_util::collections::HashMap;

    if !is_real_dir(target_dir) || !is_same_volume(target_dir, build_dir) {
        return Ok(());
    }

    let live_output_keys: HashSet<DepInfoKey> =
        live_outputs.iter().map(|p| live_output_key(p)).collect();

    // A profile dir is where Cargo keeps its `.cargo-lock`.
    let mut profiles = Vec::new();
    for dir in read_dirs(target_dir)? {
        if !is_real_dir(&dir) {
            continue;
        }
        if dir.join(".cargo-lock").is_file() {
            profiles.push((dir, target_uses_pdb(host_triple)));
        } else {
            let allow_pdb = dir
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(target_uses_pdb);
            profiles.extend(
                read_dirs(&dir)?
                    .into_iter()
                    .filter(|d| is_real_dir(d) && d.join(".cargo-lock").is_file())
                    .map(|d| (d, allow_pdb)),
            );
        }
    }
    for (profile, allow_pdb) in profiles {
        let profile_build_dir = profile
            .strip_prefix(target_dir)
            .ok()
            .and_then(|rel_profile| {
                let nested_build = build_dir.join(rel_profile).join("build");
                if nested_build.exists() {
                    Some(nested_build)
                } else {
                    let nested_profile = build_dir.join(rel_profile);
                    nested_profile.exists().then_some(nested_profile)
                }
            })
            .unwrap_or_else(|| build_dir.to_path_buf());
        for dir in [profile.clone(), profile.join("examples")] {
            if !is_real_dir(&dir) {
                continue;
            }
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            if !is_same_volume(&dir, &profile_build_dir) {
                continue;
            }
            let entries: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();

            let mut expected_outputs: HashMap<DepInfoKey, Vec<PathBuf>> = HashMap::default();
            for path in &entries {
                if !has_extension(path, "d") {
                    continue;
                }
                let Ok(meta) = fs::symlink_metadata(path) else {
                    continue;
                };
                if !meta.is_file() {
                    continue;
                }
                let Some(target_name) = parse_dep_info_target_name(path) else {
                    continue;
                };
                for output_name in expected_output_names_for_dep_info(&target_name, allow_pdb) {
                    let key = exact_dep_info_key(OsStr::new(&output_name));
                    let owners = expected_outputs.entry(key).or_default();
                    if !owners.contains(path) {
                        owners.push(path.clone());
                    }
                }
            }
            if expected_outputs.is_empty() {
                continue;
            }

            let mut touched_dep_infos: HashSet<PathBuf> = HashSet::default();
            let mut kept_dep_infos: HashSet<PathBuf> = HashSet::default();
            for path in &entries {
                if has_extension(path, "d") {
                    continue;
                }
                let Some(file_name) = path.file_name() else {
                    continue;
                };
                if file_name == OsStr::new(".cargo-lock")
                    || file_name == OsStr::new(".cargo-artifact-lock")
                {
                    continue;
                }
                // Only what Cargo put there: an output declared by a unique dep-info.
                let Some(owners) = expected_outputs.get(&exact_dep_info_key(file_name)) else {
                    continue;
                };
                if owners.len() != 1 {
                    debug!(
                        "build.gc skipping orphan output {}: ambiguous dep-info match",
                        path.display()
                    );
                    kept_dep_infos.extend(owners.iter().cloned());
                    continue;
                }
                let dep_info = owners[0].clone();
                if live_output_keys.contains(&live_output_key(path)) {
                    kept_dep_infos.insert(dep_info);
                    continue;
                }
                let Ok(meta) = fs::symlink_metadata(path) else {
                    kept_dep_infos.insert(dep_info);
                    continue;
                };
                if !meta.is_file()
                    || file_link_count(path, &meta) != Some(1)
                    || age(FileTime::from_last_modification_time(&meta)) <= max_unused
                {
                    kept_dep_infos.insert(dep_info);
                    continue;
                }
                debug!("build.gc removing orphan output {}", path.display());
                match paths::remove_file(path) {
                    Ok(()) => {
                        removed.count += 1;
                        removed.bytes += meta.len();
                        touched_dep_infos.insert(dep_info);
                    }
                    Err(err) => {
                        debug!("build.gc skipping orphan output {}: {err}", path.display());
                        kept_dep_infos.insert(dep_info);
                    }
                }
            }

            for dep_info in touched_dep_infos {
                if !kept_dep_infos.contains(&dep_info)
                    && let Err(err) = fs::remove_file(&dep_info)
                {
                    debug!(
                        "build.gc failed to remove orphan dep-info {}: {err}",
                        dep_info.display()
                    );
                }
            }
        }
    }
    Ok(())
}

/// Removes what a Cargo that builds in the target-dir itself (the rustup
/// proxy's, or this one with its defaults turned off) left in
/// `[<target>/]<profile>/`: `deps/`, `incremental/`, `build/` and
/// `.fingerprint/`. This Cargo keeps its build units in the build-dir and
/// only links outputs into the target-dir, so it never uses them. Only
/// directories nothing has written to for `max_unused` go.
fn collect_foreign_outputs(
    target_dir: &Path,
    max_unused: Duration,
    removed: &mut Removed,
) -> CargoResult<()> {
    let mut profiles = Vec::new();
    for dir in read_dirs(target_dir)? {
        if dir.join(".cargo-lock").is_file() {
            profiles.push(dir);
        } else {
            profiles.extend(
                read_dirs(&dir)?
                    .into_iter()
                    .filter(|d| d.join(".cargo-lock").is_file()),
            );
        }
    }
    for profile in profiles {
        for name in ["deps", "incremental", "build", ".fingerprint"] {
            let dir = profile.join(name);
            if !dir.is_dir() || age(newest_mtime_within(&dir, max_unused)) <= max_unused {
                continue;
            }
            let size = cargo_util::du(&dir, &[]).unwrap_or(0);
            debug!("build.gc removing foreign outputs {}", dir.display());
            paths::remove_dir_all(&dir)?;
            removed.count += 1;
            removed.bytes += size;
        }
    }
    Ok(())
}

/// Collects the build-dirs in `targets` (`{cargo-cache-home}/targets/`)
/// other than `keep`, see the module docs. Only directories Cargo created
/// (with a `CACHEDIR.TAG`) are considered, and a project a running build has
/// locked is never removed whole.
fn collect_idle_projects(
    targets: &Path,
    keep: &[&Path],
    settings: &GcSettings,
    removed: &mut Removed,
) -> CargoResult<()> {
    let mut projects = Vec::new();
    for dir in read_dirs(targets)? {
        let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
        // Left over from a removal that was interrupted.
        if name.starts_with('.') && name.contains(REMOVING_SUFFIX) {
            let _ = paths::remove_dir_all(&dir);
            continue;
        }
        if name.starts_with('.')
            || keep.iter().any(|k| *k == dir)
            || !dir.join("CACHEDIR.TAG").is_file()
        {
            continue;
        }
        let idle = age(last_project_use(&dir)?);
        if idle > settings.shared_max_unused {
            remove_project(targets, &dir, removed)?;
            continue;
        }
        if idle > settings.max_unused {
            strip_idle_project(&dir, settings.max_unused, removed)?;
        }
        projects.push((dir, idle));
    }

    let MaxSize::Bytes(max_size) = settings.projects_max_size else {
        return Ok(());
    };
    let mut sized = projects
        .into_iter()
        .map(|(dir, idle)| {
            let size = project_size(&dir);
            (dir, idle, size)
        })
        .collect::<Vec<_>>();
    // Least recently built first.
    sized.sort_by(|a, b| b.1.cmp(&a.1));
    let total: u64 = sized.iter().map(|(_, _, size)| size).sum();
    let short_of_free = disk_space(targets)
        .map(|(free, size)| min_free_space(size).saturating_sub(free))
        .unwrap_or(0);
    debug!(
        "project build-dirs are {total} bytes (limit {max_size}), \
         disk short of {short_of_free} free bytes"
    );
    evict_projects(targets, sized, total, max_size, short_of_free, removed)
}

/// Removes whole projects, `sized` least recently built first, see
/// [`collect_idle_projects`].
fn evict_projects(
    targets: &Path,
    sized: Vec<(PathBuf, Duration, u64)>,
    mut total: u64,
    max_size: u64,
    short_of_free: u64,
    removed: &mut Removed,
) -> CargoResult<()> {
    // Over the limit: projects built recently stay, so that switching between
    // more projects than fit does not rebuild them over and over.
    let mut freed = 0;
    let mut left = Vec::with_capacity(sized.len());
    for (dir, idle, size) in sized {
        if total > max_size && idle > RECENT_PROJECT && remove_project(targets, &dir, removed)? {
            total = total.saturating_sub(size);
            freed += size;
        } else {
            left.push((dir, size));
        }
    }
    // A nearly full disk fails every build: then any project not being built
    // goes, least recently built first.
    for (dir, size) in left {
        if freed >= short_of_free {
            break;
        }
        if remove_project(targets, &dir, removed)? {
            freed += size;
        }
    }
    Ok(())
}

/// The size of a project's build-dir, cached in [`SIZE_CACHE_FILE`]: a
/// project no build has used since it was measured has not grown, so the
/// projects of a machine with many of them are not walked every time.
fn project_size(dir: &Path) -> u64 {
    let cache = dir.join(SIZE_CACHE_FILE);
    // Without `.cargo-gc-sizes` the last use comes from the directories, which
    // writing the cache would change.
    let cacheable = dir.join(BUILD_SIZES_FILE).is_file();
    if cacheable
        && let Ok(last_use) = last_project_use(dir)
        && mtime(&cache) > last_use
        && let Some(size) = fs::read_to_string(&cache)
            .ok()
            .and_then(|s| s.trim().parse().ok())
    {
        return size;
    }
    let size = build_dir_size(dir);
    if cacheable {
        let _ = fs::write(&cache, size.to_string());
    }
    size
}

/// The free space a collection keeps on the disk of the build-dirs: 5% of
/// it, at most [`MAX_MIN_FREE_SPACE`].
fn min_free_space(disk_size: u64) -> u64 {
    (disk_size / 20).min(MAX_MIN_FREE_SPACE)
}

/// `(available, total)` bytes of the file system holding `path`.
#[cfg(unix)]
fn disk_space(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `path` is NUL-terminated and `stat` is written on success.
    if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: `statvfs` succeeded.
    let stat = unsafe { stat.assume_init() };
    let block = stat.f_frsize as u64;
    Some((stat.f_bavail as u64 * block, stat.f_blocks as u64 * block))
}

#[cfg(windows)]
fn disk_space(path: &Path) -> Option<(u64, u64)> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let (mut available, mut total) = (0u64, 0u64);
    // SAFETY: `wide` is NUL-terminated; the out pointers are valid or null.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut available,
            &mut total,
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some((available, total))
}

#[cfg(not(any(unix, windows)))]
fn disk_space(_path: &Path) -> Option<(u64, u64)> {
    None
}

/// Removes what only the next edit of an idle project would use: its
/// incremental dirs, and `tmp/` entries unused for `max_unused`. Its build
/// units stay, so building it again as it was rebuilds nothing.
fn strip_idle_project(dir: &Path, max_unused: Duration, removed: &mut Removed) -> CargoResult<()> {
    let before = removed.bytes;
    for profile in profile_dirs(dir)? {
        for incremental in read_dirs(&profile.join("incremental"))? {
            remove(&incremental, None, removed)?;
        }
    }
    let mut stale = Vec::new();
    tmp_candidates(&dir.join("tmp"), TMP_DEPTH, max_unused, &mut stale)?;
    for c in stale {
        remove(&c.path, c.package.as_deref(), removed)?;
    }
    if removed.bytes != before {
        let _ = fs::remove_file(dir.join(SIZE_CACHE_FILE));
    }
    Ok(())
}

const REMOVING_SUFFIX: &str = ".removing-";

/// When a build last used a project's build-dir. Every successful build
/// rewrites `.cargo-gc-sizes`, and only a build does: collecting the project
/// from another one changes the directories, not this file. Older build-dirs
/// only have `.cargo-gc-last` and the directories a build creates entries in.
fn last_project_use(dir: &Path) -> CargoResult<FileTime> {
    let sizes = dir.join(BUILD_SIZES_FILE);
    if sizes.is_file() {
        return Ok(mtime(&sizes).max(mtime(&dir.join(LAST_GC_FILE))));
    }
    let mut last = newest_child_mtime(dir);
    for profile in profile_dirs(dir)? {
        last = last.max(newest_child_mtime(&profile));
    }
    Ok(last)
}

/// Removes a whole project build-dir unless a build holds one of its
/// `<profile>/.cargo-build-lock` or its `.cargo-checkout-lock-*`, which a
/// build takes before any profile lock. It is first renamed away so that a
/// build starting meanwhile gets a fresh, empty directory.
fn remove_project(targets: &Path, dir: &Path, removed: &mut Removed) -> CargoResult<bool> {
    let mut _locks = Vec::new();
    let mut lock_files = Vec::new();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        // An earlier pass, or another Cargo, already removed it.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(anyhow::Error::from(e).context(format!("reading {}", dir.display()))),
    };
    for entry in entries {
        let path = entry?.path();
        let is_checkout_lock = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(".cargo-checkout-lock-"));
        if is_checkout_lock {
            lock_files.push(path);
        }
    }
    for profile in profile_dirs(dir)? {
        lock_files.push(profile.join(".cargo-build-lock"));
    }
    for path in lock_files {
        let Ok(file) = fs::File::open(path) else {
            continue;
        };
        match flock::try_lock_exclusive(&file) {
            Ok(()) => _locks.push(file),
            Err(fs::TryLockError::WouldBlock) => {
                debug!("build.gc skipping {}: in use", dir.display());
                return Ok(false);
            }
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    }
    let size = build_dir_size(dir);
    let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let trash = targets.join(format!(".{name}{REMOVING_SUFFIX}{}", std::process::id()));
    debug!("build.gc removing idle project {}", dir.display());
    // Windows cannot rename a directory with open files, the lock files here.
    let renamed = fs::rename(dir, &trash).or_else(|_| {
        _locks.clear();
        fs::rename(dir, &trash)
    });
    if let Err(e) = renamed {
        debug!("build.gc skipping {}: {e}", dir.display());
        return Ok(false);
    }
    drop(_locks);
    paths::remove_dir_all(&trash)?;
    removed.projects += 1;
    removed.bytes += size;
    Ok(true)
}

/// Records what this build used and returns the largest build recorded
/// within `window`, this one included.
fn record_build_size(root: &Path, bytes: u64, window: Duration) -> CargoResult<u64> {
    let path = root.join(BUILD_SIZES_FILE);
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs();
    let mut sizes = fs::read_to_string(&path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let (time, bytes) = line.split_once(' ')?;
            Some((time.parse::<u64>().ok()?, bytes.parse::<u64>().ok()?))
        })
        .filter(|(time, _)| now.saturating_sub(*time) <= window.as_secs())
        .collect::<Vec<_>>();
    sizes.push((now, bytes));
    let contents = sizes
        .iter()
        .map(|(time, bytes)| format!("{time} {bytes}\n"))
        .collect::<String>();
    paths::write(&path, contents)?;
    Ok(sizes.iter().map(|(_, bytes)| *bytes).max().unwrap_or(0))
}

/// The `[<target>]/<profile>/` directories of a build-dir.
fn profile_dirs(root: &Path) -> CargoResult<Vec<PathBuf>> {
    let is_profile = |dir: &Path| {
        ["build", "incremental", "deps", ".fingerprint"]
            .iter()
            .any(|name| dir.join(name).is_dir())
    };
    let mut profiles = Vec::new();
    for dir in read_dirs(root)? {
        if dir == root.join("tmp") {
            continue;
        }
        if is_profile(&dir) {
            profiles.push(dir);
        } else {
            profiles.extend(read_dirs(&dir)?.into_iter().filter(|d| is_profile(d)));
        }
    }
    Ok(profiles)
}

/// Removes a directory, returning the bytes freed. Skips build units another
/// Cargo holds the lock of, and incremental dirs whose session a running
/// rustc has locked (`s-*.lock`).
fn remove(path: &Path, package: Option<&Path>, removed: &mut Removed) -> CargoResult<u64> {
    let lock_info = if let Some(pkg) = package {
        let lock_path = if pkg == path {
            pkg.join(GC_LOCK_FILE)
        } else {
            let Some(p) = unit_gc_lock_path(pkg, path) else {
                return Ok(0);
            };
            p
        };
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path);
        let file = match file {
            Ok(file) => file,
            // Another Cargo removed the empty package.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e.into()),
        };
        Some((lock_path, file))
    } else {
        None
    };
    remove_with_file(path, package, removed, lock_info)
}

fn remove_with_file(
    path: &Path,
    package: Option<&Path>,
    removed: &mut Removed,
    lock_info: Option<(PathBuf, fs::File)>,
) -> CargoResult<u64> {
    let is_package = package == Some(path);
    let _gc_lock = if let Some((lock_path, file)) = lock_info {
        match flock::try_lock_exclusive(&file) {
            Ok(()) => {
                if !super::locking::is_current_lock(&file, &lock_path) {
                    removed.skipped_in_use = true;
                    return Ok(0);
                }
                Some((lock_path, file))
            }
            Err(fs::TryLockError::WouldBlock) => {
                removed.skipped_in_use = true;
                return Ok(0);
            }
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    } else {
        None
    };
    // A builder may have added new-layout units since collection began.
    if is_package && !is_legacy_unit_dir(path) {
        return Ok(0);
    }
    let mut lock_files = vec![path.join(".lock")];
    if let Ok(entries) = fs::read_dir(path) {
        lock_files.extend(
            entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|e| e == "lock")),
        );
    }
    // Held until the directory is gone.
    let mut _locks = Vec::new();
    for lock_file in lock_files {
        let Ok(file) = fs::File::open(&lock_file) else {
            continue;
        };
        match flock::try_lock_exclusive(&file) {
            Ok(()) => _locks.push(file),
            Err(fs::TryLockError::WouldBlock) => {
                debug!("build.gc skipping {}: in use", path.display());
                removed.skipped_in_use = true;
                return Ok(0);
            }
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    }
    let size = cargo_util::du(path, &[]).unwrap_or(0);
    debug!("build.gc removing {}", path.display());
    if is_package {
        // Keep GC lock files' inodes stable for builders waiting on them.
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            if !is_gc_lock_file(&entry.file_name()) {
                if entry.file_type()?.is_dir() {
                    paths::remove_dir_all(&entry.path())?;
                } else {
                    paths::remove_file(&entry.path())?;
                }
            }
        }
    } else {
        paths::remove_dir_all(path)?;
        if let Some((ref lock_path, _)) = _gc_lock {
            let _ = fs::remove_file(lock_path);
        }
    }
    if size > 0 {
        removed.count += 1;
        removed.bytes += size;
    }
    Ok(size)
}

/// Removes `--out-dir` links whose unit directory is gone, with their lock
/// files, and hard links to libraries of units that are gone. Runs after the
/// units were removed, as these links would keep their space in use.
fn collect_out_links(profile: &Path) {
    let Ok(entries) = fs::read_dir(profile.join(OUT_LINKS_DIR)) else {
        return;
    };
    let entries = entries.flatten().map(|e| e.path()).collect::<Vec<_>>();
    let is_deps = |p: &&PathBuf| p.extension().is_some_and(|e| e == "deps");
    // The links last: their lock files go with them.
    let deps = entries
        .iter()
        .filter(is_deps)
        .map(|dir| (dir, shared_units::collect_dep_links(dir)));
    let links = entries
        .iter()
        .filter(|p| p.is_symlink() && !p.exists())
        .map(|link| (link, shared_units::collect_out_dir_link(link)));
    for (path, result) in deps.chain(links) {
        if let Err(e) = result {
            debug!("build.gc failed to collect {}: {e:#}", path.display());
        }
    }
}

/// The size of a build-dir, without the hard links in [`OUT_LINKS_DIR`].
fn build_dir_size(dir: &Path) -> u64 {
    cargo_util::du(dir, &[&format!("!{OUT_LINKS_DIR}")]).unwrap_or(0)
}

/// The crate name of an `incremental/<crate>-<id>` directory.
fn crate_name(dir: &Path) -> &str {
    let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
    name.rsplit_once('-').map_or(name, |(krate, _)| krate)
}

fn has_package_content(dir: &Path) -> CargoResult<bool> {
    for entry in fs::read_dir(dir)? {
        if !is_gc_lock_file(&entry?.file_name()) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether `dir` is an old-layout `build/<pkg>-<16 hex digits>` directory.
fn is_legacy_unit_dir(dir: &Path) -> bool {
    let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    match name.rsplit_once('-') {
        Some((_, hash)) => {
            has_package_content(dir).unwrap_or(true)
                && hash.len() == 16
                && hash.bytes().all(|b| b.is_ascii_hexdigit())
                && !fs::read_dir(dir).is_ok_and(|entries| {
                    entries.flatten().any(|entry| {
                        let name = entry.file_name();
                        let name = name.to_string_lossy();
                        name.len() == 16
                            && name.bytes().all(|b| b.is_ascii_hexdigit())
                            && entry.path().is_dir()
                    })
                })
        }
        None => false,
    }
}

fn read_dirs(dir: &Path) -> CargoResult<Vec<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(anyhow::Error::from(e).context(format!("reading {}", dir.display()))),
    };
    let mut dirs = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            dirs.push(entry.path());
        }
    }
    Ok(dirs)
}

/// Modification time, or the epoch if the path does not exist.
fn mtime(path: &Path) -> FileTime {
    fs::metadata(path)
        .map(|m| FileTime::from_last_modification_time(&m))
        .unwrap_or_else(|_| FileTime::zero())
}

fn newest_child_mtime(dir: &Path) -> FileTime {
    let mut newest = mtime(dir);
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            newest = newest.max(mtime(&entry.path()));
        }
    }
    newest
}

/// The newest modification time of `dir` and everything in it, stopping as
/// soon as anything is newer than `max_age`: that is all the caller needs.
fn newest_mtime_within(dir: &Path, max_age: Duration) -> FileTime {
    let mut newest = mtime(dir);
    for entry in walkdir::WalkDir::new(dir).into_iter().flatten() {
        if let Ok(meta) = entry.metadata() {
            newest = newest.max(FileTime::from_last_modification_time(&meta));
        }
        if age(newest) <= max_age {
            break;
        }
    }
    newest
}

fn age(time: FileTime) -> Duration {
    let then = SystemTime::UNIX_EPOCH + Duration::from_secs(time.unix_seconds().max(0) as u64);
    SystemTime::now()
        .duration_since(then)
        .unwrap_or(Duration::ZERO)
}

fn touch(path: &Path, time: FileTime) -> CargoResult<()> {
    if !path.exists() {
        paths::write(path, b"")?;
    }
    filetime::set_file_mtime(path, time)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn stale_gc_files(name: &str) -> (PathBuf, fs::File, fs::File) {
        let pkg = std::env::temp_dir().join(format!("gc-stale-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&pkg);
        fs::create_dir_all(&pkg).unwrap();
        let open = || {
            fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(pkg.join(GC_LOCK_FILE))
                .unwrap()
        };
        let stale = open();
        fs::remove_file(pkg.join(GC_LOCK_FILE)).unwrap();
        fs::remove_dir(&pkg).unwrap();
        fs::create_dir_all(&pkg).unwrap();
        let builder = open();
        flock::lock_shared(&builder).unwrap();
        (pkg, stale, builder)
    }

    #[cfg(unix)]
    fn assert_builder_lock_remains(pkg: &Path, builder: &fs::File) {
        use std::os::unix::fs::MetadataExt;
        let held = builder.metadata().unwrap();
        let current = fs::metadata(pkg.join(GC_LOCK_FILE)).expect("builder lock must remain");
        assert_eq!((held.dev(), held.ino()), (current.dev(), current.ino()));
    }

    #[test]
    #[cfg(unix)]
    fn stale_gc_cannot_drop_empty_package() {
        let (pkg, stale, builder) = stale_gc_files("empty");
        drop_empty_package_with_file(&pkg, stale).unwrap();
        assert_builder_lock_remains(&pkg, &builder);
        let unit = pkg.join("0123456789abcdef");
        fs::create_dir_all(&unit).unwrap();
        fs::write(unit.join("output"), "queued").unwrap();
        let unit_lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(unit_gc_lock_path(&pkg, &unit).unwrap())
            .unwrap();
        flock::lock_shared(&unit_lock).unwrap();
        let mut removed = Removed::default();
        assert_eq!(remove(&unit, Some(&pkg), &mut removed).unwrap(), 0);
        assert!(unit.join("output").exists());
        assert!(removed.skipped_in_use);
        drop(unit_lock);
        drop(builder);
        fs::remove_dir_all(pkg).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn stale_gc_cannot_remove_builder_unit() {
        let pkg = std::env::temp_dir().join(format!("gc-stale-unit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&pkg);
        fs::create_dir_all(&pkg).unwrap();
        let unit = pkg.join("0123456789abcdef");
        fs::create_dir_all(&unit).unwrap();
        fs::write(unit.join("output"), "queued").unwrap();
        let lock_path = unit_gc_lock_path(&pkg, &unit).unwrap();
        let open = || {
            fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(&lock_path)
                .unwrap()
        };
        let stale = open();
        fs::remove_file(&lock_path).unwrap();
        let builder = open();
        flock::lock_shared(&builder).unwrap();
        let mut removed = Removed::default();
        assert_eq!(
            remove_with_file(
                &unit,
                Some(&pkg),
                &mut removed,
                Some((lock_path.clone(), stale))
            )
            .unwrap(),
            0
        );
        assert!(unit.join("output").exists());
        assert!(removed.skipped_in_use);
        drop(builder);
        fs::remove_dir_all(pkg).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn gc_removes_stale_sibling_while_another_unit_is_locked() {
        let tmp = std::env::temp_dir().join(format!("gc-sibling-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let pkg = tmp.join("debug/build/foo");
        let active = pkg.join("aaaaaaaaaaaaaaaa");
        let stale = pkg.join("bbbbbbbbbbbbbbbb");
        fs::create_dir_all(&active).unwrap();
        fs::create_dir_all(&stale).unwrap();
        fs::write(active.join("output"), "active-payload").unwrap();
        fs::write(stale.join("output"), "stale-payload").unwrap();
        let active_lock_path = unit_gc_lock_path(&pkg, &active).unwrap();
        let active_lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&active_lock_path)
            .unwrap();
        flock::lock_shared(&active_lock).unwrap();

        let settings = GcSettings {
            max_unused: Duration::ZERO,
            max_size: MaxSize::Bytes(0),
            ..GcSettings::default()
        };
        let mut removed = Removed::default();
        let over_budget = collect(
            &tmp,
            &HashSet::default(),
            0,
            FileTime::now(),
            &settings,
            None,
            &mut removed,
        )
        .unwrap();

        // Active unit stays protected while stale sibling in the same package is reclaimed.
        assert!(active.join("output").is_file());
        assert!(!stale.exists());
        assert!(over_budget);
        assert!(removed.skipped_in_use);
        assert!(removed.count >= 1);

        drop(active_lock);
        let mut removed2 = Removed::default();
        let over_budget2 = collect(
            &tmp,
            &HashSet::default(),
            0,
            FileTime::now(),
            &settings,
            None,
            &mut removed2,
        )
        .unwrap();
        assert!(!active.exists());
        assert!(!pkg.exists());
        assert!(!over_budget2);
        assert!(!removed2.skipped_in_use);
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn legacy_unit_dirs() {
        assert!(is_legacy_unit_dir(Path::new(
            "build/nsh-core-0123456789abcdef"
        )));
        assert!(is_legacy_unit_dir(Path::new(
            "build/serde-abcdef0123456789"
        )));
        assert!(!is_legacy_unit_dir(Path::new("build/nsh-core")));
        assert!(!is_legacy_unit_dir(Path::new("build/serde")));
        assert!(!is_legacy_unit_dir(Path::new("build/foo-0123")));
    }

    #[test]
    fn a_package_with_only_its_lock_is_not_a_legacy_unit() {
        let tmp =
            std::env::temp_dir().join(format!("build-dir-gc-lock-only-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let pkg = tmp.join("debug/build/x-0123456789abcdef");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(pkg.join(GC_LOCK_FILE), "").unwrap();
        assert!(!has_package_content(&pkg).unwrap());
        assert!(!is_legacy_unit_dir(&pkg));
        let mut removed = Removed::default();
        assert_eq!(remove(&pkg, Some(&pkg), &mut removed).unwrap(), 0);
        assert_eq!(removed.count, 0);
        assert_eq!(removed.bytes, 0);
        assert!(pkg.join(GC_LOCK_FILE).exists());
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn removing_zero_bytes_is_not_counted() {
        let tmp = std::env::temp_dir().join(format!("build-dir-gc-zero-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let legacy = tmp.join("debug/build/old-0123456789abcdef");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("output"), "").unwrap();
        let mut removed = Removed::default();
        assert_eq!(remove(&legacy, Some(&legacy), &mut removed).unwrap(), 0);
        assert!(!legacy.join("output").exists());
        assert_eq!(removed.count, 0);
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn dropping_a_vanished_package_is_not_an_error() {
        let tmp =
            std::env::temp_dir().join(format!("build-dir-gc-vanished-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let pkg = tmp.join("debug/build/gone");
        fs::create_dir_all(&tmp).unwrap();
        drop_empty_package(&pkg).unwrap();
        let mut removed = Removed::default();
        assert_eq!(remove(&pkg, Some(&pkg), &mut removed).unwrap(), 0);
        assert!(!pkg.exists());
        fs::create_dir_all(&pkg).unwrap();
        drop_empty_package(&pkg).unwrap();
        assert!(!pkg.exists());
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn gc_preserves_packages_with_legacy_names() {
        for name in ["hold-0123456789abcdef", "build"] {
            let tmp =
                std::env::temp_dir().join(format!("build-dir-gc-name-{}", std::process::id()));
            let _ = fs::remove_dir_all(&tmp);
            let pkg = tmp.join("debug/build").join(name);
            let unit = pkg.join("fedcba9876543210");
            fs::create_dir_all(unit.join("fingerprint")).unwrap();
            fs::write(unit.join("fingerprint/invoked.timestamp"), "queued").unwrap();
            let lock = fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(unit_gc_lock_path(&pkg, &unit).unwrap())
                .unwrap();
            flock::lock_shared(&lock).unwrap();
            let settings = GcSettings {
                max_unused: Duration::ZERO,
                max_size: MaxSize::Bytes(0),
                ..GcSettings::default()
            };
            let mut removed = Removed::default();
            let collect = |live: &HashSet<PathBuf>, removed: &mut Removed| {
                collect(&tmp, live, 0, FileTime::now(), &settings, None, removed).unwrap();
            };
            collect(&HashSet::default(), &mut removed);
            assert!(unit.join("fingerprint/invoked.timestamp").is_file());
            // Even a package-level candidate must respect the guard.
            remove(&pkg, Some(&pkg), &mut removed).unwrap();
            assert!(unit.is_dir());
            drop(lock);
            remove(&pkg, Some(&pkg), &mut removed).unwrap();
            assert!(unit.is_dir());
            collect(&HashSet::from_iter([unit.clone()]), &mut removed);
            assert!(unit.is_dir());
            collect(&HashSet::default(), &mut removed);
            assert!(!unit.exists());
            assert!(!pkg.exists());

            let legacy = tmp.join("debug/build/old-0123456789abcdef");
            fs::create_dir_all(legacy.join("out")).unwrap();
            fs::write(legacy.join("output"), "old").unwrap();
            collect(&HashSet::default(), &mut removed);
            assert!(!legacy.join("out").exists());
            assert!(!legacy.join("output").exists());
            assert!(!legacy.exists());
            fs::remove_dir_all(tmp).unwrap();
        }
    }

    #[test]
    fn repeated_gc_removes_empty_packages() {
        let tmp = std::env::temp_dir().join(format!("build-dir-gc-repeat-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        for name in ["plain", "x-0123456789abcdef"] {
            let pkg = tmp.join("debug/build").join(name);
            fs::create_dir_all(pkg.join("fedcba9876543210")).unwrap();
            fs::write(pkg.join("fedcba9876543210/output"), "old").unwrap();
        }
        let legacy = tmp.join("debug/build/old-0123456789abcdef");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("output"), "old").unwrap();
        let settings = GcSettings {
            max_unused: Duration::ZERO,
            max_size: MaxSize::None,
            ..GcSettings::default()
        };
        for run in 0..3 {
            let mut removed = Removed::default();
            collect(
                &tmp,
                &HashSet::default(),
                0,
                FileTime::now(),
                &settings,
                None,
                &mut removed,
            )
            .unwrap();
            if run > 0 {
                assert_eq!(removed.count, 0);
            }
        }
        assert!(read_dirs(&tmp.join("debug/build")).unwrap().is_empty());
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn tmp_build_paths_have_no_package_lock() {
        for idle in [false, true] {
            let tmp = std::env::temp_dir().join(format!(
                "build-dir-gc-tmp-build-{}-{idle}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&tmp);
            let data = tmp.join("tmp/x/build/data");
            fs::create_dir_all(&data).unwrap();
            fs::write(data.join("output"), "old").unwrap();
            for path in [&data, &data.join("output")] {
                filetime::set_file_mtime(path, days_ago(3)).unwrap();
            }
            let mut removed = Removed::default();
            if idle {
                strip_idle_project(&tmp, Duration::from_secs(24 * 3600), &mut removed).unwrap();
            } else {
                let settings = GcSettings {
                    max_size: MaxSize::None,
                    ..GcSettings::default()
                };
                collect(
                    &tmp,
                    &HashSet::default(),
                    0,
                    FileTime::now(),
                    &settings,
                    None,
                    &mut removed,
                )
                .unwrap();
            }
            assert!(!tmp.join("tmp/x/build").join(GC_LOCK_FILE).exists());
            assert!(!data.exists());
            fs::remove_dir_all(tmp).unwrap();
        }
    }

    #[test]
    fn profile_dirs_of_a_build_dir() {
        let tmp = std::env::temp_dir().join(format!("build-dir-gc-{}", std::process::id()));
        for dir in [
            "debug/build",
            "release/incremental",
            "aarch64-apple-ios/debug/build",
            "tmp",
        ] {
            fs::create_dir_all(tmp.join(dir)).unwrap();
        }
        let mut found = profile_dirs(&tmp).unwrap();
        found.sort();
        let _ = fs::remove_dir_all(&tmp);
        let rel: Vec<_> = found
            .iter()
            .map(|p| p.strip_prefix(&tmp).unwrap())
            .collect();
        assert_eq!(
            rel,
            [
                Path::new("aarch64-apple-ios/debug"),
                Path::new("debug"),
                Path::new("release")
            ]
        );
    }

    #[test]
    fn idle_projects() {
        let tmp = std::env::temp_dir().join(format!("build-dir-gc-idle-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let old = FileTime::from_unix_time(FileTime::now().unix_seconds() - 8 * 24 * 3600, 0);
        let project = |name: &str, time: FileTime| {
            let dir = tmp.join(name);
            fs::create_dir_all(dir.join("debug/build/foo/0123456789abcdef")).unwrap();
            for file in ["CACHEDIR.TAG", "debug/.cargo-build-lock"] {
                fs::write(dir.join(file), "").unwrap();
                filetime::set_file_mtime(dir.join(file), time).unwrap();
            }
            for d in [
                "debug/build/foo/0123456789abcdef",
                "debug/build/foo",
                "debug/build",
                "debug",
                "",
            ] {
                filetime::set_file_mtime(dir.join(d), time).unwrap();
            }
            dir
        };
        let idle = project("idle-1", old);
        let recent = project("recent-1", FileTime::now());
        let current = project("current-1", old);
        let locked = project("locked-1", old);
        let checkout_locked = project("checkout-locked-1", old);
        let checkout_lock_file = checkout_locked.join(".cargo-checkout-lock-0123456789abcdef");
        fs::write(&checkout_lock_file, "").unwrap();
        filetime::set_file_mtime(&checkout_lock_file, old).unwrap();
        filetime::set_file_mtime(&checkout_locked, old).unwrap();
        let not_cargo = project("other", old);
        fs::remove_file(not_cargo.join("CACHEDIR.TAG")).unwrap();
        filetime::set_file_mtime(&not_cargo, old).unwrap();
        let interrupted = tmp.join(".gone-1.removing-1");
        fs::create_dir_all(&interrupted).unwrap();
        let lock = fs::File::open(locked.join("debug/.cargo-build-lock")).unwrap();
        flock::lock_shared(&lock).unwrap();
        let checkout_lock = fs::File::open(&checkout_lock_file).unwrap();
        flock::lock_shared(&checkout_lock).unwrap();

        let mut removed = Removed::default();
        let settings = GcSettings {
            projects_max_size: MaxSize::None,
            ..GcSettings::default()
        };
        collect_idle_projects(&tmp, &[current.as_path()], &settings, &mut removed).unwrap();
        drop(lock);
        drop(checkout_lock);
        let left = |d: &Path| d.exists();
        let result = (
            left(&idle),
            left(&recent),
            left(&current),
            left(&locked),
            left(&checkout_locked),
            left(&not_cargo),
            left(&interrupted),
            removed.projects,
        );
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(result, (false, true, true, true, true, true, false, 1));
    }

    /// A project build-dir last built `days` ago, with a unit and an
    /// incremental dir of `bytes` each.
    fn built_project(tmp: &Path, name: &str, days: i64, bytes: usize) -> PathBuf {
        let dir = tmp.join(name);
        let unit = dir.join("debug/build/foo/0123456789abcdef");
        let inc = dir.join("debug/incremental/foo-1abc/s-1");
        fs::create_dir_all(&unit).unwrap();
        fs::create_dir_all(&inc).unwrap();
        fs::write(unit.join("libfoo.rlib"), vec![0u8; bytes]).unwrap();
        fs::write(inc.join("0.o"), vec![0u8; bytes]).unwrap();
        fs::write(dir.join("CACHEDIR.TAG"), "").unwrap();
        fs::write(dir.join(BUILD_SIZES_FILE), "").unwrap();
        filetime::set_file_mtime(dir.join(BUILD_SIZES_FILE), days_ago(days)).unwrap();
        dir
    }

    #[test]
    fn idle_projects_lose_incremental_dirs() {
        let tmp = std::env::temp_dir().join(format!("build-dir-gc-strip-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let active = built_project(&tmp, "active-1", 0, 10);
        let idle = built_project(&tmp, "idle-1", 2, 10);

        let mut removed = Removed::default();
        let settings = GcSettings {
            projects_max_size: MaxSize::None,
            ..GcSettings::default()
        };
        collect_idle_projects(&tmp, &[], &settings, &mut removed).unwrap();
        let result = (
            active.join("debug/incremental/foo-1abc").exists(),
            idle.join("debug/incremental/foo-1abc").exists(),
            idle.join("debug/build/foo/0123456789abcdef").exists(),
            // Stripping is not a use: it still ages out in a week.
            age(last_project_use(&idle).unwrap()) > Duration::from_secs(24 * 3600),
            removed.projects,
        );
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(result, (true, false, true, true, 0));
    }

    #[test]
    fn projects_fit_their_limit() {
        let tmp = std::env::temp_dir().join(format!("build-dir-gc-total-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let size = 64 * 1024;
        let newest = built_project(&tmp, "newest-1", 0, size);
        let middle = built_project(&tmp, "middle-1", 0, size);
        let oldest = built_project(&tmp, "oldest-1", 0, size);
        filetime::set_file_mtime(newest.join(BUILD_SIZES_FILE), hours_ago(7)).unwrap();
        filetime::set_file_mtime(middle.join(BUILD_SIZES_FILE), hours_ago(8)).unwrap();
        filetime::set_file_mtime(oldest.join(BUILD_SIZES_FILE), hours_ago(9)).unwrap();
        let current = built_project(&tmp, "current-1", 5, size);

        let mut removed = Removed::default();
        let settings = GcSettings {
            // Room for two of the three others.
            projects_max_size: MaxSize::Bytes(5 * size as u64),
            ..GcSettings::default()
        };
        collect_idle_projects(&tmp, &[current.as_path()], &settings, &mut removed).unwrap();
        let result = (
            newest.exists(),
            middle.exists(),
            oldest.exists(),
            current.exists(),
            removed.projects,
        );
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(result, (true, true, false, true, 1));
    }

    fn hours_ago(hours: i64) -> FileTime {
        FileTime::from_unix_time(FileTime::now().unix_seconds() - hours * 3600, 0)
    }

    #[test]
    fn recent_projects_stay_unless_the_disk_is_full() {
        let tmp = std::env::temp_dir().join(format!("build-dir-gc-evict-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let projects = [("old-1", 9), ("recent-1", 2), ("newest-1", 1)].map(|(name, hours)| {
            let dir = built_project(&tmp, name, 0, 1);
            (dir, Duration::from_secs(hours * 3600), 100)
        });
        let left = |projects: &[(PathBuf, Duration, u64)]| {
            projects
                .iter()
                .map(|(d, _, _)| d.exists())
                .collect::<Vec<_>>()
        };

        // Over the limit: only the project not built recently goes.
        let mut removed = Removed::default();
        evict_projects(&tmp, projects.to_vec(), 300, 50, 0, &mut removed).unwrap();
        let over_limit = (left(&projects), removed.projects);

        // Short of free space: recent ones go too, oldest first, until enough.
        evict_projects(&tmp, projects.to_vec(), 200, u64::MAX, 150, &mut removed).unwrap();
        let disk_full = (left(&projects), removed.projects);
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(over_limit, (vec![false, true, true], 1));
        assert_eq!(disk_full, (vec![false, false, false], 3));
    }

    #[test]
    fn links_to_libraries_do_not_count_twice() {
        let tmp = tempfile::tempdir().unwrap();
        let unit = tmp.path().join("debug/build/bar/1/out");
        let links = tmp.path().join("debug").join(OUT_LINKS_DIR).join("t.deps");
        fs::create_dir_all(&unit).unwrap();
        fs::create_dir_all(&links).unwrap();
        fs::write(unit.join("libbar.rlib"), "12345").unwrap();
        fs::hard_link(unit.join("libbar.rlib"), links.join("libbar.rlib")).unwrap();
        assert_eq!(build_dir_size(tmp.path()), 5);
    }

    #[test]
    fn project_sizes_are_cached_until_the_next_build() {
        let tmp = std::env::temp_dir().join(format!("build-dir-gc-du-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let dir = built_project(&tmp, "foo-1", 2, 4096);
        let measured = project_size(&dir);
        // Not walked again: a stale cache shows.
        fs::write(dir.join(SIZE_CACHE_FILE), "7").unwrap();
        let cached = project_size(&dir);
        // A build since makes it measure again.
        filetime::set_file_mtime(dir.join(SIZE_CACHE_FILE), days_ago(3)).unwrap();
        let rebuilt = project_size(&dir);
        let _ = fs::remove_dir_all(&tmp);
        assert!(measured >= 2 * 4096, "{measured}");
        assert_eq!(cached, 7);
        // Measured again (now with the cache file in it).
        assert!(rebuilt >= measured && rebuilt < measured + 64, "{rebuilt}");
    }

    #[test]
    fn free_space_kept() {
        let gib = 1024 * 1024 * 1024;
        assert_eq!(min_free_space(100 * gib), 5 * gib);
        assert_eq!(min_free_space(1000 * gib), 20 * gib);
    }

    #[test]
    fn foreign_outputs() {
        let tmp = std::env::temp_dir().join(format!("build-dir-gc-foreign-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let profile = tmp.join("debug");
        let cross = tmp.join("wasm32-unknown-unknown/debug");
        for p in [&profile, &cross] {
            fs::create_dir_all(p.join("deps")).unwrap();
            fs::write(p.join(".cargo-lock"), "").unwrap();
            fs::write(p.join("deps/libfoo.rlib"), "x").unwrap();
            fs::write(p.join("foo"), "bin").unwrap();
        }
        fs::create_dir_all(profile.join("incremental/foo-1/s-1")).unwrap();
        for f in [
            "deps/libfoo.rlib",
            "deps",
            "incremental/foo-1/s-1",
            "incremental/foo-1",
            "incremental",
        ] {
            filetime::set_file_mtime(profile.join(f), days_ago(1)).unwrap();
        }
        // Written a moment ago: a build may be running.
        let mut removed = Removed::default();
        collect_foreign_outputs(&tmp, Duration::from_secs(3600), &mut removed).unwrap();
        let result = (
            profile.join("deps").exists(),
            profile.join("incremental").exists(),
            profile.join("foo").exists(),
            cross.join("deps").exists(),
            removed.count,
        );
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(result, (false, false, true, true, 2));
    }

    fn days_ago(days: i64) -> FileTime {
        FileTime::from_unix_time(FileTime::now().unix_seconds() - days * 24 * 3600, 0)
    }

    #[test]
    fn superseded_variants() {
        let tmp =
            std::env::temp_dir().join(format!("build-dir-gc-variants-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let unit = |name: &str, variant: Option<&str>| {
            let dir = tmp.join(name);
            fs::create_dir_all(&dir).unwrap();
            if let Some(v) = variant {
                fs::write(dir.join(VARIANT_FILE), v).unwrap();
            }
            dir
        };
        // a: replaced by a newer build two days ago -> removed.
        // b: the newest of variant 1 -> kept.
        // c: replaced, but used within a day -> kept.
        // d: the only unit of variant 2 -> kept.
        // e: no variant recorded (built before) -> kept.
        // f: replaced by g, which this build uses -> removed.
        let units = vec![
            (unit("a", Some("1")), days_ago(3)),
            (unit("b", Some("1")), days_ago(2)),
            (unit("c", Some("3")), FileTime::now()),
            (unit("c2", Some("3")), FileTime::now()),
            (unit("d", Some("2")), days_ago(5)),
            (unit("e", None), days_ago(5)),
            (unit("f", Some("4")), days_ago(2)),
            (unit("g", Some("4")), days_ago(9)),
        ];
        let mut live = HashSet::default();
        live.insert(tmp.join("g"));
        let mut units = units;
        let mut removed = Removed::default();
        let day = Duration::from_secs(24 * 3600);
        remove_superseded_variants(&mut units, None, &live, day, &mut removed).unwrap();
        let mut left: Vec<_> = units
            .iter()
            .map(|(u, _)| u.file_name().unwrap().to_str().unwrap().to_string())
            .collect();
        left.sort();
        let gone = (tmp.join("a").exists(), tmp.join("f").exists());
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(left, ["b", "c", "c2", "d", "e", "g"]);
        assert_eq!(gone, (false, false));
        assert_eq!(removed.count, 2);
    }

    #[cfg(any(unix, windows))]
    fn write_dep_info(dep_path: &Path, target_path: &Path) {
        let rendered = target_path.to_str().unwrap().replace(' ', "\\ ");
        fs::write(dep_path, format!("{rendered}: src/main.rs\n")).unwrap();
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn parse_dep_info_target_name_cases() {
        let tmp = std::env::temp_dir().join(format!(
            "build-dir-gc-parse-dep-info-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let dep = tmp.join("foo.d");

        // Windows drive path
        fs::write(&dep, "C:\\proj\\target\\debug\\foo.exe: src/main.rs\n").unwrap();
        assert_eq!(parse_dep_info_target_name(&dep).as_deref(), Some("foo.exe"));

        // Escaped spaces in path
        fs::write(
            &dep,
            "C:\\my\\ proj\\target\\debug\\foo.exe: C:\\my\\ proj\\src\\main.rs\n",
        )
        .unwrap();
        assert_eq!(parse_dep_info_target_name(&dep).as_deref(), Some("foo.exe"));

        // Relative path (dep-info-basedir)
        fs::write(&dep, "target/debug/foo: src/main.rs\n").unwrap();
        assert_eq!(parse_dep_info_target_name(&dep).as_deref(), Some("foo"));

        // Empty dependency list
        fs::write(&dep, "foo.exe:\r\n").unwrap();
        assert_eq!(parse_dep_info_target_name(&dep).as_deref(), Some("foo.exe"));

        // Empty file
        fs::write(&dep, "").unwrap();
        assert_eq!(parse_dep_info_target_name(&dep), None);

        // Invalid content (no colon)
        fs::write(&dep, "not a dep info file\n").unwrap();
        assert_eq!(parse_dep_info_target_name(&dep), None);

        // Stem mismatch
        fs::write(&dep, "bar.exe: src/main.rs\n").unwrap();
        assert_eq!(parse_dep_info_target_name(&dep), None);

        // Trailing separator / dot / dotdot
        for invalid in ["C:\\proj\\:\n", ".: src/main.rs\n", "..: src/main.rs\n"] {
            fs::write(&dep, invalid).unwrap();
            assert_eq!(parse_dep_info_target_name(&dep), None);
        }

        let _ = fs::remove_dir_all(&tmp);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn orphan_outputs() {
        let tmp = std::env::temp_dir().join(format!("build-dir-gc-orphans-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let profile = tmp.join("target/debug");
        let build_dir = tmp.join("build-dir");
        let unit = build_dir.join("unit");
        fs::create_dir_all(profile.join("examples")).unwrap();
        fs::create_dir_all(&unit).unwrap();
        fs::write(profile.join(".cargo-lock"), "").unwrap();
        let output = |rel: &str, linked: bool, time: FileTime| {
            let path = profile.join(rel);
            fs::write(&path, "bin").unwrap();
            write_dep_info(&path.with_extension("d"), &path);
            if linked {
                fs::hard_link(&path, unit.join(rel.replace('/', "-"))).unwrap();
            }
            filetime::set_file_mtime(&path, time).unwrap();
            path
        };
        let orphan = output("examples/old", false, days_ago(3));
        let linked = output("app", true, days_ago(3));
        let recent = output("fresh", false, FileTime::now());
        let not_cargo = profile.join("notes.txt");
        fs::write(&not_cargo, "mine").unwrap();
        filetime::set_file_mtime(&not_cargo, days_ago(3)).unwrap();

        let mut removed = Removed::default();
        let day = Duration::from_secs(24 * 3600);
        collect_orphan_outputs(
            &tmp.join("target"),
            &build_dir,
            "x86_64-unknown-linux-gnu",
            &HashSet::default(),
            day,
            &mut removed,
        )
        .unwrap();
        let result = (
            orphan.exists(),
            orphan.with_extension("d").exists(),
            linked.exists(),
            recent.exists(),
            not_cargo.exists(),
            removed.count,
        );
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(result, (false, false, true, true, true, 1));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn orphan_outputs_sibling_pdb_and_dep_info() {
        let tmp = std::env::temp_dir().join(format!(
            "build-dir-gc-orphans-sibling-pdb-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let profile = tmp.join("target/debug");
        let build_dir = tmp.join("build-dir");
        fs::create_dir_all(&profile).unwrap();
        fs::create_dir_all(&build_dir).unwrap();
        fs::write(profile.join(".cargo-lock"), "").unwrap();

        let exe = profile.join("old.exe");
        let pdb = profile.join("old.pdb");
        let dep = profile.join("old.d");
        fs::write(&exe, "bin").unwrap();
        fs::write(&pdb, "pdb").unwrap();
        write_dep_info(&dep, &exe);
        filetime::set_file_mtime(&exe, days_ago(3)).unwrap();
        filetime::set_file_mtime(&pdb, days_ago(3)).unwrap();
        filetime::set_file_mtime(&dep, days_ago(3)).unwrap();

        let mut removed = Removed::default();
        let day = Duration::from_secs(24 * 3600);
        collect_orphan_outputs(
            &tmp.join("target"),
            &build_dir,
            "x86_64-pc-windows-msvc",
            &HashSet::default(),
            day,
            &mut removed,
        )
        .unwrap();
        let result = (exe.exists(), pdb.exists(), dep.exists(), removed.count);
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(result, (false, false, false, 2));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn orphan_outputs_hyphenated_bin_with_underscored_pdb() {
        let tmp = std::env::temp_dir().join(format!(
            "build-dir-gc-orphans-hyphen-pdb-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let profile = tmp.join("target/debug");
        let build_dir = tmp.join("build-dir");
        fs::create_dir_all(&profile).unwrap();
        fs::create_dir_all(&build_dir).unwrap();
        fs::write(profile.join(".cargo-lock"), "").unwrap();

        let exe = profile.join("my-app.exe");
        let pdb = profile.join("my_app.pdb");
        let dep = profile.join("my-app.d");
        let txt = profile.join("my_app.txt");
        fs::write(&exe, "bin").unwrap();
        fs::write(&pdb, "pdb").unwrap();
        write_dep_info(&dep, &exe);
        fs::write(&txt, "keep").unwrap();
        for p in [&exe, &pdb, &dep, &txt] {
            filetime::set_file_mtime(p, days_ago(3)).unwrap();
        }

        let mut removed = Removed::default();
        let day = Duration::from_secs(24 * 3600);
        collect_orphan_outputs(
            &tmp.join("target"),
            &build_dir,
            "x86_64-pc-windows-msvc",
            &HashSet::default(),
            day,
            &mut removed,
        )
        .unwrap();
        let result = (
            exe.exists(),
            pdb.exists(),
            dep.exists(),
            txt.exists(),
            removed.count,
        );
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(result, (false, false, false, true, 2));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn orphan_outputs_keeps_dep_info_when_sibling_still_linked() {
        let tmp = std::env::temp_dir().join(format!(
            "build-dir-gc-orphans-linked-sibling-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let profile = tmp.join("target/debug");
        let build_dir = tmp.join("build-dir");
        let unit = build_dir.join("unit");
        fs::create_dir_all(&profile).unwrap();
        fs::create_dir_all(&unit).unwrap();
        fs::write(profile.join(".cargo-lock"), "").unwrap();

        let exe = profile.join("app.exe");
        let pdb = profile.join("app.pdb");
        let dep = profile.join("app.d");
        fs::write(&exe, "bin").unwrap();
        fs::hard_link(&exe, unit.join("app.exe")).unwrap();
        fs::write(&pdb, "pdb").unwrap();
        write_dep_info(&dep, &exe);
        for p in [&exe, &pdb, &dep] {
            filetime::set_file_mtime(p, days_ago(3)).unwrap();
        }

        let mut removed = Removed::default();
        let day = Duration::from_secs(24 * 3600);
        collect_orphan_outputs(
            &tmp.join("target"),
            &build_dir,
            "x86_64-pc-windows-msvc",
            &HashSet::default(),
            day,
            &mut removed,
        )
        .unwrap();
        let result = (exe.exists(), pdb.exists(), dep.exists(), removed.count);
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(result, (true, false, true, 1));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn orphan_outputs_double_extension_dwp() {
        let tmp =
            std::env::temp_dir().join(format!("build-dir-gc-orphans-dwp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let profile = tmp.join("target/debug");
        let build_dir = tmp.join("build-dir");
        fs::create_dir_all(&profile).unwrap();
        fs::create_dir_all(&build_dir).unwrap();
        fs::write(profile.join(".cargo-lock"), "").unwrap();

        let so = profile.join("libfoo.so");
        let dwp = profile.join("libfoo.so.dwp");
        let dep = profile.join("libfoo.d");
        fs::write(&so, "so").unwrap();
        fs::write(&dwp, "dwp").unwrap();
        write_dep_info(&dep, &so);
        for p in [&so, &dwp, &dep] {
            filetime::set_file_mtime(p, days_ago(3)).unwrap();
        }

        let mut removed = Removed::default();
        let day = Duration::from_secs(24 * 3600);
        collect_orphan_outputs(
            &tmp.join("target"),
            &build_dir,
            "x86_64-unknown-linux-gnu",
            &HashSet::default(),
            day,
            &mut removed,
        )
        .unwrap();
        let result = (so.exists(), dwp.exists(), dep.exists(), removed.count);
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(result, (false, false, false, 2));
    }

    #[cfg(windows)]
    #[test]
    fn orphan_outputs_skips_locked_file_and_keeps_its_dep_info() {
        use std::os::windows::fs::OpenOptionsExt;

        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

        let tmp = std::env::temp_dir().join(format!(
            "build-dir-gc-orphans-locked-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let profile = tmp.join("target/debug");
        let build_dir = tmp.join("build-dir");
        fs::create_dir_all(&profile).unwrap();
        fs::create_dir_all(&build_dir).unwrap();
        fs::write(profile.join(".cargo-lock"), "").unwrap();

        let busy = profile.join("busy.exe");
        let busy_dep = profile.join("busy.d");
        let other = profile.join("other.exe");
        let other_dep = profile.join("other.d");
        fs::write(&busy, "busy").unwrap();
        write_dep_info(&busy_dep, &busy);
        fs::write(&other, "other").unwrap();
        write_dep_info(&other_dep, &other);
        for p in [&busy, &busy_dep, &other, &other_dep] {
            filetime::set_file_mtime(p, days_ago(3)).unwrap();
        }

        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&busy)
            .unwrap();

        let mut removed = Removed::default();
        let day = Duration::from_secs(24 * 3600);
        collect_orphan_outputs(
            &tmp.join("target"),
            &build_dir,
            "x86_64-pc-windows-msvc",
            &HashSet::default(),
            day,
            &mut removed,
        )
        .unwrap();
        let result = (
            busy.exists(),
            busy_dep.exists(),
            other.exists(),
            other_dep.exists(),
            removed.count,
        );
        drop(lock);
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(result, (true, true, false, false, 1));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn orphan_outputs_does_not_match_unrelated_double_extension() {
        let tmp = std::env::temp_dir().join(format!(
            "build-dir-gc-orphans-unrelated-double-ext-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let profile = tmp.join("target/debug");
        let build_dir = tmp.join("build-dir");
        fs::create_dir_all(&profile).unwrap();
        fs::create_dir_all(&build_dir).unwrap();
        fs::write(profile.join(".cargo-lock"), "").unwrap();

        let dep = profile.join("foo.d");
        let user_file = profile.join("foo.bar.exe");
        write_dep_info(&dep, &profile.join("foo.exe"));
        fs::write(&user_file, "user").unwrap();
        for p in [&dep, &user_file] {
            filetime::set_file_mtime(p, days_ago(3)).unwrap();
        }

        let mut removed = Removed::default();
        let day = Duration::from_secs(24 * 3600);
        collect_orphan_outputs(
            &tmp.join("target"),
            &build_dir,
            "x86_64-pc-windows-msvc",
            &HashSet::default(),
            day,
            &mut removed,
        )
        .unwrap();
        let result = (user_file.exists(), dep.exists(), removed.count);
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(result, (true, true, 0));
    }

    #[cfg(windows)]
    #[test]
    fn orphan_outputs_case_insensitive_on_windows() {
        use std::ffi::OsStr;

        let tmp = std::env::temp_dir().join(format!(
            "build-dir-gc-orphans-win-case-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let profile = tmp.join("target/debug");
        let build_dir = tmp.join("build-dir");
        fs::create_dir_all(&profile).unwrap();
        fs::create_dir_all(&build_dir).unwrap();
        fs::write(profile.join(".cargo-lock"), "").unwrap();

        let foo_dep = profile.join("foo.d");
        let foo_exe = profile.join("Foo.EXE");
        let app_dep = profile.join("My-App.D");
        let app_pdb = profile.join("MY_APP.PDB");
        let dwp_dep = profile.join("libfoo.d");
        let dwp_file = profile.join("LibFoo.SO.DWP");
        write_dep_info(&foo_dep, &profile.join("foo.exe"));
        fs::write(&foo_exe, "data").unwrap();
        write_dep_info(&app_dep, &profile.join("my-app.exe"));
        fs::write(&app_pdb, "data").unwrap();
        write_dep_info(&dwp_dep, &profile.join("libfoo.so"));
        fs::write(&dwp_file, "data").unwrap();
        for p in [&foo_dep, &foo_exe, &app_dep, &app_pdb, &dwp_dep, &dwp_file] {
            filetime::set_file_mtime(p, days_ago(3)).unwrap();
        }

        let mut removed = Removed::default();
        let day = Duration::from_secs(24 * 3600);
        collect_orphan_outputs(
            &tmp.join("target"),
            &build_dir,
            "x86_64-pc-windows-msvc",
            &HashSet::default(),
            day,
            &mut removed,
        )
        .unwrap();
        let result = (
            foo_dep.exists(),
            foo_exe.exists(),
            app_dep.exists(),
            app_pdb.exists(),
            dwp_dep.exists(),
            dwp_file.exists(),
            removed.count,
        );
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(result, (false, false, false, false, false, false, 3));

        assert_eq!(
            exact_dep_info_key(OsStr::new("Foo")),
            exact_dep_info_key(OsStr::new("foo"))
        );
    }

    #[cfg(windows)]
    #[test]
    fn orphan_outputs_does_not_fold_unicode_lookalikes_on_windows() {
        use std::ffi::OsStr;

        assert_ne!(
            exact_dep_info_key(OsStr::new("K.exe")),
            exact_dep_info_key(OsStr::new("\u{212A}.exe"))
        );
        assert_ne!(
            live_output_key(Path::new("target/debug/K.exe")),
            live_output_key(Path::new("target/debug/\u{212A}.exe"))
        );
        assert_ne!(
            exact_dep_info_key(OsStr::new("I.exe")),
            exact_dep_info_key(OsStr::new("\u{0130}.exe"))
        );
        assert_ne!(
            live_output_key(Path::new("target/debug/I.exe")),
            live_output_key(Path::new("target/debug/\u{0130}.exe"))
        );

        let tmp = std::env::temp_dir().join(format!(
            "build-dir-gc-orphans-win-unicode-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let profile = tmp.join("target/debug");
        let build_dir = tmp.join("build-dir");
        let unit = build_dir.join("unit");
        fs::create_dir_all(&profile).unwrap();
        fs::create_dir_all(&unit).unwrap();
        fs::write(profile.join(".cargo-lock"), "").unwrap();

        let k_exe = profile.join("K.exe");
        let k_dep = profile.join("K.d");
        let kelvin_exe = profile.join("\u{212A}.exe");
        let i_exe = profile.join("I.exe");
        let i_dep = profile.join("I.d");
        let dotted_i_exe = profile.join("\u{0130}.exe");

        fs::write(&k_exe, "k").unwrap();
        fs::hard_link(&k_exe, unit.join("K.exe")).unwrap();
        write_dep_info(&k_dep, &k_exe);
        fs::write(&kelvin_exe, "kelvin").unwrap();

        fs::write(&i_exe, "i").unwrap();
        fs::hard_link(&i_exe, unit.join("I.exe")).unwrap();
        write_dep_info(&i_dep, &i_exe);
        fs::write(&dotted_i_exe, "dotted").unwrap();

        for p in [&k_exe, &k_dep, &kelvin_exe, &i_exe, &i_dep, &dotted_i_exe] {
            filetime::set_file_mtime(p, days_ago(3)).unwrap();
        }

        let mut removed = Removed::default();
        let day = Duration::from_secs(24 * 3600);
        collect_orphan_outputs(
            &tmp.join("target"),
            &build_dir,
            "x86_64-pc-windows-msvc",
            &HashSet::default(),
            day,
            &mut removed,
        )
        .unwrap();
        let result = (
            k_exe.exists(),
            k_dep.exists(),
            kelvin_exe.exists(),
            i_exe.exists(),
            i_dep.exists(),
            dotted_i_exe.exists(),
            removed.count,
        );
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(result, (true, true, true, true, true, true, 0));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn orphan_outputs_keeps_live_copy_with_old_mtime() {
        let tmp = std::env::temp_dir().join(format!(
            "build-dir-gc-orphans-live-copy-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let profile = tmp.join("target/debug");
        let build_dir = tmp.join("build-dir");
        let unit = build_dir.join("unit");
        fs::create_dir_all(&profile).unwrap();
        fs::create_dir_all(&unit).unwrap();
        fs::write(profile.join(".cargo-lock"), "").unwrap();
        fs::write(unit.join("app.exe"), "bin").unwrap();

        let app_exe = profile.join("app.exe");
        let app_pdb = profile.join("app.pdb");
        let app_dep = profile.join("app.d");
        let stale_exe = profile.join("stale.exe");
        let stale_dep = profile.join("stale.d");
        fs::write(&app_exe, "bin").unwrap();
        fs::write(&app_pdb, "pdb").unwrap();
        write_dep_info(&app_dep, &app_exe);
        fs::write(&stale_exe, "old").unwrap();
        write_dep_info(&stale_dep, &stale_exe);
        for p in [&app_exe, &app_pdb, &app_dep, &stale_exe, &stale_dep] {
            filetime::set_file_mtime(p, days_ago(3)).unwrap();
        }

        let mut live_outputs = HashSet::default();
        live_outputs.insert(app_exe.clone());
        live_outputs.insert(app_pdb.clone());

        let mut removed = Removed::default();
        let day = Duration::from_secs(24 * 3600);
        collect_orphan_outputs(
            &tmp.join("target"),
            &build_dir,
            "x86_64-pc-windows-msvc",
            &live_outputs,
            day,
            &mut removed,
        )
        .unwrap();
        let result = (
            app_exe.exists(),
            app_pdb.exists(),
            app_dep.exists(),
            stale_exe.exists(),
            stale_dep.exists(),
            removed.count,
        );
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(result, (true, true, true, false, false, 1));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn orphan_outputs_skips_different_volume_copy_with_old_mtime() {
        let tmp = std::env::temp_dir().join(format!(
            "build-dir-gc-orphans-diff-vol-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let profile = tmp.join("target/debug");
        let build_dir = tmp.join("build-dir");
        let unit = build_dir.join("unit");
        fs::create_dir_all(&profile).unwrap();
        fs::create_dir_all(&unit).unwrap();
        fs::write(profile.join(".cargo-lock"), "").unwrap();
        fs::write(unit.join("app.exe"), "bin").unwrap();

        let app_exe = profile.join("app.exe");
        let app_pdb = profile.join("app.pdb");
        let app_dep = profile.join("app.d");
        fs::write(&app_exe, "bin").unwrap();
        fs::write(&app_pdb, "pdb").unwrap();
        write_dep_info(&app_dep, &app_exe);
        for p in [&app_exe, &app_pdb, &app_dep] {
            filetime::set_file_mtime(p, days_ago(3)).unwrap();
        }

        let mut removed = Removed::default();
        let day = Duration::from_secs(24 * 3600);
        collect_orphan_outputs_with(
            &tmp.join("target"),
            &build_dir,
            "x86_64-pc-windows-msvc",
            &HashSet::default(),
            day,
            &mut removed,
            |_, _| false,
        )
        .unwrap();
        let result = (
            app_exe.exists(),
            app_pdb.exists(),
            app_dep.exists(),
            removed.count,
        );
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(result, (true, true, true, 0));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn orphan_outputs_keeps_same_stem_user_files_and_empty_dep_info() {
        let tmp = std::env::temp_dir().join(format!(
            "build-dir-gc-orphans-same-stem-user-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let profile = tmp.join("target/debug");
        let build_dir = tmp.join("build-dir");
        let unit = build_dir.join("unit");
        fs::create_dir_all(&profile).unwrap();
        fs::create_dir_all(&unit).unwrap();
        fs::write(profile.join(".cargo-lock"), "").unwrap();

        let foo_exe = profile.join("foo.exe");
        let foo_dep = profile.join("foo.d");
        let foo_txt = profile.join("foo.txt");
        let foo_zip = profile.join("foo.zip");
        let bar_exe = profile.join("bar.exe");
        let bar_dep = profile.join("bar.d");
        fs::write(&foo_exe, "bin").unwrap();
        fs::hard_link(&foo_exe, unit.join("foo.exe")).unwrap();
        write_dep_info(&foo_dep, &foo_exe);
        fs::write(&foo_txt, "notes").unwrap();
        fs::write(&foo_zip, "archive").unwrap();
        fs::write(&bar_exe, "bin").unwrap();
        fs::write(&bar_dep, "").unwrap();
        for p in [&foo_exe, &foo_dep, &foo_txt, &foo_zip, &bar_exe, &bar_dep] {
            filetime::set_file_mtime(p, days_ago(3)).unwrap();
        }

        let mut removed = Removed::default();
        let day = Duration::from_secs(24 * 3600);
        collect_orphan_outputs(
            &tmp.join("target"),
            &build_dir,
            "x86_64-pc-windows-msvc",
            &HashSet::default(),
            day,
            &mut removed,
        )
        .unwrap();
        let result = (
            foo_exe.exists(),
            foo_dep.exists(),
            foo_txt.exists(),
            foo_zip.exists(),
            bar_exe.exists(),
            bar_dep.exists(),
            removed.count,
        );
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(result, (true, true, true, true, true, true, 0));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn orphan_outputs_skips_symlinked_or_junctioned_examples_dir() {
        let tmp = std::env::temp_dir().join(format!(
            "build-dir-gc-orphans-linked-examples-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let profile = tmp.join("target").join("debug");
        let build_dir = tmp.join("build-dir");
        let outside = tmp.join("outside");
        fs::create_dir_all(&profile).unwrap();
        fs::create_dir_all(&build_dir).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(profile.join(".cargo-lock"), "").unwrap();

        let report_exe = outside.join("report.exe");
        let report_dep = outside.join("report.d");
        fs::write(&report_exe, "important").unwrap();
        write_dep_info(&report_dep, &report_exe);
        for p in [&report_exe, &report_dep] {
            filetime::set_file_mtime(p, days_ago(3)).unwrap();
        }

        let examples = profile.join("examples");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &examples).unwrap();
        #[cfg(windows)]
        {
            let output = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&examples)
                .arg(&outside)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "mklink /J failed: stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }

        let mut removed = Removed::default();
        let day = Duration::from_secs(24 * 3600);
        collect_orphan_outputs(
            &tmp.join("target"),
            &build_dir,
            "x86_64-pc-windows-msvc",
            &HashSet::default(),
            day,
            &mut removed,
        )
        .unwrap();
        let result = (report_exe.exists(), report_dep.exists(), removed.count);
        #[cfg(windows)]
        let _ = fs::remove_dir(&examples);
        #[cfg(unix)]
        let _ = fs::remove_file(&examples);
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(result, (true, true, 0));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn orphan_outputs_skips_when_profile_subdir_or_build_dir_differs_volume() {
        let tmp = std::env::temp_dir().join(format!(
            "build-dir-gc-orphans-nested-vol-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let target_dir = tmp.join("target");
        let profile = target_dir.join("debug");
        let examples = profile.join("examples");
        let build_dir = tmp.join("build-dir");
        let nested_build = build_dir.join("debug/build");
        fs::create_dir_all(&examples).unwrap();
        fs::create_dir_all(&nested_build).unwrap();
        fs::write(profile.join(".cargo-lock"), "").unwrap();

        let root_old = profile.join("root_old.exe");
        let root_dep = profile.join("root_old.d");
        let ex_old = examples.join("ex_old.exe");
        let ex_dep = examples.join("ex_old.d");
        fs::write(&root_old, "bin").unwrap();
        write_dep_info(&root_dep, &root_old);
        fs::write(&ex_old, "bin").unwrap();
        write_dep_info(&ex_dep, &ex_old);
        for p in [&root_old, &root_dep, &ex_old, &ex_dep] {
            filetime::set_file_mtime(p, days_ago(3)).unwrap();
        }

        // Subdir `examples` on another volume -> skipped, while `debug` still collects.
        let mut removed = Removed::default();
        let day = Duration::from_secs(24 * 3600);
        collect_orphan_outputs_with(
            &target_dir,
            &build_dir,
            "x86_64-pc-windows-msvc",
            &HashSet::default(),
            day,
            &mut removed,
            |a, _| a != examples,
        )
        .unwrap();
        assert_eq!(
            (
                root_old.exists(),
                root_dep.exists(),
                ex_old.exists(),
                ex_dep.exists(),
                removed.count
            ),
            (false, false, true, true, 1)
        );

        // Nested `<build_dir>/debug/build` on another volume -> entire profile skipped.
        let keep_me = profile.join("keep_me.exe");
        let keep_dep = profile.join("keep_me.d");
        fs::write(&keep_me, "bin").unwrap();
        write_dep_info(&keep_dep, &keep_me);
        for p in [&keep_me, &keep_dep] {
            filetime::set_file_mtime(p, days_ago(3)).unwrap();
        }
        let mut removed2 = Removed::default();
        collect_orphan_outputs_with(
            &target_dir,
            &build_dir,
            "x86_64-pc-windows-msvc",
            &HashSet::default(),
            day,
            &mut removed2,
            |_, b| b != nested_build,
        )
        .unwrap();
        let result = (
            keep_me.exists(),
            keep_dep.exists(),
            ex_old.exists(),
            ex_dep.exists(),
            removed2.count,
        );
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(result, (true, true, true, true, 0));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn orphan_outputs_dll_auxiliary_siblings() {
        let tmp = std::env::temp_dir().join(format!(
            "build-dir-gc-orphans-dll-aux-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let profile = tmp.join("target/debug");
        let build_dir = tmp.join("build-dir");
        let unit = build_dir.join("unit");
        fs::create_dir_all(&profile).unwrap();
        fs::create_dir_all(&unit).unwrap();
        fs::write(profile.join(".cargo-lock"), "").unwrap();

        // MSVC DLL + .dll.lib + .dll.exp + .pdb + .d -> all removed.
        let foo_dll = profile.join("foo.dll");
        let foo_lib = profile.join("foo.dll.lib");
        let foo_exp = profile.join("foo.dll.exp");
        let foo_pdb = profile.join("foo.pdb");
        let foo_dep = profile.join("foo.d");
        for p in [&foo_dll, &foo_lib, &foo_exp, &foo_pdb] {
            fs::write(p, "data").unwrap();
        }
        write_dep_info(&foo_dep, &foo_dll);

        // GNU DLL + libbar.dll.a + .d -> all removed.
        let bar_dll = profile.join("bar.dll");
        let bar_imp = profile.join("libbar.dll.a");
        let bar_dep = profile.join("bar.d");
        fs::write(&bar_dll, "dll").unwrap();
        fs::write(&bar_imp, "imp").unwrap();
        write_dep_info(&bar_dep, &bar_dll);

        // MSVC DLL where .dll.lib is still hard-linked -> .d must stay.
        let baz_dll = profile.join("baz.dll");
        let baz_lib = profile.join("baz.dll.lib");
        let baz_exp = profile.join("baz.dll.exp");
        let baz_pdb = profile.join("baz.pdb");
        let baz_dep = profile.join("baz.d");
        for p in [&baz_dll, &baz_lib, &baz_exp, &baz_pdb] {
            fs::write(p, "data").unwrap();
        }
        fs::hard_link(&baz_lib, unit.join("baz.dll.lib")).unwrap();
        write_dep_info(&baz_dep, &baz_dll);

        for p in [
            &foo_dll, &foo_lib, &foo_exp, &foo_pdb, &foo_dep, &bar_dll, &bar_imp, &bar_dep,
            &baz_dll, &baz_lib, &baz_exp, &baz_pdb, &baz_dep,
        ] {
            filetime::set_file_mtime(p, days_ago(3)).unwrap();
        }

        let mut removed = Removed::default();
        let day = Duration::from_secs(24 * 3600);
        collect_orphan_outputs(
            &tmp.join("target"),
            &build_dir,
            "x86_64-pc-windows-msvc",
            &HashSet::default(),
            day,
            &mut removed,
        )
        .unwrap();
        let msvc_all = [
            foo_dll.exists(),
            foo_lib.exists(),
            foo_exp.exists(),
            foo_pdb.exists(),
            foo_dep.exists(),
        ];
        let gnu_all = [bar_dll.exists(), bar_imp.exists(), bar_dep.exists()];
        let msvc_linked = [
            baz_dll.exists(),
            baz_lib.exists(),
            baz_exp.exists(),
            baz_pdb.exists(),
            baz_dep.exists(),
        ];
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(msvc_all, [false, false, false, false, false]);
        assert_eq!(gnu_all, [false, false, false]);
        assert_eq!(msvc_linked, [false, true, false, false, true]);
        assert_eq!(removed.count, 9);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn orphan_outputs_skips_ambiguous_pdb_across_two_dep_infos() {
        let tmp = std::env::temp_dir().join(format!(
            "build-dir-gc-orphans-ambiguous-pdb-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let profile = tmp.join("target/debug");
        let build_dir = tmp.join("build-dir");
        fs::create_dir_all(&profile).unwrap();
        fs::create_dir_all(&build_dir).unwrap();
        fs::write(profile.join(".cargo-lock"), "").unwrap();

        let dep_hyphen = profile.join("my-app.d");
        let dep_under = profile.join("my_app.d");
        let pdb = profile.join("my_app.pdb");
        write_dep_info(&dep_hyphen, &profile.join("my-app.exe"));
        write_dep_info(&dep_under, &profile.join("my_app.exe"));
        fs::write(&pdb, "pdb").unwrap();
        for p in [&dep_hyphen, &dep_under, &pdb] {
            filetime::set_file_mtime(p, days_ago(3)).unwrap();
        }

        let mut removed = Removed::default();
        let day = Duration::from_secs(24 * 3600);
        collect_orphan_outputs(
            &tmp.join("target"),
            &build_dir,
            "x86_64-pc-windows-msvc",
            &HashSet::default(),
            day,
            &mut removed,
        )
        .unwrap();
        let result = (
            pdb.exists(),
            dep_hyphen.exists(),
            dep_under.exists(),
            removed.count,
        );
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(result, (true, true, true, 0));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn orphan_outputs_keeps_user_pdb_on_non_msvc_targets() {
        let day = Duration::from_secs(24 * 3600);
        for (idx, (host_triple, bin_name)) in [
            ("x86_64-unknown-linux-gnu", "foo"),
            ("x86_64-pc-windows-gnu", "foo.exe"),
        ]
        .into_iter()
        .enumerate()
        {
            let tmp = std::env::temp_dir().join(format!(
                "build-dir-gc-orphans-non-msvc-pdb-{idx}-{}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&tmp);
            let target_dir = tmp.join("target");
            let profile = target_dir.join("debug");
            let cross_msvc = target_dir.join("x86_64-pc-windows-msvc/debug");
            let build_dir = tmp.join("build-dir");
            fs::create_dir_all(&profile).unwrap();
            fs::create_dir_all(&cross_msvc).unwrap();
            fs::create_dir_all(&build_dir).unwrap();
            fs::write(profile.join(".cargo-lock"), "").unwrap();
            fs::write(cross_msvc.join(".cargo-lock"), "").unwrap();

            let bin = profile.join(bin_name);
            let dep = profile.join("foo.d");
            let user_pdb = profile.join("foo.pdb");
            fs::write(&bin, "bin").unwrap();
            write_dep_info(&dep, &bin);
            fs::write(&user_pdb, "user pdb").unwrap();

            // Cross-compiled MSVC target under a non-MSVC host still cleans `.pdb`.
            let cross_exe = cross_msvc.join("bar.exe");
            let cross_pdb = cross_msvc.join("bar.pdb");
            let cross_dep = cross_msvc.join("bar.d");
            fs::write(&cross_exe, "bin").unwrap();
            fs::write(&cross_pdb, "pdb").unwrap();
            write_dep_info(&cross_dep, &cross_exe);

            for p in [&bin, &dep, &user_pdb, &cross_exe, &cross_pdb, &cross_dep] {
                filetime::set_file_mtime(p, days_ago(3)).unwrap();
            }

            let mut removed = Removed::default();
            collect_orphan_outputs(
                &target_dir,
                &build_dir,
                host_triple,
                &HashSet::default(),
                day,
                &mut removed,
            )
            .unwrap();
            let result = (
                bin.exists(),
                dep.exists(),
                user_pdb.exists(),
                cross_exe.exists(),
                cross_pdb.exists(),
                cross_dep.exists(),
                removed.count,
            );
            let _ = fs::remove_dir_all(&tmp);
            assert_eq!(result, (false, false, true, false, false, false, 3));
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn orphan_outputs_skips_symlinked_or_junctioned_target_root() {
        let tmp = std::env::temp_dir().join(format!(
            "build-dir-gc-orphans-linked-target-root-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let outside = tmp.join("outside");
        let outside_debug = outside.join("debug");
        let build_dir = tmp.join("build-dir");
        fs::create_dir_all(&outside_debug).unwrap();
        fs::create_dir_all(&build_dir).unwrap();
        fs::write(outside_debug.join(".cargo-lock"), "").unwrap();

        let report_exe = outside_debug.join("report.exe");
        let report_dep = outside_debug.join("report.d");
        fs::write(&report_exe, "important").unwrap();
        write_dep_info(&report_dep, &report_exe);
        for p in [&report_exe, &report_dep] {
            filetime::set_file_mtime(p, days_ago(3)).unwrap();
        }

        let target_link = tmp.join("target");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &target_link).unwrap();
        #[cfg(windows)]
        {
            let output = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&target_link)
                .arg(&outside)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "mklink /J failed: stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }

        let mut removed = Removed::default();
        let day = Duration::from_secs(24 * 3600);
        collect_orphan_outputs(
            &target_link,
            &build_dir,
            "x86_64-pc-windows-msvc",
            &HashSet::default(),
            day,
            &mut removed,
        )
        .unwrap();
        let result = (report_exe.exists(), report_dep.exists(), removed.count);
        #[cfg(windows)]
        let _ = fs::remove_dir(&target_link);
        #[cfg(unix)]
        let _ = fs::remove_file(&target_link);
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(result, (true, true, 0));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn same_volume_same_tree_and_missing_path() {
        let tmp =
            std::env::temp_dir().join(format!("build-dir-gc-same-volume-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let a = tmp.join("a");
        let b = tmp.join("b");
        let missing = tmp.join("missing");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();

        assert!(same_volume(&a, &b));
        assert!(!same_volume(&a, &missing));
        assert!(!same_volume(&missing, &b));

        #[cfg(windows)]
        {
            let junction = tmp.join("junction");
            let output = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&junction)
                .arg(&b)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "mklink /J failed: stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(same_volume(&a, &junction));
            let _ = fs::remove_dir(&junction);
        }

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn tmp_entries_age_out() {
        let tmp = std::env::temp_dir().join(format!("build-dir-gc-tmp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("debug/build")).unwrap();
        for (name, time) in [("old", days_ago(3)), ("touched", days_ago(3))] {
            let dir = tmp.join("tmp").join(name).join("deep");
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("file"), "").unwrap();
            for p in [
                dir.join("file"),
                dir.clone(),
                dir.parent().unwrap().to_path_buf(),
            ] {
                filetime::set_file_mtime(&p, time).unwrap();
            }
        }
        // A test wrote deep inside it today, next to a stale test dir.
        let stale = tmp.join("tmp/touched/stale");
        fs::create_dir_all(&stale).unwrap();
        fs::write(stale.join("file"), "").unwrap();
        filetime::set_file_mtime(stale.join("file"), days_ago(3)).unwrap();
        filetime::set_file_mtime(&stale, days_ago(3)).unwrap();
        filetime::set_file_mtime(tmp.join("tmp/touched/deep/file"), FileTime::now()).unwrap();

        let mut removed = Removed::default();
        let settings = GcSettings {
            max_size: MaxSize::None,
            ..GcSettings::default()
        };
        collect(
            &tmp,
            &HashSet::default(),
            0,
            FileTime::now(),
            &settings,
            None,
            &mut removed,
        )
        .unwrap();
        let result = (
            tmp.join("tmp/old").exists(),
            tmp.join("tmp/touched/deep/file").exists(),
            stale.exists(),
        );
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(result, (false, true, false));
    }

    #[test]
    fn largest_recent_build() {
        let tmp = std::env::temp_dir().join(format!("build-dir-gc-sizes-{}", std::process::id()));
        fs::create_dir_all(&tmp).unwrap();
        let day = Duration::from_secs(24 * 60 * 60);
        // An entry older than the window no longer counts.
        fs::write(tmp.join(BUILD_SIZES_FILE), "1 999999\n").unwrap();
        assert_eq!(record_build_size(&tmp, 800, day).unwrap(), 800);
        assert_eq!(record_build_size(&tmp, 100, day).unwrap(), 800);
        assert_eq!(record_build_size(&tmp, 900, day).unwrap(), 900);
        let lines = fs::read_to_string(tmp.join(BUILD_SIZES_FILE)).unwrap();
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(lines.lines().count(), 3);
    }
}
