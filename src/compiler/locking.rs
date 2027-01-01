//! This module handles the locking logic during compilation.

use std::{
    fmt::{Display, Formatter},
    path::PathBuf,
    sync::RwLock,
};

use anyhow::bail;
use cargo_util::collections::HashMap;
use tracing::instrument;

use crate::util::flock;
use crate::{
    CargoResult,
    compiler::{BuildRunner, Unit},
    util::{FileLock, Filesystem},
};

use std::{
    collections::hash_map::Entry,
    ffi::{OsStr, OsString},
    fs::TryLockError,
    path::Path,
    sync::Mutex,
    time::Duration,
};

pub(super) const GC_LOCK_FILE: &str = ".cargo-gc-lock";
const UNIT_GC_LOCK_SUFFIX: &str = ".gc-lock";

/// Name of the sibling GC lock file for a unit directory `<hash>` inside
/// `build/<pkg>/`. Keeping the lock per-unit (outside the removable unit
/// directory) protects queued dirty units without blocking GC from reclaiming
/// other stale hashes of the same package.
pub(super) fn unit_gc_lock_name(unit_name: &OsStr) -> OsString {
    let mut name = OsString::from(".");
    name.push(unit_name);
    name.push(UNIT_GC_LOCK_SUFFIX);
    name
}

/// Full path of the per-unit GC lock file for `unit_dir` (`build/<pkg>/<hash>`).
pub(super) fn unit_gc_lock_path(pkg_dir: &Path, unit_dir: &Path) -> Option<PathBuf> {
    Some(pkg_dir.join(unit_gc_lock_name(unit_dir.file_name()?)))
}

/// Whether `name` is a GC lock file (package-level or per-unit) inside `build/<pkg>/`.
pub(super) fn is_gc_lock_file(name: &OsStr) -> bool {
    name == GC_LOCK_FILE
        || name
            .to_str()
            .is_some_and(|s| s.starts_with('.') && s.ends_with(UNIT_GC_LOCK_SUFFIX))
}

/// A struct to store the lock handles for build units during compilation.
pub struct LockManager {
    locks: RwLock<HashMap<LockKey, UnitLock>>,
    gc_locks: Mutex<HashMap<PathBuf, FileLock>>,
}

impl LockManager {
    pub fn new() -> Self {
        Self {
            locks: RwLock::new(HashMap::default()),
            gc_locks: Mutex::new(HashMap::default()),
        }
    }

    /// Takes a shared lock on a given [`Unit`]
    /// This prevents other Cargo instances from compiling (writing) to
    /// this build unit.
    ///
    /// This function returns a [`LockKey`] which can be used to
    /// upgrade/unlock the lock.
    #[instrument(skip_all, fields(key))]
    pub fn lock_shared(
        &self,
        build_runner: &BuildRunner<'_, '_>,
        unit: &Unit,
    ) -> CargoResult<LockKey> {
        let key = LockKey::from_unit(build_runner, unit);
        tracing::Span::current().record("key", key.0.to_str());

        if !crate::workspace::features::is_fork_defaults_opt_out() {
            // Dirty units release their write lock while queued. Keep GC away
            // from this specific unit until all jobs finish, using a sibling
            // lock outside the removable unit directory so other stale hashes
            // of the same package can still be collected concurrently.
            let unit_dir = key.0.parent().unwrap();
            let pkg_dir = unit_dir.parent().unwrap().to_path_buf();
            if let Some(gc_lock_path) = unit_gc_lock_path(&pkg_dir, unit_dir) {
                let lock_name = unit_gc_lock_name(unit_dir.file_name().unwrap());
                let mut gc_locks = self.gc_locks.lock().unwrap();
                if let Entry::Vacant(entry) = gc_locks.entry(gc_lock_path) {
                    let fs = Filesystem::new(pkg_dir);
                    let lock = open_current_lock(|| {
                        fs.open_ro_shared_create(
                            &lock_name,
                            build_runner.bcx.gctx,
                            "unit build directory",
                        )
                    })?;
                    entry.insert(lock);
                }
            }
        }

        let mut locks = self.locks.write().unwrap();
        if let Some(lock) = locks.get_mut(&key) {
            tracing::trace!("waiting for a shared lock on {key}");
            flock::lock_shared(lock.lock.file())?;
        } else {
            let fs = Filesystem::new(key.0.clone());
            let lock_msg = format!(
                "{} ({})",
                unit.pkg.name(),
                build_runner.files().unit_hash(unit)
            );
            let lock = fs.open_ro_shared_create(&key.0, build_runner.bcx.gctx, &lock_msg)?;
            locks.insert(
                key.clone(),
                UnitLock {
                    lock,
                    name: lock_msg,
                },
            );
        }

        Ok(key)
    }

    pub fn release_gc_lock(&self, key: &LockKey) {
        let Some(unit_dir) = key.0.parent() else {
            return;
        };
        let Some(pkg_dir) = unit_dir.parent() else {
            return;
        };
        if let Some(gc_lock_path) = unit_gc_lock_path(pkg_dir, unit_dir) {
            self.gc_locks.lock().unwrap().remove(&gc_lock_path);
        }
    }

    pub fn release_gc_locks(&self) {
        self.gc_locks.lock().unwrap().clear();
    }

    /// Takes an exclusive lock on `key`. `on_wait` is told what this waits
    /// for if another Cargo holds it.
    #[instrument(skip(self, on_wait))]
    pub fn lock(&self, key: &LockKey, on_wait: &dyn Fn(String)) -> CargoResult<()> {
        let locks = self.locks.read().unwrap();
        let Some(lock) = locks.get(&key) else {
            bail!("lock was not found in lock manager: {key}");
        };
        let file = lock.lock.file();
        match flock::try_lock_exclusive(file) {
            Ok(()) => return Ok(()),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
        tracing::trace!("waiting for an exclusive lock on {key}");
        on_wait(format!("waiting for file lock on {}", lock.name));
        flock::lock_exclusive(file)?;
        Ok(())
    }

    /// Takes an exclusive lock on `key` to build its unit, unless another
    /// Cargo builds it first.
    ///
    /// Returns `true` when this Cargo holds the exclusive lock and must build
    /// the unit, `false` when it holds a shared lock on a unit that
    /// `built_elsewhere` reports as already built.
    ///
    /// Every Cargo holds shared locks on the units it built or found fresh
    /// until it exits. Blocking on an exclusive lock while holding those
    /// shared locks deadlocks two Cargos that wait for each other's units.
    /// So this never blocks on an exclusive lock: when one is not available
    /// right away it waits for a shared lock instead, which only waits for a
    /// Cargo that is building the unit right now, and that never waits on
    /// another lock. Once the unit is built elsewhere it is reused. If it is
    /// still not built (only readers hold it), this retries with a backoff.
    ///
    /// That retry only ends when the readers exit, so it must never wait for
    /// readers of a unit they built to another fingerprint: they may wait
    /// for this Cargo in turn, and both then wait forever. Units in the
    /// build-dir shared between workspaces, and those worktrees share, get a
    /// directory per fingerprint for this (see `compute_metadata`), so other
    /// readers of a unit not built for this Cargo only hold it while they
    /// check it themselves. Worktrees do not run a workspace build script in
    /// one directory at once either (see `SharedUnits::claim`).
    ///
    /// What a unit reads is only known once it is built. So gaps are left
    /// where two Cargos have to build the same units at once and cannot use
    /// each other's:
    ///
    /// * two workspaces that run a registry or git package's build script for
    ///   the first time, with different values of the variables it watches,
    /// * two worktrees that build a workspace crate which reads a path in its
    ///   checkout (`CARGO_MANIFEST_DIR`) for the first time,
    /// * two worktrees that build a workspace crate which reads a file outside
    ///   its package, or a variable they set differently, or whose files are
    ///   edited during the build, and
    /// * a Cargo and one that a build script it runs starts in the same
    ///   checkout, if both have to run a workspace build script again.
    ///
    /// `on_wait` is told, once, what this waits for when it has to wait.
    #[instrument(skip(self, built_elsewhere, on_wait))]
    pub fn lock_or_reuse(
        &self,
        key: &LockKey,
        built_elsewhere: &dyn Fn() -> bool,
        on_wait: &dyn Fn(String),
    ) -> CargoResult<bool> {
        let locks = self.locks.read().unwrap();
        let Some(lock) = locks.get(key) else {
            bail!("lock was not found in lock manager: {key}");
        };
        let file = lock.lock.file();
        let mut told = false;
        let mut tell = |what: String| {
            if !std::mem::replace(&mut told, true) {
                on_wait(what);
            }
        };
        let mut backoff = Duration::from_millis(10);
        loop {
            match flock::try_lock_exclusive(file) {
                Ok(()) => {
                    tracing::trace!("building {key}");
                    return Ok(true);
                }
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(e)) => return Err(e.into()),
            }
            tracing::trace!("{key} is busy, waiting for a shared lock");
            match flock::try_lock_shared(file) {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => {
                    // Another Cargo is building it.
                    tell(format!("waiting for file lock on {}", lock.name));
                    flock::lock_shared(file)?;
                }
                Err(TryLockError::Error(e)) => return Err(e.into()),
            }
            if built_elsewhere() {
                tracing::trace!("reusing {key}");
                return Ok(false);
            }
            flock::unlock(file)?;
            tracing::trace!("{key} is locked but not built yet, retrying in {backoff:?}");
            tell(format!("waiting for other builds to release {}", lock.name));
            std::thread::sleep(backoff);
            backoff = (backoff * 2).min(Duration::from_secs(1));
        }
    }

    /// Upgrades an existing exclusive lock into a shared lock.
    #[instrument(skip(self))]
    pub fn downgrade_to_shared(&self, key: &LockKey) -> CargoResult<()> {
        let locks = self.locks.read().unwrap();
        let Some(lock) = locks.get(key) else {
            bail!("lock was not found in lock manager: {key}");
        };
        flock::downgrade_to_shared(lock.lock.file())?;
        Ok(())
    }

    #[instrument(skip(self))]
    pub fn unlock(&self, key: &LockKey) -> CargoResult<()> {
        let locks = self.locks.read().unwrap();
        if let Some(lock) = locks.get(key) {
            flock::unlock(lock.lock.file())?;
        };

        Ok(())
    }
}

/// The lock on a unit, and how messages name the unit.
struct UnitLock {
    lock: FileLock,
    name: String,
}

/// Takes the lock `open` returns until it is the lock of the file now at its
/// path. GC removes the lock file of an empty package, possibly while a builder
/// waits on it. A lock on that unlinked file guards nothing, so the builder
/// locks the new file instead.
fn open_current_lock(mut open: impl FnMut() -> CargoResult<FileLock>) -> CargoResult<FileLock> {
    loop {
        let lock = open()?;
        if is_current_lock(lock.file(), lock.path())? {
            return Ok(lock);
        }
        tracing::debug!("{} was replaced while locking it", lock.path().display());
    }
}

/// Whether GC left this lock in place between opening and locking it.
/// Only a known stale lock should make a caller retry.
#[cfg(unix)]
pub(super) fn is_current_lock(file: &std::fs::File, path: &Path) -> CargoResult<bool> {
    use std::os::unix::fs::MetadataExt;
    Ok(match (file.metadata(), std::fs::metadata(path)) {
        (Ok(locked), Ok(current)) => locked.dev() == current.dev() && locked.ino() == current.ino(),
        _ => false,
    })
}

#[cfg(windows)]
pub(super) fn is_current_lock(file: &std::fs::File, path: &Path) -> CargoResult<bool> {
    use anyhow::Context;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_STANDARD_INFO, FileStandardInfo, GetFileInformationByHandleEx,
    };

    // GC unlinks locks, never renames them. The old handle stays delete-pending
    // even if another Cargo has already created a new file at the same path.
    // Query the handle instead of opening every unit's lock a second time.
    let mut info = FILE_STANDARD_INFO::default();
    // SAFETY: The file stays open and the buffer matches FileStandardInfo.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileStandardInfo,
            std::ptr::from_mut(&mut info).cast(),
            size_of::<FILE_STANDARD_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("failed to check lock `{}`", path.display()));
    }
    Ok(!info.DeletePending)
}

#[cfg(not(any(unix, windows)))]
pub(super) fn is_current_lock(_file: &std::fs::File, _path: &Path) -> CargoResult<bool> {
    Ok(true)
}

#[derive(Debug, Clone, Hash, Eq, PartialEq)]
pub struct LockKey(PathBuf);

impl LockKey {
    fn from_unit(build_runner: &BuildRunner<'_, '_>, unit: &Unit) -> Self {
        Self(build_runner.files().build_unit_lock(unit))
    }
}

impl Display for LockKey {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0.display())
    }
}

#[cfg(all(test, any(unix, windows)))]
mod tests {
    use super::*;
    use crate::GlobalContext;

    #[test]
    fn lock_is_retaken_when_its_file_is_replaced() {
        let tmp = std::env::temp_dir().join(format!("locking-replaced-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let gctx = GlobalContext::default().unwrap();
        let fs = Filesystem::new(tmp.clone());
        let lock_path = tmp.join(GC_LOCK_FILE);
        let mut opened: Vec<()> = Vec::new();
        let lock = open_current_lock(|| {
            let lock = fs.open_ro_shared_create(GC_LOCK_FILE, &gctx, "test")?;
            opened.push(());
            assert!(opened.len() <= 3, "a live lock must not be retried");
            // GC drops an empty package while the builder waits for its lock.
            if opened.len() == 1 {
                std::fs::remove_file(&lock_path)?;
                std::fs::remove_dir(&tmp)?;
            } else if opened.len() == 2 {
                std::fs::remove_file(&lock_path)?;
            }
            Ok(lock)
        })
        .unwrap();
        assert_eq!(opened.len(), 3);
        assert!(is_current_lock(lock.file(), lock.path()).unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let current = std::fs::metadata(&lock_path).unwrap();
            let held = lock.file().metadata().unwrap();
            assert_eq!((held.dev(), held.ino()), (current.dev(), current.ino()));
        }
        #[cfg(windows)]
        assert!(
            fs.try_open_rw_exclusive_create(GC_LOCK_FILE)
                .unwrap()
                .is_none()
        );
        drop(lock);
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn lock_of_an_unlinked_file_is_not_current() {
        let tmp = std::env::temp_dir().join(format!("locking-unlinked-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let gctx = GlobalContext::default().unwrap();
        let fs = Filesystem::new(tmp.clone());
        let lock = fs
            .open_ro_shared_create(GC_LOCK_FILE, &gctx, "test")
            .unwrap();
        assert!(is_current_lock(lock.file(), lock.path()).unwrap());
        std::fs::remove_file(tmp.join(GC_LOCK_FILE)).unwrap();
        assert!(!is_current_lock(lock.file(), lock.path()).unwrap());
        std::fs::write(tmp.join(GC_LOCK_FILE), "").unwrap();
        assert!(!is_current_lock(lock.file(), lock.path()).unwrap());
        drop(lock);
        std::fs::remove_dir_all(tmp).unwrap();
    }
}
