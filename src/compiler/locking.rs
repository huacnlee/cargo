//! This module handles the locking logic during compilation.

use crate::util::flock;
use crate::{
    CargoResult,
    compiler::{BuildRunner, Unit},
    util::{FileLock, Filesystem},
};

use anyhow::bail;
use cargo_util::collections::HashMap;
use std::{
    fmt::{Display, Formatter},
    fs::TryLockError,
    path::PathBuf,
    sync::RwLock,
    time::Duration,
};
use tracing::instrument;

/// A struct to store the lock handles for build units during compilation.
pub struct LockManager {
    locks: RwLock<HashMap<LockKey, FileLock>>,
}

impl LockManager {
    pub fn new() -> Self {
        Self {
            locks: RwLock::new(HashMap::default()),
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

        let mut locks = self.locks.write().unwrap();
        if let Some(lock) = locks.get_mut(&key) {
            tracing::trace!("waiting for a shared lock on {key}");
            flock::lock_shared(lock.file())?;
        } else {
            let fs = Filesystem::new(key.0.clone());
            let lock_msg = format!(
                "{} ({})",
                unit.pkg.name(),
                build_runner.files().unit_hash(unit)
            );
            let lock = fs.open_ro_shared_create(&key.0, build_runner.bcx.gctx, &lock_msg)?;
            locks.insert(key.clone(), lock);
        }

        Ok(key)
    }

    #[instrument(skip(self))]
    pub fn lock(&self, key: &LockKey) -> CargoResult<()> {
        let locks = self.locks.read().unwrap();
        if let Some(lock) = locks.get(&key) {
            tracing::trace!("waiting for an exclusive lock on {key}");
            flock::lock_exclusive(lock.file())?;
        } else {
            bail!("lock was not found in lock manager: {key}");
        }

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
    #[instrument(skip(self, built_elsewhere))]
    pub fn lock_or_reuse(
        &self,
        key: &LockKey,
        built_elsewhere: &dyn Fn() -> bool,
    ) -> CargoResult<bool> {
        let locks = self.locks.read().unwrap();
        let Some(lock) = locks.get(key) else {
            bail!("lock was not found in lock manager: {key}");
        };
        let file = lock.file();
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
            flock::lock_shared(file)?;
            if built_elsewhere() {
                tracing::trace!("reusing {key}");
                return Ok(false);
            }
            flock::unlock(file)?;
            tracing::trace!("{key} is locked but not built yet, retrying in {backoff:?}");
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
        flock::downgrade_to_shared(lock.file())?;
        Ok(())
    }

    #[instrument(skip(self))]
    pub fn unlock(&self, key: &LockKey) -> CargoResult<()> {
        let locks = self.locks.read().unwrap();
        if let Some(lock) = locks.get(key) {
            flock::unlock(lock.file())?;
        };

        Ok(())
    }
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
