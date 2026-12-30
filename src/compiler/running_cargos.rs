//! Tells whether other Cargo processes are building on this machine.
//!
//! One Cargo limits its compilers with the jobserver, but does not see those
//! of another Cargo. The parallel front end only pays off on cores nothing
//! else compiles on, so it asks [`RunningCargo::is_alone`] first.

use std::fs::{File, TryLockError};
use std::path::PathBuf;
use std::sync::Mutex;

use cargo_util::paths;

use crate::util::GlobalContext;
use crate::util::flock;
use crate::workspace::features;

/// More Cargos than this at once find no slot, which tells them enough.
const SLOTS: usize = 16;

/// Every Cargo that builds holds the lock of one file in a directory of
/// `CARGO_HOME`, from before its first rustc until this is dropped. The system
/// frees the lock of a Cargo that dies.
pub struct RunningCargo {
    /// `None` when locks do not work there, or nothing asks.
    dir: Option<PathBuf>,
    slot: Mutex<Option<(usize, File)>>,
}

impl RunningCargo {
    pub fn new(gctx: &GlobalContext) -> RunningCargo {
        let dir = gctx
            .cargo_home()
            .join(".running-cargos")
            .into_path_unlocked();
        // Locks on Solaris belong to a process, which cannot see its own.
        let usable = !cfg!(target_os = "solaris")
            && !features::is_fork_defaults_opt_out()
            && paths::create_dir_all(&dir).is_ok()
            && !flock::is_on_nfs_mount(&dir);
        RunningCargo::with_dir(usable.then_some(dir))
    }

    fn with_dir(dir: Option<PathBuf>) -> RunningCargo {
        let this = RunningCargo {
            dir,
            slot: Mutex::new(None),
        };
        this.is_alone();
        this
    }

    /// Whether no other Cargo with the same `CARGO_HOME` is building. Also true
    /// when that is unknown.
    pub fn is_alone(&self) -> bool {
        let Some(dir) = &self.dir else {
            return true;
        };
        let mut slot = self.slot.lock().unwrap();
        let mut alone = true;
        for n in 0..SLOTS {
            if slot.as_ref().is_some_and(|(own, _)| *own == n) {
                continue;
            }
            let path = dir.join(n.to_string());
            // Reading is enough to lock a file another user made.
            let Ok(file) = File::open(&path).or_else(|_| File::create(&path)) else {
                break;
            };
            let take = slot.is_none();
            let result = if take {
                flock::try_lock_exclusive(&file)
            } else {
                // Shared, so that Cargos asking at once do not see each other.
                flock::try_lock_shared(&file)
            };
            match result {
                Ok(()) if take => *slot = Some((n, file)),
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => {
                    alone = false;
                    if !take {
                        break;
                    }
                }
                Err(TryLockError::Error(_)) => break,
            }
        }
        alone
    }
}

#[cfg(all(test, not(target_os = "solaris")))]
mod tests {
    use std::time::Duration;

    use super::{RunningCargo, SLOTS};

    /// Another test that is starting a process holds a copy of a dropped lock
    /// for a moment.
    fn gets_alone(cargo: &RunningCargo) -> bool {
        (0..500).any(|_| {
            let alone = cargo.is_alone();
            if !alone {
                std::thread::sleep(Duration::from_millis(10));
            }
            alone
        })
    }

    #[test]
    fn cargos_see_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let cargo = || RunningCargo::with_dir(Some(dir.path().to_path_buf()));

        let a = cargo();
        assert!(a.is_alone());
        let b = cargo();
        assert!(!a.is_alone());
        assert!(!b.is_alone());
        drop(a);
        assert!(gets_alone(&b));

        // One that found no slot takes the first that gets free.
        let mut others = (1..SLOTS).map(|_| cargo()).collect::<Vec<_>>();
        let late = cargo();
        assert!(!late.is_alone());
        others.clear();
        drop(b);
        assert!(gets_alone(&late));
        let _c = cargo();
        assert!(!late.is_alone());
    }

    #[test]
    fn without_locks_a_cargo_is_alone() {
        assert!(RunningCargo::with_dir(None).is_alone());
    }
}
