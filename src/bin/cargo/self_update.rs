//! Silent updates of the fork.
//!
//! After a command, at most once a day, a release build installed as
//! `$CARGO_HOME/bin/cargo` starts a detached copy of itself that looks up the
//! latest release on GitHub and, when it is newer, installs it the way
//! `install.sh` does: the archive is checked against `SHA256SUMS`, the new
//! binary must run, and it is renamed into place so running builds keep the
//! old one. Nothing is printed; the outcome of the last attempt is written to
//! `$CARGO_HOME/.fork-update.log`.
//!
//! Off with `CARGO_FORK_AUTO_UPDATE=0`, in CI (`CI` set), for builds that are
//! not a release (no `CARGO_FORK_RELEASE`) and for a cargo that is not the
//! installed one (e.g. `./target/debug/cargo`).
//!
//! `cargo self-update` runs the same update in the foreground, whenever asked
//! and whatever the settings above, and reports the outcome.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, bail};
use cargo::GlobalContext;
use cargo::util::{CargoResult, FileLock, Filesystem};

const REPO: &str = "https://github.com/huacnlee/cargo";
const SITE: &str = "https://huacnlee.github.io/cargo";
/// Set on the detached child: run the update instead of a command.
const CHILD_ENV: &str = "__CARGO_FORK_SELF_UPDATE";
const STAMP_FILE: &str = ".fork-update";
const LOG_FILE: &str = ".fork-update.log";
const LOCK_FILE: &str = ".cargo-update.lock";
const STAGED_PREFIX: &str = ".cargo-staged-";
const INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const RELEASE: Option<&str> = option_env!("CARGO_FORK_RELEASE");

/// Cross-process mutual exclusion for `update()` in one `CARGO_HOME`.
fn acquire_update_lock(home: &Path) -> CargoResult<Option<FileLock>> {
    Filesystem::new(home.to_path_buf()).try_open_rw_exclusive_create(LOCK_FILE)
}

/// Removes a staged binary on drop unless it has been renamed into place.
struct StagedFile {
    path: PathBuf,
    armed: bool,
}

impl StagedFile {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Runs the update when this process is the detached child. Returns whether
/// it was, in which case the caller exits.
#[allow(clippy::disallowed_methods)] // Runs before a `GlobalContext` exists.
pub fn run_if_child() -> bool {
    let Some(home) = env::var_os(CHILD_ENV).map(PathBuf::from) else {
        return false;
    };
    record_child_outcome(&home, update(&home));
    true
}

fn record_child_outcome(home: &Path, result: CargoResult<Outcome>) {
    match result {
        Ok(Outcome::AlreadyRunning) => {}
        Ok(outcome) => write_log(home, &outcome.to_string()),
        Err(e) => write_log(home, &format!("failed: {e:#}")),
    }
}

fn record_foreground_outcome(home: &Path, result: CargoResult<Outcome>) -> CargoResult<Outcome> {
    match result {
        Ok(Outcome::AlreadyRunning) => Ok(Outcome::AlreadyRunning),
        Ok(outcome) => {
            write_log(home, &outcome.to_string());
            // Counts as today's check.
            let _ = fs::write(home.join(STAMP_FILE), "");
            Ok(outcome)
        }
        Err(e) => {
            write_log(home, &format!("failed: {e:#}"));
            Err(e)
        }
    }
}

/// `cargo self-update`: updates now, in the foreground.
pub fn run_now(gctx: &GlobalContext) -> CargoResult<()> {
    let reinstall = format!(
        "install a release with `curl -fsSL {SITE}/install.sh | sh` \
         (Windows: `irm {SITE}/install.ps1 | iex`)"
    );
    if RELEASE.is_none() {
        bail!("this cargo is not a release build of huacnlee/cargo; {reinstall}");
    }
    let home = gctx.cargo_home().as_path_unlocked().to_path_buf();
    let exe = env::current_exe().context("finding this cargo's path")?;
    if !is_installed(&exe, &home) {
        let installed = home
            .join("bin")
            .join(format!("cargo{}", env::consts::EXE_SUFFIX));
        bail!(
            "only the installed cargo updates itself; run `{} self-update` \
             instead of {}, or {reinstall}",
            installed.display(),
            exe.display(),
        );
    }
    gctx.shell()
        .status("Checking", "the latest release of huacnlee/cargo")?;
    let outcome = record_foreground_outcome(&home, update(&home))?;
    match outcome {
        Outcome::AlreadyRunning => gctx
            .shell()
            .note("another huacnlee/cargo update is already running"),
        Outcome::UpToDate(current) => gctx
            .shell()
            .note(format!("huacnlee/cargo {current} is the latest release")),
        Outcome::Updated { from, to } => gctx
            .shell()
            .status("Updated", format!("huacnlee/cargo {from} -> {to}")),
    }
}

/// What an update did.
enum Outcome {
    AlreadyRunning,
    UpToDate(String),
    Updated { from: String, to: String },
}

impl std::fmt::Display for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Outcome::AlreadyRunning => f.write_str("already running"),
            Outcome::UpToDate(current) => write!(f, "up to date ({current})"),
            Outcome::Updated { from, to } => write!(f, "updated {from} -> {to}"),
        }
    }
}

fn write_log(home: &Path, message: &str) {
    let _ = fs::write(home.join(LOG_FILE), format!("{} {message}\n", unix_now()));
}

/// Starts the detached update check when it is due.
pub fn maybe_spawn(gctx: &GlobalContext) {
    let Some(_) = RELEASE else { return };
    let off = gctx
        .get_env_os("CARGO_FORK_AUTO_UPDATE")
        .is_some_and(|v| v == "0" || v == "false");
    if gctx.get_env_os("CI").is_some()
        || off
        || cargo::workspace::features::is_fork_defaults_opt_out()
    {
        return;
    }
    let home = gctx.cargo_home().as_path_unlocked().to_path_buf();
    let Ok(exe) = env::current_exe() else { return };
    if !is_installed(&exe, &home) {
        return;
    }
    let stamp = home.join(STAMP_FILE);
    let due = fs::metadata(&stamp)
        .and_then(|m| m.modified())
        .map_or(true, |t| t.elapsed().map_or(true, |age| age >= INTERVAL));
    if !due {
        return;
    }
    // Stamp first: a failing or slow check must not run on every command.
    if fs::write(&stamp, "").is_err() {
        return;
    }
    let mut cmd = Command::new(&exe);
    cmd.env(CHILD_ENV, &home)
        .current_dir(&home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    detach(&mut cmd);
    let _ = cmd.spawn();
}

/// Whether `exe` is `$CARGO_HOME/bin/cargo`, the binary the installer put
/// there. rustup's proxy runs the toolchain's cargo, never this path.
fn is_installed(exe: &Path, home: &Path) -> bool {
    let name = format!("cargo{}", env::consts::EXE_SUFFIX);
    let expected = home.join("bin").join(name);
    match (exe.canonicalize(), expected.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

#[cfg(unix)]
fn detach(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    // Its own process group: Ctrl-C in the terminal does not reach it.
    cmd.process_group(0);
}

#[cfg(windows)]
fn detach(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    // Windows passes every inheritable handle to a child, whatever its stdio
    // is set to. Our stdio is usually the caller's pipe or console, and a
    // child holding it keeps terminals and IDEs waiting for the update to
    // finish, so it must not be inherited. This process exits right after.
    for std in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: plain Win32 calls on this process's standard handles; an
        // invalid or null handle only makes them fail.
        unsafe {
            SetHandleInformation(GetStdHandle(std), HANDLE_FLAG_INHERIT, 0);
        }
    }
    cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
}

/// Keeps console programs started by the detached updater from opening a
/// console window: it has no console of its own to share.
fn no_window(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Removes the previous Windows backup only when the active binary is present,
/// so a missing `target` never loses its sole `cargo.old.exe` fallback.
fn cleanup_old_binary(bin: &Path, target: &Path) {
    if target.exists() {
        let _ = fs::remove_file(bin.join("cargo.old.exe"));
    }
}

/// Removes `.cargo-staged-<pid>` files left behind by a killed updater.
///
/// Leaves `install.ps1`'s `.cargo-staged-<pid>.exe` files, directories, and
/// non-numeric suffixes untouched.
fn cleanup_stale_staged(bin: &Path) {
    let Ok(entries) = fs::read_dir(bin) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Some(suffix) = name.strip_prefix(STAGED_PREFIX) else {
            continue;
        };
        if !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Sweeps stale backups and orphaned `.cargo-staged-<pid>` files from `bin`
/// and, when present, `bin/.cargo-fork`.
fn cleanup_install_dirs(bin: &Path) {
    let exe = format!("cargo{}", env::consts::EXE_SUFFIX);
    cleanup_old_binary(bin, &bin.join(&exe));
    cleanup_stale_staged(bin);
    let keep = bin.join(".cargo-fork");
    if keep.is_dir() {
        cleanup_old_binary(&keep, &keep.join(&exe));
        cleanup_stale_staged(&keep);
    }
}

fn update(home: &Path) -> CargoResult<Outcome> {
    let current = RELEASE.context("not a release build")?;
    let Some(_lock) = acquire_update_lock(home)? else {
        return Ok(Outcome::AlreadyRunning);
    };
    let bin = home.join("bin");
    let target = bin.join(format!("cargo{}", env::consts::EXE_SUFFIX));
    // Left by the previous update on Windows, where the running binary
    // can only be moved aside, or by a killed updater in `bin` / `.cargo-fork`.
    cleanup_install_dirs(&bin);

    let latest = latest_release()?;
    if !is_newer(&latest, current) {
        return Ok(Outcome::UpToDate(current.to_string()));
    }
    let triple = host_triple()?;
    let ext = if cfg!(windows) { "zip" } else { "tar.gz" };
    let asset = format!("cargo-{latest}-{triple}.{ext}");
    let base = format!("{REPO}/releases/download/v{latest}");

    let work = tempfile::Builder::new()
        .prefix(".cargo-update-")
        .tempdir_in(&bin)
        .context("creating a temporary directory")?;
    let archive = work.path().join(&asset);
    fs::write(&archive, download(&format!("{base}/{asset}"))?)?;
    let sums = String::from_utf8(download(&format!("{base}/SHA256SUMS"))?)?;
    let expected =
        expected_checksum(&sums, &asset).with_context(|| format!("no checksum for {asset}"))?;
    let actual = cargo_util::Sha256::new()
        .update_path(&archive)?
        .finish_hex();
    if !actual.eq_ignore_ascii_case(expected) {
        bail!("checksum mismatch for {asset}");
    }

    let unpacked = work.path().join("unpacked");
    fs::create_dir(&unpacked)?;
    extract(&archive, &unpacked)?;
    let new = unpacked.join(format!("cargo{}", env::consts::EXE_SUFFIX));
    let ok = no_window(&mut Command::new(&new))
        .arg("--version")
        .env_remove(CHILD_ENV)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        bail!("the downloaded cargo does not run");
    }
    install(&new, &target)?;
    // The copy `install.sh`'s guard puts back when rustup replaces this cargo.
    let keep = bin.join(".cargo-fork");
    if keep.is_dir() {
        let _ = install(
            &new,
            &keep.join(format!("cargo{}", env::consts::EXE_SUFFIX)),
        );
    }
    Ok(Outcome::Updated {
        from: current.to_string(),
        to: latest,
    })
}

/// The newest release, from where `releases/latest` redirects to.
fn latest_release() -> CargoResult<String> {
    let mut easy = curl::easy::Easy::new();
    easy.url(&format!("{REPO}/releases/latest"))?;
    easy.follow_location(true)?;
    easy.nobody(true)?;
    easy.useragent("huacnlee-cargo-updater")?;
    easy.timeout(Duration::from_secs(30))?;
    easy.perform()?;
    let url = easy
        .effective_url()?
        .context("no redirect for the latest release")?
        .to_string();
    let tag = url.rsplit('/').next().unwrap_or("");
    let version = tag.strip_prefix('v').unwrap_or(tag);
    if parse_release(version).is_none() {
        bail!("unexpected latest release {tag:?}");
    }
    Ok(version.to_string())
}

fn download(url: &str) -> CargoResult<Vec<u8>> {
    let mut data = Vec::new();
    let mut easy = curl::easy::Easy::new();
    easy.url(url)?;
    easy.follow_location(true)?;
    easy.fail_on_error(true)?;
    easy.useragent("huacnlee-cargo-updater")?;
    easy.timeout(Duration::from_secs(600))?;
    {
        let mut transfer = easy.transfer();
        transfer.write_function(|chunk| {
            data.extend_from_slice(chunk);
            Ok(chunk.len())
        })?;
        transfer
            .perform()
            .with_context(|| format!("downloading {url}"))?;
    }
    Ok(data)
}

/// `0.102.0-6` -> `([0, 102, 0], 6)`; a release without `-N` is `-0`.
fn parse_release(v: &str) -> Option<([u64; 3], u64)> {
    let (semver, n) = match v.split_once('-') {
        Some((s, n)) => (s, n.parse().ok()?),
        None => (v, 0),
    };
    let mut parts = semver.split('.').map(|p| p.parse::<u64>().ok());
    let version = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some((version, n))
}

fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_release(latest), parse_release(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

fn expected_checksum<'a>(sums: &'a str, asset: &str) -> Option<&'a str> {
    sums.lines().find_map(|line| {
        let (hash, name) = line.split_once(char::is_whitespace)?;
        let name = name.trim_start().trim_start_matches('*');
        (name == asset && hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
            .then_some(hash)
    })
}

fn host_triple() -> CargoResult<&'static str> {
    Ok(match (env::consts::OS, env::consts::ARCH) {
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("macos", "x86_64") => "x86_64-apple-darwin",
        ("linux", "x86_64") => "x86_64-unknown-linux-gnu",
        ("linux", "aarch64") => "aarch64-unknown-linux-gnu",
        ("windows", "x86_64") => "x86_64-pc-windows-msvc",
        (os, arch) => bail!("no release for {arch} {os}"),
    })
}

#[cfg(not(windows))]
fn extract(archive: &Path, into: &Path) -> CargoResult<()> {
    let file = fs::File::open(archive)?;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(file));
    for entry in tar.entries()? {
        let mut entry = entry?;
        // `unpack_in` refuses paths that leave `into`.
        if !entry.unpack_in(into)? {
            bail!("release archive contains an unsafe path");
        }
    }
    Ok(())
}

#[cfg(windows)]
const DEFAULT_SYSTEM_TAR: &str = r"C:\Windows\System32\tar.exe";

#[cfg(windows)]
fn resolve_system_tar(roots: &[Option<std::ffi::OsString>], default_path: &Path) -> PathBuf {
    for root in roots.iter().flatten() {
        if root.is_empty() {
            continue;
        }
        let candidate = PathBuf::from(root).join("System32").join("tar.exe");
        if candidate.is_file() {
            return candidate;
        }
    }
    if default_path.is_file() {
        return default_path.to_path_buf();
    }
    PathBuf::from("tar")
}

#[cfg(windows)]
#[allow(clippy::disallowed_methods)] // Runs without a `GlobalContext`.
fn extract(archive: &Path, into: &Path) -> CargoResult<()> {
    let tar_exe = resolve_system_tar(
        &[env::var_os("SystemRoot"), env::var_os("WINDIR")],
        Path::new(DEFAULT_SYSTEM_TAR),
    );
    extract_with_tar(archive, into, &tar_exe)
}

#[cfg(windows)]
fn extract_with_tar(archive: &Path, into: &Path, tar_exe: &Path) -> CargoResult<()> {
    // Windows 10 and later ship bsdtar in System32, which reads zip files. GNU
    // tar from Git/MSYS2 on PATH cannot read zip and treats drive letters (`D:`)
    // as remote hosts, so resolve System32 first and pass a relative name.
    let work = archive
        .parent()
        .context("archive has no parent directory")?;
    let name = archive.file_name().context("archive has no file name")?;
    let output = no_window(&mut Command::new(tar_exe))
        .current_dir(work)
        .arg("-xf")
        .arg(name)
        .arg("-C")
        .arg(into)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .with_context(|| format!("running {}", tar_exe.display()))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        let detail = detail.trim();
        bail!(
            "tar could not extract {} ({status}): {detail}",
            archive.display(),
            status = output.status,
        );
    }
    Ok(())
}

/// Renames `new` over `target`. Running cargo processes keep the old file.
fn install(new: &Path, target: &Path) -> CargoResult<()> {
    install_with(new, target, |src, dst| fs::rename(src, dst))
}

fn install_with<F>(new: &Path, target: &Path, rename_staged: F) -> CargoResult<()>
where
    F: FnOnce(&Path, &Path) -> std::io::Result<()>,
{
    let dir = target.parent().context("no install directory")?;
    let staged_path = dir.join(format!("{STAGED_PREFIX}{}", std::process::id()));
    let mut staged = StagedFile::new(staged_path.clone());
    fs::copy(new, &staged_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&staged_path, fs::Permissions::from_mode(0o755))?;
    }
    #[cfg(windows)]
    let (old, moved_old) = {
        // A running executable cannot be replaced, but it can be moved.
        let old = dir.join("cargo.old.exe");
        let moved_old = if target.exists() {
            let _ = fs::remove_file(&old);
            fs::rename(target, &old)?;
            true
        } else {
            false
        };
        (old, moved_old)
    };
    if let Err(err) = rename_staged(&staged_path, target) {
        #[cfg(windows)]
        if moved_old {
            if let Err(rollback_err) = fs::rename(&old, target) {
                return Err(anyhow::Error::from(err).context(format!(
                    "failed to restore {} from {} after install failure: {rollback_err}",
                    target.display(),
                    old.display()
                )));
            }
        }
        return Err(err.into());
    }
    staged.disarm();
    Ok(())
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn staged_files_in(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| {
                let name = e.ok()?.file_name().into_string().ok()?;
                name.starts_with(STAGED_PREFIX).then_some(name)
            })
            .collect()
    }

    #[test]
    fn release_order() {
        assert!(is_newer("0.102.0-6", "0.102.0-5"));
        assert!(is_newer("0.102.0-10", "0.102.0-9"));
        assert!(is_newer("0.103.0-1", "0.102.0-9"));
        assert!(!is_newer("0.102.0-5", "0.102.0-5"));
        assert!(!is_newer("0.102.0-4", "0.102.0-5"));
        assert!(!is_newer("garbage", "0.102.0-5"));
        assert!(!is_newer("0.102-1", "0.102.0-5"));
    }

    #[test]
    fn checksums() {
        let h = "a".repeat(64);
        let sums = format!(
            "{h}  cargo-1-x.tar.gz\n{}  *cargo-1-y.zip\n",
            "b".repeat(64)
        );
        assert_eq!(
            expected_checksum(&sums, "cargo-1-x.tar.gz"),
            Some(h.as_str())
        );
        assert_eq!(
            expected_checksum(&sums, "cargo-1-y.zip"),
            Some("b".repeat(64).as_str())
        );
        assert_eq!(expected_checksum(&sums, "cargo-1-z.zip"), None);
    }

    #[test]
    fn acquire_update_lock_concurrent_rounds_mutual_exclusion() {
        const THREADS: usize = 8;
        const ROUNDS: usize = 20;

        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let start = Barrier::new(THREADS);
        let held = Barrier::new(THREADS);
        let released = Barrier::new(THREADS);
        let round_winners: Vec<AtomicUsize> = (0..ROUNDS).map(|_| AtomicUsize::new(0)).collect();
        let errors = AtomicUsize::new(0);

        std::thread::scope(|s| {
            for _ in 0..THREADS {
                let start = &start;
                let held = &held;
                let released = &released;
                let round_winners = &round_winners;
                let errors = &errors;
                s.spawn(move || {
                    for winner_count in round_winners {
                        start.wait();
                        let guard = match acquire_update_lock(home) {
                            Ok(guard) => guard,
                            Err(_) => {
                                errors.fetch_add(1, Ordering::SeqCst);
                                None
                            }
                        };
                        if guard.is_some() {
                            winner_count.fetch_add(1, Ordering::SeqCst);
                        }
                        // Hold the lock until every contender has observed contention.
                        held.wait();
                        drop(guard);
                        // Ensure the winner has released the lock before the next round.
                        released.wait();
                    }
                });
            }
        });

        assert_eq!(errors.load(Ordering::SeqCst), 0);
        for (round, count) in round_winners.iter().enumerate() {
            assert_eq!(
                count.load(Ordering::SeqCst),
                1,
                "round {round}: expected exactly 1 lock winner across {THREADS} threads"
            );
        }

        let after = acquire_update_lock(home).unwrap();
        assert!(after.is_some(), "lock should be acquirable after release");
    }

    #[test]
    fn install_replaces_target_and_leaves_no_staged_files() {
        let tmp = tempfile::tempdir().unwrap();
        let new = tmp.path().join("downloaded-cargo");
        let target = tmp.path().join(format!("cargo{}", env::consts::EXE_SUFFIX));
        fs::write(&new, b"new-binary").unwrap();
        fs::write(&target, b"old-binary").unwrap();

        install(&new, &target).unwrap();

        assert_eq!(fs::read(&target).unwrap(), b"new-binary");
        assert!(
            staged_files_in(tmp.path()).is_empty(),
            "no staged files should remain after successful install"
        );
    }

    #[test]
    fn install_with_failure_rolls_back_target_and_cleans_staged_file() {
        let tmp = tempfile::tempdir().unwrap();
        let new = tmp.path().join("downloaded-cargo");
        let target = tmp.path().join(format!("cargo{}", env::consts::EXE_SUFFIX));
        fs::write(&new, b"new-binary").unwrap();
        fs::write(&target, b"old-binary").unwrap();

        let err = install_with(&new, &target, |_src, _dst| {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "injected rename failure",
            ))
        })
        .unwrap_err();
        assert!(err.to_string().contains("injected rename failure"));
        assert!(
            staged_files_in(tmp.path()).is_empty(),
            "failed install must remove staged file"
        );
        assert!(target.exists(), "failed install must preserve target");
        assert_eq!(
            fs::read(&target).unwrap(),
            b"old-binary",
            "target contents must be rolled back to the previous binary"
        );
        #[cfg(windows)]
        assert!(
            !tmp.path().join("cargo.old.exe").exists(),
            "cargo.old.exe should be renamed back to target on rollback"
        );
    }

    #[test]
    fn install_real_failure_cleans_up_staged_file() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join(format!("cargo{}", env::consts::EXE_SUFFIX));
        fs::write(&target, b"old-binary").unwrap();

        // Missing source binary: copy fails before rename.
        let missing = tmp.path().join("does-not-exist");
        assert!(install(&missing, &target).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"old-binary");
        assert!(staged_files_in(tmp.path()).is_empty());

        // Real OS rename failure after copy has already created the staged file.
        let new = tmp.path().join("downloaded-cargo");
        fs::write(&new, b"new-binary").unwrap();
        #[cfg(windows)]
        {
            // A non-empty directory at `cargo.old.exe` blocks moving `target` aside.
            let old_blocker = tmp.path().join("cargo.old.exe");
            fs::create_dir(&old_blocker).unwrap();
            fs::write(old_blocker.join("keep"), b"x").unwrap();

            assert!(install(&new, &target).is_err());
            assert_eq!(fs::read(&target).unwrap(), b"old-binary");
            assert!(
                staged_files_in(tmp.path()).is_empty(),
                "real install failure must remove staged file"
            );
        }
        #[cfg(not(windows))]
        {
            let dir_target = tmp.path().join("dir-target");
            fs::create_dir(&dir_target).unwrap();
            fs::write(dir_target.join("keep"), b"x").unwrap();

            assert!(install(&new, &dir_target).is_err());
            assert!(dir_target.join("keep").exists());
            assert!(
                staged_files_in(tmp.path()).is_empty(),
                "real install failure must remove staged file"
            );
        }
    }

    #[test]
    fn cleanup_stale_staged_only_removes_numeric_pid_files() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path();

        let should_remove = [".cargo-staged-123", ".cargo-staged-0"];
        let should_keep_files = [
            ".cargo-staged-999.exe",
            ".cargo-staged-",
            ".cargo-staged-abc",
            "cargo.exe",
            "cargo.old.exe",
        ];
        for name in should_remove.iter().chain(should_keep_files.iter()) {
            fs::write(bin.join(name), b"data").unwrap();
        }
        let staged_dir = bin.join(".cargo-staged-456");
        fs::create_dir(&staged_dir).unwrap();
        fs::write(staged_dir.join("nested"), b"data").unwrap();

        cleanup_stale_staged(bin);

        for name in should_remove {
            assert!(
                !bin.join(name).exists(),
                "stale staged file {name} should be removed"
            );
        }
        for name in should_keep_files {
            assert!(bin.join(name).exists(), "file {name} must not be removed");
        }
        assert!(
            staged_dir.is_dir() && staged_dir.join("nested").exists(),
            "directory .cargo-staged-456 must not be removed"
        );
    }

    #[test]
    fn cleanup_install_dirs_sweeps_bin_and_cargo_fork() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path();
        let exe = format!("cargo{}", env::consts::EXE_SUFFIX);
        let keep = bin.join(".cargo-fork");
        fs::create_dir(&keep).unwrap();

        fs::write(bin.join(&exe), b"active").unwrap();
        fs::write(bin.join("cargo.old.exe"), b"old-bin").unwrap();
        fs::write(bin.join(".cargo-staged-111"), b"stale-bin").unwrap();

        // In `.cargo-fork`: missing target preserves `cargo.old.exe`, while stale staged file is removed.
        fs::write(keep.join("cargo.old.exe"), b"old-fork").unwrap();
        fs::write(keep.join(".cargo-staged-222"), b"stale-fork").unwrap();
        fs::write(keep.join(".cargo-staged-333.exe"), b"ps1-staged").unwrap();

        cleanup_install_dirs(bin);

        assert!(!bin.join("cargo.old.exe").exists());
        assert!(!bin.join(".cargo-staged-111").exists());
        assert!(!keep.join(".cargo-staged-222").exists());
        assert!(keep.join(".cargo-staged-333.exe").exists());
        assert!(
            keep.join("cargo.old.exe").exists(),
            "backup in .cargo-fork must stay while target is missing"
        );

        // Once `.cargo-fork/cargo` exists, its old backup is cleaned too.
        fs::write(keep.join(&exe), b"fork-active").unwrap();
        cleanup_install_dirs(bin);
        assert!(!keep.join("cargo.old.exe").exists());
    }

    #[test]
    fn cleanup_old_binary_preserves_backup_when_target_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path();
        let old = bin.join("cargo.old.exe");
        let target = bin.join(format!("cargo{}", env::consts::EXE_SUFFIX));

        fs::write(&old, b"backup").unwrap();
        cleanup_old_binary(bin, &target);
        assert!(
            old.exists() && fs::read(&old).unwrap() == b"backup",
            "cargo.old.exe must be kept while target is missing"
        );

        fs::write(&target, b"active").unwrap();
        cleanup_old_binary(bin, &target);
        assert!(
            !old.exists(),
            "cargo.old.exe should be removed once target exists"
        );
        assert_eq!(fs::read(&target).unwrap(), b"active");
    }

    #[test]
    fn already_running_preserves_log_and_stamp() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let log_path = home.join(LOG_FILE);
        let stamp_path = home.join(STAMP_FILE);
        let initial_log = "1700000000 failed: network timeout\n";
        fs::write(&log_path, initial_log).unwrap();

        record_child_outcome(home, Ok(Outcome::AlreadyRunning));
        assert_eq!(fs::read_to_string(&log_path).unwrap(), initial_log);
        assert!(!stamp_path.exists());

        let fg = record_foreground_outcome(home, Ok(Outcome::AlreadyRunning)).unwrap();
        assert!(matches!(fg, Outcome::AlreadyRunning));
        assert_eq!(fs::read_to_string(&log_path).unwrap(), initial_log);
        assert!(!stamp_path.exists());

        // Child updates log on real outcomes, without writing STAMP_FILE (maybe_spawn already did).
        record_child_outcome(home, Ok(Outcome::UpToDate("0.103.0-1".to_string())));
        let child_log = fs::read_to_string(&log_path).unwrap();
        assert!(child_log.ends_with(" up to date (0.103.0-1)\n"));
        assert!(!stamp_path.exists());

        // Foreground writes both log and STAMP_FILE on real outcomes.
        let updated = record_foreground_outcome(
            home,
            Ok(Outcome::Updated {
                from: "0.103.0-1".to_string(),
                to: "0.103.0-2".to_string(),
            }),
        )
        .unwrap();
        assert!(matches!(updated, Outcome::Updated { .. }));
        let fg_log = fs::read_to_string(&log_path).unwrap();
        assert!(fg_log.ends_with(" updated 0.103.0-1 -> 0.103.0-2\n"));
        assert!(stamp_path.exists());
    }

    #[cfg(windows)]
    fn crc32(data: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFF_FFFF;
        for &byte in data {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    #[cfg(windows)]
    fn make_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        const UTF8_FLAG: u16 = 0x0800;
        const DOS_DATE_1980_01_01: u16 = 0x0021;

        let mut out = Vec::new();
        let mut central_dir = Vec::new();

        for &(name, data) in entries {
            let name_bytes = name.as_bytes();
            let name_len = u16::try_from(name_bytes.len()).expect("entry name fits in u16");
            let data_len = u32::try_from(data.len()).expect("entry data fits in u32");
            let local_offset = u32::try_from(out.len()).expect("zip offset fits in u32");
            let crc = crc32(data);

            // Local file header (STORE, method = 0).
            out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes()); // version needed
            out.extend_from_slice(&UTF8_FLAG.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // compression: STORE
            out.extend_from_slice(&0u16.to_le_bytes()); // mod time
            out.extend_from_slice(&DOS_DATE_1980_01_01.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&data_len.to_le_bytes()); // compressed size
            out.extend_from_slice(&data_len.to_le_bytes()); // uncompressed size
            out.extend_from_slice(&name_len.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // extra len
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);

            // Central directory file header.
            central_dir.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
            central_dir.extend_from_slice(&20u16.to_le_bytes()); // version made by
            central_dir.extend_from_slice(&20u16.to_le_bytes()); // version needed
            central_dir.extend_from_slice(&UTF8_FLAG.to_le_bytes());
            central_dir.extend_from_slice(&0u16.to_le_bytes()); // compression: STORE
            central_dir.extend_from_slice(&0u16.to_le_bytes()); // mod time
            central_dir.extend_from_slice(&DOS_DATE_1980_01_01.to_le_bytes());
            central_dir.extend_from_slice(&crc.to_le_bytes());
            central_dir.extend_from_slice(&data_len.to_le_bytes());
            central_dir.extend_from_slice(&data_len.to_le_bytes());
            central_dir.extend_from_slice(&name_len.to_le_bytes());
            central_dir.extend_from_slice(&0u16.to_le_bytes()); // extra len
            central_dir.extend_from_slice(&0u16.to_le_bytes()); // comment len
            central_dir.extend_from_slice(&0u16.to_le_bytes()); // disk number start
            central_dir.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
            central_dir.extend_from_slice(&0u32.to_le_bytes()); // external attrs
            central_dir.extend_from_slice(&local_offset.to_le_bytes());
            central_dir.extend_from_slice(name_bytes);
        }

        let cd_offset = u32::try_from(out.len()).expect("central dir offset fits in u32");
        let cd_size = u32::try_from(central_dir.len()).expect("central dir size fits in u32");
        let entry_count = u16::try_from(entries.len()).expect("entry count fits in u16");
        out.extend_from_slice(&central_dir);

        // End of central directory record.
        out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // disk number
        out.extend_from_slice(&0u16.to_le_bytes()); // cd start disk
        out.extend_from_slice(&entry_count.to_le_bytes());
        out.extend_from_slice(&entry_count.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // comment len

        out
    }

    #[cfg(windows)]
    #[test]
    fn windows_resolve_system_tar_fallback_matrix() {
        use std::ffi::OsString;

        let tmp = tempfile::tempdir().unwrap();

        let sys_root_valid = tmp.path().join("sys_root");
        let sys_root_tar = sys_root_valid.join("System32").join("tar.exe");
        fs::create_dir_all(sys_root_tar.parent().unwrap()).unwrap();
        fs::write(&sys_root_tar, b"fake-sysroot-tar").unwrap();

        let sys_root_dir_as_tar = tmp.path().join("sys_root_dir_as_tar");
        fs::create_dir_all(sys_root_dir_as_tar.join("System32").join("tar.exe")).unwrap();

        let windir_valid = tmp.path().join("windir");
        let windir_tar = windir_valid.join("System32").join("tar.exe");
        fs::create_dir_all(windir_tar.parent().unwrap()).unwrap();
        fs::write(&windir_tar, b"fake-windir-tar").unwrap();

        let default_tar = tmp
            .path()
            .join("default_windows")
            .join("System32")
            .join("tar.exe");
        fs::create_dir_all(default_tar.parent().unwrap()).unwrap();
        fs::write(&default_tar, b"fake-default-tar").unwrap();

        let missing_root = tmp.path().join("missing_root");
        let missing_windir = tmp.path().join("missing_windir");
        let missing_default = tmp
            .path()
            .join("missing_default")
            .join("System32")
            .join("tar.exe");

        let sys_root_cases: [(&str, Option<OsString>, bool); 5] = [
            ("none", None, false),
            ("empty", Some(OsString::new()), false),
            ("missing", Some(missing_root.into_os_string()), false),
            (
                "dir_not_file",
                Some(sys_root_dir_as_tar.into_os_string()),
                false,
            ),
            ("valid", Some(sys_root_valid.into_os_string()), true),
        ];
        let windir_cases: [(&str, Option<OsString>, bool); 4] = [
            ("none", None, false),
            ("empty", Some(OsString::new()), false),
            ("missing", Some(missing_windir.into_os_string()), false),
            ("valid", Some(windir_valid.into_os_string()), true),
        ];
        let default_cases: [(&str, &Path, bool); 2] = [
            ("missing", &missing_default, false),
            ("valid", &default_tar, true),
        ];

        for (sr_label, sr_val, sr_valid) in &sys_root_cases {
            for (wd_label, wd_val, wd_valid) in &windir_cases {
                for (def_label, def_path, def_valid) in &default_cases {
                    let resolved = resolve_system_tar(&[sr_val.clone(), wd_val.clone()], def_path);
                    let expected = if *sr_valid {
                        sys_root_tar.clone()
                    } else if *wd_valid {
                        windir_tar.clone()
                    } else if *def_valid {
                        default_tar.clone()
                    } else {
                        PathBuf::from("tar")
                    };
                    assert_eq!(
                        resolved, expected,
                        "mismatch for SystemRoot={sr_label}, WINDIR={wd_label}, default={def_label}"
                    );
                    if *sr_valid || *wd_valid || *def_valid {
                        assert!(
                            resolved.is_absolute() && resolved.is_file(),
                            "expected existing absolute path for SystemRoot={sr_label}, WINDIR={wd_label}, default={def_label}"
                        );
                    }
                }
            }
        }
    }

    #[cfg(windows)]
    #[test]
    #[allow(clippy::disallowed_methods)] // Unit tests have no `GlobalContext`.
    fn windows_host_resolves_system32_tar() {
        let tar_exe = resolve_system_tar(
            &[env::var_os("SystemRoot"), env::var_os("WINDIR")],
            Path::new(DEFAULT_SYSTEM_TAR),
        );
        assert!(
            tar_exe.is_absolute() && tar_exe.is_file(),
            "expected an absolute existing System32 tar.exe on Windows, got {}",
            tar_exe.display()
        );
        assert!(
            tar_exe
                .file_name()
                .is_some_and(|n| n.eq_ignore_ascii_case("tar.exe")),
            "expected tar.exe, got {}",
            tar_exe.display()
        );
    }

    #[cfg(windows)]
    #[test]
    #[allow(clippy::disallowed_methods)] // Unit tests have no `GlobalContext`.
    fn windows_extract_surfaces_tar_stderr() {
        let tar_exe = resolve_system_tar(
            &[env::var_os("SystemRoot"), env::var_os("WINDIR")],
            Path::new(DEFAULT_SYSTEM_TAR),
        );
        assert!(
            tar_exe.is_absolute() && tar_exe.is_file(),
            "expected an absolute existing System32 tar.exe, got {}",
            tar_exe.display()
        );

        let tmp = tempfile::tempdir().unwrap();
        let archive_dir = tmp.path().join("corrupt archive dir");
        fs::create_dir_all(&archive_dir).unwrap();
        let bad_zip = archive_dir.join("corrupt.zip");
        fs::write(&bad_zip, b"not a zip archive").unwrap();
        let into = tmp.path().join("out dir");
        fs::create_dir(&into).unwrap();

        for err in [
            extract_with_tar(&bad_zip, &into, &tar_exe).unwrap_err(),
            extract(&bad_zip, &into).unwrap_err(),
        ] {
            let msg = format!("{err:#}");
            let prefix = format!("tar could not extract {} (", bad_zip.display());
            assert!(msg.starts_with(&prefix), "unexpected error prefix: {msg}");
            let rest = &msg[prefix.len()..];
            let (status, detail) = rest
                .split_once("): ")
                .unwrap_or_else(|| panic!("missing status/stderr separator: {msg}"));
            assert!(!status.trim().is_empty(), "exit status was empty: {msg}");
            assert!(!detail.trim().is_empty(), "stderr detail was empty: {msg}");
        }
    }

    #[cfg(windows)]
    #[test]
    #[allow(clippy::disallowed_methods)] // Unit tests have no `GlobalContext`.
    fn windows_extract_real_entrypoint_handles_drive_spaces_and_multiple_files() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);

        let tar_exe = resolve_system_tar(
            &[env::var_os("SystemRoot"), env::var_os("WINDIR")],
            Path::new(DEFAULT_SYSTEM_TAR),
        );
        assert!(
            tar_exe.is_absolute() && tar_exe.is_file(),
            "expected an absolute existing System32 tar.exe, got {}",
            tar_exe.display()
        );

        let tmp = tempfile::tempdir().unwrap();
        let archive_dir = tmp.path().join("dir with spaces").join("nested level");
        fs::create_dir_all(&archive_dir).unwrap();
        let zip_path = archive_dir.join("cargo-0.103.0-x86_64-pc-windows-msvc.zip");

        let binary_payload: Vec<u8> = (0u8..=255).cycle().take(1024).collect();
        let files: &[(&str, &[u8])] = &[
            ("cargo.exe", &binary_payload),
            ("empty.txt", b""),
            ("nested/notes with spaces.txt", b"line 1\r\nline 2\n"),
        ];
        fs::write(&zip_path, make_zip(files)).unwrap();

        let zip_display = zip_path.display().to_string();
        assert!(
            zip_path.is_absolute() && zip_display.contains(':') && zip_display.contains(' '),
            "expected drive-letter path with spaces, got {zip_display}"
        );

        let into = tmp.path().join("extracted output dir");
        fs::create_dir(&into).unwrap();
        extract(&zip_path, &into).unwrap();

        for &(rel, expected) in files {
            let unpacked = into.join(rel);
            assert_eq!(
                fs::read(&unpacked).unwrap_or_else(|e| panic!("reading {rel}: {e}")),
                expected,
                "content mismatch for {rel}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    #[allow(clippy::disallowed_methods)] // Unit tests have no `GlobalContext`.
    fn windows_extract_with_tar_deep_drive_space_path_uses_relative_name() {
        let tar_exe = resolve_system_tar(
            &[env::var_os("SystemRoot"), env::var_os("WINDIR")],
            Path::new(DEFAULT_SYSTEM_TAR),
        );
        assert!(
            tar_exe.is_absolute() && tar_exe.is_file(),
            "expected an absolute existing System32 tar.exe, got {}",
            tar_exe.display()
        );

        let tmp = tempfile::tempdir().unwrap();
        let deep_dir = tmp
            .path()
            .join("level one")
            .join("level two")
            .join("level three");
        fs::create_dir_all(&deep_dir).unwrap();
        let zip_path = deep_dir.join("release archive.zip");
        let payload = b"hello from deep path\n";
        fs::write(&zip_path, make_zip(&[("hello.txt", payload)])).unwrap();

        let into = tmp.path().join("target dir");
        fs::create_dir(&into).unwrap();
        extract_with_tar(&zip_path, &into, &tar_exe).unwrap();
        assert_eq!(fs::read(into.join("hello.txt")).unwrap(), payload);
    }
}
