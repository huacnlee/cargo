//! Admission for compiler processes across independent Cargo jobservers.
//!
//! Only dirty rustc/rustdoc jobs reach here, after the unit and output locks
//! and the reuse check. Never wait for a unit lock while holding a permit.
//! Running a build script is different from compiling it: the script may
//! itself run Cargo, so it must not hold a permit its child needs.

use std::fs::{self, File, TryLockError};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context as _, ensure};
use cargo_util::paths;

use super::{BuildRunner, CompileMode, JobState, Unit};
use crate::util::{CargoResult, GlobalContext, flock, short_hash};
use crate::workspace::{features, gc::parse_human_size};

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;

#[derive(Clone)]
pub(super) struct Budget {
    dir: PathBuf,
    limit: u64,
}

impl Budget {
    pub(super) fn new(gctx: &GlobalContext) -> CargoResult<Option<Self>> {
        if features::is_fork_defaults_opt_out() {
            return Ok(None);
        }
        let limit = match gctx.build_config()?.memory_budget.as_deref() {
            Some("none") => return Ok(None),
            None | Some("auto") => {
                let Some(total) = host::total() else {
                    return Ok(None);
                };
                // Leave space for the OS, editors, agents and test processes.
                total / 8 * 5
            }
            Some(size) => parse_human_size(size).context("invalid `build.memory-budget`")?,
        };
        ensure!(
            limit > 0,
            "`build.memory-budget` must be positive or `none`"
        );

        // A separate CARGO_HOME for qualification must not create a second
        // budget. The build-dir collector skips dot directories.
        let home = home::home_dir().context("cannot locate home for the compiler memory budget")?;
        let dir = home.join(".cargo/targets/.memory");
        Ok(Some(Self { dir, limit }))
    }

    fn acquire(&self, bytes: u64, on_wait: impl FnOnce()) -> CargoResult<File> {
        paths::create_dir_all(&self.dir)?;
        let gate = open(&self.dir.join("gate"))?;
        let start = Instant::now();
        let mut delay = Duration::from_millis(1);
        let mut notify = Some(on_wait);
        let mut have_gate = false;
        // Only the first waiter scans. Holding the gate while the pool drains
        // prevents a stream of small jobs from starving a large one. Release
        // never needs the gate, even on process death.
        loop {
            if !have_gate {
                match flock::try_lock_exclusive(&gate) {
                    Ok(()) => have_gate = true,
                    Err(TryLockError::WouldBlock) => {}
                    Err(TryLockError::Error(e)) => return Err(e.into()),
                }
            }
            if have_gate && let Some(slot) = self.try_reserve(bytes, host::under_pressure)? {
                return Ok(slot);
            }
            // Brief contention, including simultaneous starts in one build,
            // should not print a Blocking line for every crate.
            if start.elapsed() >= Duration::from_secs(1)
                && let Some(notify) = notify.take()
            {
                notify();
                if !have_gate {
                    flock::lock_exclusive(&gate)?;
                    have_gate = true;
                    continue;
                }
            }
            thread::sleep(delay);
            delay = (delay * 2).min(Duration::from_millis(100));
        }
    }

    /// With the gate held, an unlocked slot is free regardless of its contents.
    /// Reuse slots in place so a build of many small crates barely writes.
    fn try_reserve(&self, bytes: u64, pressure: fn() -> bool) -> CargoResult<Option<File>> {
        let mut used = 0u64;
        let mut limit = self.limit;
        let mut free = None;
        let mut index = 0;
        loop {
            let path = self.dir.join(index.to_string());
            let mut slot = match File::options().read(true).write(true).open(&path) {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    free.get_or_insert(path);
                    break;
                }
                Err(e) => return Err(e.into()),
            };
            match flock::try_lock_exclusive(&slot) {
                Ok(()) => {
                    free.get_or_insert(path);
                }
                Err(TryLockError::WouldBlock) => {
                    // The active worker holds a shared lock. Its numbers
                    // cannot change until the next admission takes the gate.
                    let mut buf = [0; 8];
                    slot.read_exact(&mut buf)?;
                    used = used.saturating_add(u64::from_le_bytes(buf));
                    slot.read_exact(&mut buf)?;
                    limit = limit.min(u64::from_le_bytes(buf));
                }
                Err(TryLockError::Error(e)) => return Err(e.into()),
            }
            index += 1;
        }

        // Even an oversized unit must make progress, alone. If two builds
        // configure different limits, respect both while they overlap.
        if used != 0 && (bytes > limit.saturating_sub(used) || pressure()) {
            return Ok(None);
        }
        let path = free.context("no compiler memory slot")?;
        let mut slot = open(&path)?;
        let record = [bytes.to_le_bytes(), self.limit.to_le_bytes()].concat();
        let mut previous = [0; 16];
        if slot.read(&mut previous)? != previous.len() || previous != record.as_slice() {
            slot.rewind()?;
            slot.write_all(&record)?;
        }
        flock::lock_shared(&slot)?;
        tracing::debug!(used, bytes, limit, "reserved compiler memory");
        Ok(Some(slot))
    }
}

fn open(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

pub(super) struct Request {
    budget: Budget,
    estimate: u64,
    history: PathBuf,
    name: String,
}

impl Request {
    pub(super) fn new(runner: &BuildRunner<'_, '_>, unit: &Unit) -> Option<Self> {
        let budget = runner.memory.clone()?;
        // The shared-unit pass already collected these paths. No second
        // directory walk, and no checkout-specific paths in the history key.
        let files = runner
            .shared_units
            .as_ref()
            .and_then(|s| s.content(unit))
            .map_or(0, |c| {
                c.files
                    .iter()
                    .filter(|p| p.extension().is_some_and(|ext| ext == "rs"))
                    .count()
            });
        let estimate = cold_estimate(unit.mode, unit.is_local(), files as u64);
        let key = short_hash(&(
            unit.pkg.name(),
            unit.target.name(),
            unit.target.kind(),
            unit.mode,
            unit.kind,
            unit.profile.name,
            unit.profile.opt_level,
        ));
        let history = runner
            .files()
            .unit_build_root(unit)
            .join(".memory-peaks")
            .join(key);
        Some(Self {
            budget,
            estimate,
            history,
            name: unit.pkg.name().to_string(),
        })
    }

    pub(super) fn acquire(self, state: &JobState<'_, '_>) -> CargoResult<Permit> {
        let previous = fs::read_to_string(&self.history)
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let bytes = self.estimate.max(previous);
        let slot = self
            .budget
            .acquire(bytes, || {
                state.blocking(format!(
                    "waiting for compiler memory for {} ({} MiB requested, {} MiB budget)",
                    self.name,
                    bytes.div_ceil(MIB),
                    self.budget.limit.div_ceil(MIB)
                ));
            })
            .with_context(|| {
                format!(
                    "reserving compiler memory in `{}`",
                    self.budget.dir.display()
                )
            })?;
        Ok(Permit {
            slot,
            bytes,
            history: self.history,
        })
    }
}

// Conservative starting estimates for path crates, scaled by Rust source
// count. A test harness compiles test-only code and links it in the same job.
fn cold_estimate(mode: CompileMode, local: bool, files: u64) -> u64 {
    if !local {
        return GIB;
    }
    let scale = match mode {
        CompileMode::Test => 4,
        CompileMode::Build => 2,
        _ => 1,
    };
    scale * (GIB + files * 4 * MIB)
}

pub(super) struct Permit {
    slot: File,
    bytes: u64,
    history: PathBuf,
}

impl Permit {
    pub(super) fn finish(self, peak: Option<u64>) {
        drop(self.slot);
        let Some(peak) = peak else { return };
        // Keep headroom for edits and avoid writing history for the many
        // small crates whose default reservation already covers the peak.
        let next = peak.saturating_add(peak / 4);
        if next > self.bytes {
            let Some(parent) = self.history.parent() else {
                return;
            };
            let result = paths::create_dir_all(parent)
                .and_then(|()| paths::write_atomic(&self.history, next.to_string()));
            if let Err(e) = result {
                tracing::debug!("failed to record compiler memory peak: {e:#}");
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod host {
    use std::ffi::CStr;

    fn sysctl(name: &CStr, buf: &mut [u8]) -> bool {
        let mut len = buf.len();
        // SAFETY: name is NUL terminated and len describes the writable
        // buffer. A null new value makes this a read-only query.
        let status = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                buf.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        status == 0 && len == buf.len()
    }

    pub(super) fn total() -> Option<u64> {
        let mut buf = [0; 8];
        sysctl(c"hw.memsize", &mut buf).then(|| u64::from_ne_bytes(buf))
    }

    pub(super) fn under_pressure() -> bool {
        let mut buf = [0; 4];
        // The kernel reports normal (1), warning (2) or critical (4).
        sysctl(c"kern.memorystatus_vm_pressure_level", &mut buf) && u32::from_ne_bytes(buf) > 1
    }
}

#[cfg(target_os = "linux")]
mod host {
    use std::fs;

    fn meminfo(key: &str) -> Option<u64> {
        let info = fs::read_to_string("/proc/meminfo").ok()?;
        let line = info.lines().find_map(|line| line.strip_prefix(key))?;
        line.split_whitespace()
            .next()?
            .parse::<u64>()
            .ok()?
            .checked_mul(1024)
    }

    pub(super) fn total() -> Option<u64> {
        let physical = meminfo("MemTotal:")?;
        let limit = fs::read_to_string("/sys/fs/cgroup/memory.max")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok());
        Some(limit.map_or(physical, |limit| limit.min(physical)))
    }

    pub(super) fn under_pressure() -> bool {
        matches!((meminfo("MemAvailable:"), meminfo("MemTotal:")), (Some(free), Some(total)) if free < total / 10)
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod host {
    pub(super) fn total() -> Option<u64> {
        None
    }

    pub(super) fn under_pressure() -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shares_capacity_and_reuses_holes_without_losing_later_jobs() {
        let tmp = tempfile::tempdir().unwrap();
        let pool = Budget {
            dir: tmp.path().to_owned(),
            limit: 10,
        };
        let reserve = |bytes| pool.try_reserve(bytes, || false).unwrap();
        let first = reserve(3).unwrap();
        let _second = reserve(7).unwrap();
        assert!(reserve(1).is_none());
        drop(first);
        assert!(reserve(4).is_none());
        assert!(reserve(3).is_some());
    }

    #[test]
    fn smaller_limit_applies_while_active_and_stale_records_do_not_count() {
        let tmp = tempfile::tempdir().unwrap();
        let mut pool = Budget {
            dir: tmp.path().to_owned(),
            limit: 5,
        };
        let first = pool.try_reserve(4, || false).unwrap().unwrap();
        pool.limit = 10;
        assert!(pool.try_reserve(2, || false).unwrap().is_none());
        drop(first);
        assert!(pool.try_reserve(10, || false).unwrap().is_some());
    }

    #[test]
    fn pressure_and_oversized_requests_still_allow_one_compiler() {
        let tmp = tempfile::tempdir().unwrap();
        let pool = Budget {
            dir: tmp.path().to_owned(),
            limit: 10,
        };
        let first = pool.try_reserve(1, || true).unwrap().unwrap();
        assert!(pool.try_reserve(1, || true).unwrap().is_none());
        assert!(pool.try_reserve(11, || false).unwrap().is_none());
        drop(first);
        let _oversized = pool.try_reserve(11, || true).unwrap().unwrap();
        assert!(pool.try_reserve(1, || false).unwrap().is_none());
    }

    #[test]
    fn large_library_test_cannot_overlap_another_on_a_32_gib_host() {
        let budget = 20 * GIB;
        let test = cold_estimate(CompileMode::Test, true, 1200);
        assert!(test > budget);
        assert!(cold_estimate(CompileMode::Check { test: false }, true, 1200) < budget / 2);
    }
}
