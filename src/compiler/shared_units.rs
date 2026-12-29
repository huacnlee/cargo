//! Build units of path packages shared across checkouts of a repository.
//!
//! The build-dir of a project lives in `{cargo-cache-home}/targets/` and is
//! shared by all checkouts (worktrees) of its repository. Build units of path
//! packages would normally mix the checkout's root into their hash, because
//! the default mtime-based freshness check cannot tell two checkouts with the
//! same relative paths apart. Like Go's build cache, this module instead keys
//! them by the content of the package's files, so a second worktree of the
//! same commit reuses the units the first one built.
//!
//! * [`SharedUnits::new`] hashes the files of every eligible package once per
//!   build (`PathSource::list_files`, which follows `.gitignore`, `include`
//!   and `exclude`). Each target is keyed by the files it may read (see
//!   [`belongs_to`]). The hash goes into the unit's `unit_id` (its directory)
//!   but not into `-C metadata`, so incremental compilation keeps working
//!   across edits; incremental caches live in the profile's `incremental/`
//!   directory instead of the unit's.
//! * After rustc finishes, [`Record::write`] stores which checkout built the
//!   unit in `<unit>/.cargo-checkout`. It marks the unit `unverified` if one
//!   of the files it is keyed by changed after they were hashed, or `bound`
//!   if the crate read an environment variable that names a path in the
//!   checkout, like `CARGO_MANIFEST_DIR`.
//! * When checking freshness, the files a unit is keyed by need no mtime
//!   check: the hash already proves they are the ones it was built from. So
//!   a second worktree, or switching back to a branch, reuses the unit. Files
//!   outside of them are checked by mtime as usual. Other checkouts rebuild a
//!   unit marked `bound` or `unverified`; the one that built an `unverified`
//!   unit checks all its files by mtime.
//!
//! * A build script run depends on more than the package's files: what it
//!   prints tells on what. [`ScriptRecord::write`] records the files and
//!   environment variables its `rerun-if-*` name with a hash of their
//!   content, or that the run belongs to this checkout (see there for when).
//! * Such a record is the unit's [`Variant`]. [`SharedUnits::variant_id`]
//!   follows it when computing the `unit_id`: the first variant of a unit
//!   has the plain hash, and a checkout that does not match it mixes its own
//!   content, or itself, into the hash. So the variants live side by side,
//!   with those of every unit that depends on them, and checkouts that differ
//!   do not rebuild each other's. The same goes for `bound` crates.
//! * Until a script has run, nothing tells whether another checkout can use
//!   its run. So the first Cargo to plan a run claims it, and a checkout that
//!   plans it while that Cargo is still running gets a variant of its own (see
//!   [`SharedUnits::claim`]). If both ran it in one directory, each would find
//!   the crates the other built older than the script run they depend on, and
//!   wait for the other to exit to build them again.
//!
//! Clippy (`cargo clippy` runs it as the workspace wrapper) reads more than
//! rustc: its arguments and where to find its configuration from environment
//! variables, the `Cargo.toml` of the workspace, and its configuration. All of
//! that is known before it runs, so it goes into the hash of the units it
//! checks, see [`clippy_env`] and [`hash_clippy_files`].
//!
//! Units of `rustdoc` keep the checkout in their hash: their output may
//! depend on the checkout in ways Cargo does not see.
//! `CARGO_SHARE_WORKSPACE_UNITS=0` turns this off.

use std::collections::hash_map::Entry;
use std::ffi::OsString;
use std::fs::{self, TryLockError};
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Context as _;
use cargo_util::paths;
use filetime::FileTime;
use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::compiler::fingerprint::{self, LocalFingerprint};
use crate::compiler::locking::is_current_lock;
use crate::compiler::{BuildContext, CompileMode, Unit, UnitHash};
use crate::util::GlobalContext;
use crate::util::flock;
use crate::util::{CargoResult, StableHasher, short_hash};
use crate::workspace::{Package, PackageId, Target};
use cargo_util::collections::{HashMap, HashSet};

/// Records which checkout built a unit, see [`Record::write`].
const MARKER: &str = ".cargo-checkout";
/// Second line of [`MARKER`] for a unit that read a path in the checkout:
/// other checkouts must not reuse it.
const BOUND: &str = "bound";
/// Second line of [`MARKER`] for a unit whose package files changed while it
/// was built: it may not match its hash.
const UNVERIFIED: &str = "unverified";
/// Directory of the build-dir with the [`Variant`] each unit that has one was
/// built as, by `unit_id`. Not in the unit's directory, so that a unit's
/// other variants keep their ids when it is collected.
pub const VARIANTS_DIR: &str = ".cargo-variants";

/// What a unit was built from besides the files it is keyed by.
#[derive(Serialize, Deserialize)]
struct Variant {
    checkout: String,
    /// `None` if only `checkout` may use the unit.
    inputs: Option<Inputs>,
}

/// What a build script's `rerun-if-*` name, and the hash of its content.
#[derive(Serialize, Deserialize)]
struct Inputs {
    /// Relative to the package.
    files: Vec<PathBuf>,
    env: Vec<String>,
    hash: u64,
}

impl Variant {
    fn read(path: &Path) -> Option<Variant> {
        serde_json::from_slice(&fs::read(path).ok()?).ok()
    }

    fn write(&self, path: &Path) -> CargoResult<()> {
        paths::create_dir_all(path.parent().expect("a variant is in a directory"))?;
        // Other Cargos read it without a lock.
        paths::write_atomic(path, serde_json::to_vec(self)?)
    }
}

/// Environment variables Cargo sets to a path inside the checkout.
fn names_checkout_path(key: &str) -> bool {
    matches!(
        key,
        "CARGO_MANIFEST_DIR" | "CARGO_MANIFEST_PATH" | "CARGO_RUSTC_CURRENT_DIR"
    ) || key.starts_with("CARGO_BIN_EXE_")
}

/// The profile's directory of `--out-dir` links (see
/// `CompilationFiles::out_dir_link`).
pub const OUT_LINKS_DIR: &str = ".out";

/// Points the `--out-dir` link `link` at `dir` (a symlink on Unix, or a
/// directory junction on Windows), replacing it in place.
pub fn point_out_dir(link: &Path, dir: &Path) -> CargoResult<()> {
    #[cfg(unix)]
    {
        if std::fs::read_link(link).is_ok_and(|t| t == dir) {
            return Ok(());
        }
        let parent = link.parent().expect("out-dir link has a parent");
        paths::create_dir_all(parent)?;
        let tmp = link.with_extension(format!("tmp{}", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        std::os::unix::fs::symlink(dir, &tmp)
            .and_then(|()| std::fs::rename(&tmp, link))
            .with_context(|| {
                format!("failed to link `{}` to `{}`", link.display(), dir.display())
            })?;
    }
    #[cfg(windows)]
    {
        let target = std::path::absolute(dir)
            .with_context(|| format!("failed to resolve `{}`", dir.display()))?;
        if fs::read_link(link).is_ok_and(|cur| same_windows_link_target(&cur, &target)) {
            return Ok(());
        }
        let parent = link.parent().expect("out-dir link has a parent");
        paths::create_dir_all(parent)?;
        set_windows_junction(link, &target).with_context(|| {
            format!("failed to link `{}` to `{}`", link.display(), dir.display())
        })?;
    }
    #[cfg(not(any(unix, windows)))]
    let _ = (link, dir);
    Ok(())
}

/// Removes an `--out-dir` link without deleting its target directory.
pub fn remove_out_dir_link(link: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        fs::remove_file(link)
    }
    #[cfg(windows)]
    {
        // Directory junctions are removed with `remove_dir` on Windows; it
        // deletes only the reparse point, not the target directory.
        fs::remove_dir(link)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = link;
        Ok(())
    }
}

#[cfg(windows)]
fn same_windows_link_target(a: &Path, b: &Path) -> bool {
    fn normalize(p: &Path) -> String {
        let s = p.to_string_lossy().replace('/', "\\");
        let s = if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{rest}")
        } else {
            s.strip_prefix(r"\\?\").unwrap_or(&s).to_owned()
        };
        s.to_ascii_lowercase()
    }
    normalize(a) == normalize(b)
}

/// Creates or repoints a Windows directory junction (`IO_REPARSE_TAG_MOUNT_POINT`)
/// at `target`. Junctions do not require administrator privileges or Developer
/// Mode, unlike directory symlinks, and updating an existing junction via
/// `FSCTL_SET_REPARSE_POINT` replaces its target in place.
#[cfg(windows)]
fn set_windows_junction(link: &Path, target: &Path) -> std::io::Result<()> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_WRITE_ATTRIBUTES,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::FSCTL_SET_REPARSE_POINT;
    use windows_sys::Win32::System::SystemServices::IO_REPARSE_TAG_MOUNT_POINT;

    const MAXIMUM_REPARSE_DATA_BUFFER_SIZE: usize = 16 * 1024;
    const REPARSE_HEADER_SIZE: usize = 8;
    const MOUNT_POINT_HEADER_SIZE: usize = 8;
    const VERBATIM_PREFIX: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    const NT_PREFIX: [u16; 4] = [b'\\' as u16, b'?' as u16, b'?' as u16, b'\\' as u16];
    const UNC_PREFIX: [u16; 4] = [b'U' as u16, b'N' as u16, b'C' as u16, b'\\' as u16];

    let wide: Vec<u16> = target
        .as_os_str()
        .encode_wide()
        .map(|u| if u == b'/' as u16 { b'\\' as u16 } else { u })
        .collect();
    if wide.contains(&0) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "junction target contains interior NUL",
        ));
    }

    let stripped = wide.strip_prefix(&VERBATIM_PREFIX).unwrap_or(&wide);
    let mut sub_name = Vec::with_capacity(NT_PREFIX.len() + stripped.len() + UNC_PREFIX.len());
    sub_name.extend_from_slice(&NT_PREFIX);
    let print_name = if let Some(unc_rest) = stripped.strip_prefix(&UNC_PREFIX) {
        sub_name.extend_from_slice(stripped);
        let mut p = vec![b'\\' as u16, b'\\' as u16];
        p.extend_from_slice(unc_rest);
        p
    } else if let Some(unc_rest) = stripped.strip_prefix(&[b'\\' as u16, b'\\' as u16]) {
        sub_name.extend_from_slice(&UNC_PREFIX);
        sub_name.extend_from_slice(unc_rest);
        stripped.to_vec()
    } else {
        sub_name.extend_from_slice(stripped);
        stripped.to_vec()
    };

    let (Some(sub_bytes), Some(print_bytes)) = (
        sub_name.len().checked_mul(2),
        print_name.len().checked_mul(2),
    ) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "junction target path is too long",
        ));
    };
    let print_offset = sub_bytes + 2;
    let reparse_data_len = MOUNT_POINT_HEADER_SIZE + sub_bytes + 2 + print_bytes + 2;
    let total_len = REPARSE_HEADER_SIZE + reparse_data_len;
    if total_len > MAXIMUM_REPARSE_DATA_BUFFER_SIZE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "junction target path exceeds Windows reparse data limit",
        ));
    }

    // 4-byte-aligned REPARSE_DATA_BUFFER (MountPointReparseBuffer).
    let mut u16s = Vec::with_capacity(reparse_data_len / 2);
    u16s.push(0u16); // SubstituteNameOffset
    u16s.push(sub_bytes as u16); // SubstituteNameLength
    u16s.push(print_offset as u16); // PrintNameOffset
    u16s.push(print_bytes as u16); // PrintNameLength
    u16s.extend_from_slice(&sub_name);
    u16s.push(0u16);
    u16s.extend_from_slice(&print_name);
    u16s.push(0u16);

    let mut words = Vec::with_capacity(total_len.div_ceil(4));
    words.push(IO_REPARSE_TAG_MOUNT_POINT);
    words.push(u32::from(reparse_data_len as u16)); // Reserved (high 16 bits) = 0
    for chunk in u16s.chunks(2) {
        let lo = u32::from(chunk[0]);
        let hi = u32::from(chunk.get(1).copied().unwrap_or(0));
        words.push(lo | (hi << 16));
    }

    let created = match fs::create_dir(link) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => false,
        Err(e) => return Err(e),
    };

    let apply = || -> std::io::Result<()> {
        let file = fs::OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(link)?;
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                file.as_raw_handle(),
                FSCTL_SET_REPARSE_POINT,
                words.as_ptr().cast::<c_void>(),
                total_len as u32,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    };

    match apply() {
        Ok(()) => Ok(()),
        Err(err) if created => {
            let _ = fs::remove_dir(link);
            Err(err)
        }
        Err(_) => {
            // Caller holds `lock_out_dir`; replace a mismatched link or stale entry.
            let _ = fs::remove_dir(link).or_else(|_| fs::remove_file(link));
            fs::create_dir(link)?;
            apply().inspect_err(|_| {
                let _ = fs::remove_dir(link);
            })
        }
    }
}

/// Locks an `--out-dir` link for the duration of a compile, so two checkouts
/// sharing it do not repoint it, or change its [`link_deps`], under each other.
pub fn lock_out_dir(link: &Path) -> CargoResult<fs::File> {
    let path = link.with_extension("lock");
    paths::create_dir_all(path.parent().expect("out-dir link has a parent"))?;
    loop {
        let file = open_out_dir_lock(&path)?;
        flock::lock_exclusive(&file)
            .with_context(|| format!("failed to lock `{}`", path.display()))?;
        // GC may have removed the file while this waited for it.
        if is_current_lock(&file, &path) {
            return Ok(file);
        }
    }
}

/// [`lock_out_dir`] for GC: `None` while a compile holds it.
fn try_lock_out_dir(link: &Path) -> CargoResult<Option<fs::File>> {
    let path = link.with_extension("lock");
    let file = open_out_dir_lock(&path)?;
    let locked = flock::try_lock_exclusive(&file).is_ok() && is_current_lock(&file, &path);
    Ok(locked.then_some(file))
}

fn open_out_dir_lock(path: &Path) -> CargoResult<fs::File> {
    fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("failed to open `{}`", path.display()))
}

/// Removes an `--out-dir` link whose unit directory is gone, with its lock
/// file.
pub fn collect_out_dir_link(link: &Path) -> CargoResult<()> {
    let Some(_lock) = try_lock_out_dir(link)? else {
        return Ok(());
    };
    if link.is_symlink() && !link.exists() {
        remove_out_dir_link(link)?;
        fs::remove_file(link.with_extension("lock"))?;
    }
    Ok(())
}

/// The directory of [`link_deps`] for the unit with the `--out-dir` link
/// `link`.
pub fn dep_links_dir(link: &Path) -> PathBuf {
    link.with_extension("deps")
}

/// The file in [`dep_links_dir`] that lists what was linked there.
const LINKED: &str = ".cargo-linked";

/// Makes `dir` hold hard links to `files`, and nothing else. The caller holds
/// [`lock_out_dir`].
pub fn link_deps(dir: &Path, files: &[PathBuf]) -> CargoResult<()> {
    paths::create_dir_all(dir)?;
    // First, so an interrupted Cargo leaves no link that is not listed.
    paths::write(dir.join(LINKED), serde_json::to_vec(files)?)?;
    let names = files
        .iter()
        .filter_map(|f| f.file_name())
        .collect::<HashSet<_>>();
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name();
        if name != LINKED && !names.contains(name.as_os_str()) {
            paths::remove_file(dir.join(name))?;
        }
    }
    for file in files {
        let name = file.file_name().expect("an output has a name");
        paths::link_or_copy(file, dir.join(name))?;
    }
    Ok(())
}

/// Removes the directory of [`link_deps`] if its `--out-dir` link or one of
/// the files linked there is gone: it would keep the space of a collected unit
/// in use. The next compile fills it again. Does nothing while one uses it.
pub fn collect_dep_links(dir: &Path) -> CargoResult<()> {
    let link = dir.with_extension("");
    let Some(_lock) = try_lock_out_dir(&link)? else {
        return Ok(());
    };
    let linked = fs::read(dir.join(LINKED))
        .ok()
        .and_then(|list| serde_json::from_slice::<Vec<PathBuf>>(&list).ok());
    if !link.exists() || !linked.is_some_and(|files| files.iter().all(|f| f.exists())) {
        paths::remove_dir_all(dir)?;
    }
    Ok(())
}

/// Identifies a checkout in `.cargo-checkout` and `.cargo-users` files.
pub fn checkout_key(root: &Path) -> String {
    short_hash(&root)
}

/// The files a unit is keyed by, and their hash.
pub struct UnitContent {
    pub hash: u64,
    pub files: Arc<HashSet<PathBuf>>,
    /// When hashing started. A file modified after it may not match the hash.
    pub hashed_at: FileTime,
}

pub struct SharedUnits {
    /// Identifies this checkout: a hash of the workspace root.
    checkout: String,
    /// The root of the checkout, as given and canonical.
    roots: Arc<[PathBuf]>,
    variants_dir: PathBuf,
    env_config: Arc<HashMap<String, OsString>>,
    targets: HashMap<(PackageId, Target), UnitContent>,
    /// Locks on the build script runs this Cargo claimed, see [`Self::claim`].
    claims: Mutex<HashMap<PathBuf, fs::File>>,
}

impl SharedUnits {
    pub fn new(bcx: &BuildContext<'_, '_>) -> CargoResult<Option<SharedUnits>> {
        let gctx = bcx.gctx;
        if crate::workspace::features::is_fork_defaults_opt_out()
            || gctx.get_env_os("CARGO_SHARE_WORKSPACE_UNITS") == Some("0".as_ref())
        {
            return Ok(None);
        }
        let Some(root) = bcx.ws.shared_build_dir_root() else {
            return Ok(None);
        };
        let checkout = checkout_key(root);
        let roots = Arc::from([checkout_root(bcx.ws.root()), checkout_root(root)]);
        let variants_dir = bcx.ws.build_dir().into_path_unlocked().join(VARIANTS_DIR);

        // The hash of each file of each eligible package, and of those Clippy
        // reads.
        let mut packages: HashMap<PackageId, (FileTime, FileHashes, FileHashes)> =
            HashMap::default();
        let mut targets = HashMap::default();
        for unit in bcx.unit_graph.keys() {
            let id = unit.pkg.package_id();
            let key = (id, unit.target.clone());
            if unit.is_std || !id.source_id().is_path() || targets.contains_key(&key) {
                continue;
            }
            let (hashed_at, files, clippy) = match packages.entry(id) {
                Entry::Occupied(e) => e.into_mut(),
                Entry::Vacant(e) => {
                    let (hashed_at, files) = hash_files(&unit.pkg, gctx)?;
                    e.insert((hashed_at, files, hash_clippy_files(bcx, &unit.pkg)?))
                }
            };
            let own = files
                .iter()
                .filter(|(file, _)| belongs_to(file, &unit.target, unit.pkg.targets()))
                .collect::<Vec<_>>();
            let mut hasher = StableHasher::new();
            for (file, hash) in &own {
                file.strip_prefix(unit.pkg.root())
                    .unwrap_or(file)
                    .hash(&mut hasher);
                hash.hash(&mut hasher);
            }
            for (file, hash) in &*clippy {
                // Not its directory, which names the checkout.
                (file.file_name(), hash).hash(&mut hasher);
            }
            let own = own.into_iter().chain(&*clippy);
            targets.insert(
                key,
                UnitContent {
                    hash: Hasher::finish(&hasher),
                    files: Arc::new(own.map(|(f, _)| f.clone()).collect()),
                    hashed_at: *hashed_at,
                },
            );
        }
        debug!("keying {} path targets by content", targets.len());
        Ok(Some(SharedUnits {
            checkout,
            roots,
            variants_dir,
            env_config: Arc::clone(gctx.env_config()?),
            targets,
            claims: Mutex::new(HashMap::default()),
        }))
    }

    /// Identifies this checkout.
    pub fn checkout(&self) -> &str {
        &self.checkout
    }

    /// The content the unit is keyed by, if it is.
    pub fn content(&self, unit: &Unit) -> Option<&UnitContent> {
        match unit.mode {
            CompileMode::Build
            | CompileMode::Check { .. }
            | CompileMode::Test
            | CompileMode::RunCustomBuild => self
                .targets
                .get(&(unit.pkg.package_id(), unit.target.clone())),
            CompileMode::Doc | CompileMode::Doctest | CompileMode::Docscrape => None,
        }
    }

    /// The `unit_id` of this checkout's variant of a content-keyed unit, given
    /// the hash `id` of everything else it depends on. `ran` tells whether the
    /// build script run with a given `unit_id` has completed.
    pub fn variant_id(
        &self,
        unit: &Unit,
        mut id: UnitHash,
        ran: &dyn Fn(UnitHash) -> bool,
    ) -> UnitHash {
        // An overridden script does not run.
        let is_run = unit.mode.is_run_custom_build()
            && !(unit.pkg.manifest().links()).is_some_and(|l| unit.links_overrides.contains_key(l));
        loop {
            let path = self.variant_path(id);
            let own = mix(id, &self.checkout);
            let variant = Variant::read(&path);
            // Stay with a run this checkout made because another one had
            // claimed `id`: moving to `id` now would build everything that
            // depends on it again.
            if is_run
                && ran(own)
                && !(variant.as_ref()).is_some_and(|v| v.checkout == self.checkout && ran(id))
            {
                let path = self.variant_path(own);
                if Variant::read(&path)
                    .is_some_and(|v| self.is_ours(&v, self.inputs_hash(unit, &v)))
                {
                    let _ = filetime::set_file_mtime(&path, FileTime::now());
                    return own;
                }
            }
            if let Some(variant) = &variant {
                // Keeps it from being collected, see `build_dir_gc`.
                let _ = filetime::set_file_mtime(&path, FileTime::now());
                let ours = self.inputs_hash(unit, variant);
                if !self.is_ours(variant, ours) {
                    id = match ours {
                        Some(ours) => mix(id, ours),
                        None => own,
                    };
                    continue;
                }
            }
            if !is_run || (variant.is_some() && ran(id)) {
                return id;
            }
            if !self.claim(&path) {
                id = own;
                continue;
            }
            // The last claimant may have run it since.
            let unchanged =
                Variant::read(&path).is_none_or(|v| self.is_ours(&v, self.inputs_hash(unit, &v)));
            if unchanged {
                return id;
            }
        }
    }

    /// The hash this checkout gives the inputs of `variant`, if they tell
    /// whether it may use it.
    fn inputs_hash(&self, unit: &Unit, variant: &Variant) -> Option<u64> {
        let inputs = variant.inputs.as_ref()?;
        hash_inputs(
            unit.pkg.root(),
            &inputs.files,
            &inputs.env,
            &self.env_config,
        )
    }

    /// Whether this checkout, which gives the inputs of `variant` the hash
    /// `ours`, may use it.
    fn is_ours(&self, variant: &Variant, ours: Option<u64>) -> bool {
        match &variant.inputs {
            Some(inputs) => ours == Some(inputs.hash),
            None => variant.checkout == self.checkout,
        }
    }

    /// Claims the build script run whose variant is recorded at `path`, until
    /// this build ends. `false` if another Cargo has claimed it.
    ///
    /// The claim is a file lock, so that of a Cargo that was killed or whose
    /// script failed does not outlive it.
    fn claim(&self, path: &Path) -> bool {
        let path = path.with_extension("lock");
        let mut claims = self.claims.lock().unwrap();
        if claims.contains_key(&path) {
            return true;
        }
        let _ = paths::create_dir_all(&self.variants_dir);
        loop {
            // Without the file, or locks, every Cargo uses the run.
            let Ok(file) = fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&path)
            else {
                return true;
            };
            match flock::try_lock_exclusive(&file) {
                // `build_dir_gc` removes files that were not used for long.
                Ok(()) if !is_current_lock(&file, &path) => continue,
                Ok(()) => {
                    let _ = filetime::set_file_mtime(&path, FileTime::now());
                    claims.insert(path, file);
                    return true;
                }
                Err(TryLockError::WouldBlock) => {
                    debug!("{} is claimed by another Cargo", path.display());
                    return false;
                }
                Err(TryLockError::Error(_)) => return true,
            }
        }
    }

    fn variant_path(&self, id: UnitHash) -> PathBuf {
        self.variants_dir.join(id.to_string())
    }

    /// How the freshness check may treat a content-keyed unit built in
    /// `unit_dir`.
    pub fn reuse(&self, unit: &Unit, id: UnitHash, unit_dir: &Path) -> Option<Reuse> {
        if unit.mode.is_run_custom_build() {
            return self.reuse_script_run(unit, id);
        }
        let content = self.content(unit)?;
        let marker = unit_dir.join(MARKER);
        let text = fs::read_to_string(&marker).unwrap_or_default();
        let mut lines = text.lines();
        let builder = lines.next().unwrap_or("");
        let ours = builder == self.checkout;
        Some(match lines.next() {
            _ if builder.is_empty() => Reuse::Rebuild(marker),
            Some(UNVERIFIED) if ours => Reuse::Mtime,
            Some(BOUND) if !ours => Reuse::Rebuild(marker),
            Some(UNVERIFIED) => Reuse::Rebuild(marker),
            _ => Reuse::Content(Arc::clone(&content.files)),
        })
    }

    /// Whether a content-keyed unit in `unit_dir` has a `.cargo-checkout`
    /// marker proving it was built cleanly and can be reused by `checkout`
    /// after another concurrent Cargo finished compiling it.
    pub fn marker_reusable(unit_dir: &Path, checkout: &str) -> bool {
        let marker = unit_dir.join(MARKER);
        let Ok(text) = fs::read_to_string(&marker) else {
            return false;
        };
        let mut lines = text.lines();
        let builder = lines.next().unwrap_or("");
        if builder.is_empty() {
            return false;
        }
        match lines.next() {
            None => true,
            Some(BOUND) => builder == checkout,
            Some(UNVERIFIED) | Some(_) => false,
        }
    }

    fn reuse_script_run(&self, unit: &Unit, id: UnitHash) -> Option<Reuse> {
        self.content(unit)?;
        let path = self.variant_path(id);
        // `variant_id` chose the unit, but another Cargo may have run the
        // script in it since.
        Some(match Variant::read(&path) {
            Some(Variant {
                inputs: Some(inputs),
                ..
            }) if hash_inputs(
                unit.pkg.root(),
                &inputs.files,
                &inputs.env,
                &self.env_config,
            ) == Some(inputs.hash) =>
            {
                let files = inputs.files.iter().map(|f| unit.pkg.root().join(f));
                Reuse::Content(Arc::new(files.collect()))
            }
            Some(Variant {
                inputs: None,
                checkout,
            }) if checkout == self.checkout => Reuse::Mtime,
            _ => Reuse::Rebuild(path),
        })
    }

    /// What to record about the unit once rustc has built it.
    pub fn record(&self, unit: &Unit, id: UnitHash, unit_dir: &Path) -> Option<Record> {
        let content = self.content(unit)?;
        Some(Record {
            marker: unit_dir.join(MARKER),
            variant: self.variant_path(id),
            checkout: self.checkout.clone(),
            files: Arc::clone(&content.files),
            hashed_at: content.hashed_at,
        })
    }

    /// What to record about a build script run once it is done.
    pub fn script_record(&self, unit: &Unit, id: UnitHash) -> Option<ScriptRecord> {
        self.content(unit)?;
        Some(ScriptRecord {
            variant: self.variant_path(id),
            checkout: self.checkout.clone(),
            roots: Arc::clone(&self.roots),
            pkg_root: unit.pkg.root().to_path_buf(),
            env_config: Arc::clone(&self.env_config),
        })
    }
}

fn mix(id: UnitHash, with: impl Hash) -> UnitHash {
    let mut hasher = StableHasher::new();
    id.hash(&mut hasher);
    with.hash(&mut hasher);
    UnitHash::new(Hasher::finish(&hasher))
}

/// The root of the Git checkout `ws_root` is in, or `ws_root` itself. A build
/// script may name files of the checkout above the workspace.
fn checkout_root(ws_root: &Path) -> PathBuf {
    ws_root
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .unwrap_or(ws_root)
        .to_path_buf()
}

type FileHashes = Vec<(PathBuf, u64)>;

/// Hashes the files of a path package.
fn hash_files(pkg: &Package, gctx: &GlobalContext) -> CargoResult<(FileTime, FileHashes)> {
    let hashed_at = FileTime::now();
    let mut files = Vec::new();
    for entry in crate::sources::path::list_files(pkg, gctx)? {
        if !entry.is_file() {
            continue;
        }
        let file = entry.into_path_buf();
        files.push((file.clone(), hash_file(&file)?));
    }
    files.sort();
    Ok((hashed_at, files))
}

fn hash_file(file: &Path) -> CargoResult<u64> {
    let mut hasher = StableHasher::new();
    paths::read_bytes(file)?.hash(&mut hasher);
    Ok(Hasher::finish(&hasher))
}

/// Whether the units of `pkg` are checked by Clippy instead of rustc.
fn runs_clippy(bcx: &BuildContext<'_, '_>, pkg: &Package) -> bool {
    let wrapper = bcx.rustc().workspace_wrapper.as_deref();
    wrapper.and_then(Path::file_stem) == Some("clippy-driver".as_ref()) && bcx.ws.is_member(pkg)
}

/// The value this build gives the environment variable `key` of a compiler.
fn compiler_env(gctx: &GlobalContext, key: &str) -> CargoResult<Option<OsString>> {
    Ok(match gctx.env_config()?.get(key) {
        Some(value) => Some(value.clone()),
        None => gctx.get_env_os(key).map(|value| value.to_os_string()),
    })
}

/// Names the directory Clippy looks for its configuration in first.
const CLIPPY_CONF_DIR: &str = "CLIPPY_CONF_DIR";

/// The values of the environment variables Clippy reads, if it checks the
/// units of `pkg`. `cargo clippy` passes its arguments (after `--`) this way.
pub fn clippy_env(
    bcx: &BuildContext<'_, '_>,
    pkg: &Package,
) -> CargoResult<Option<[Option<OsString>; 2]>> {
    if !runs_clippy(bcx, pkg) {
        return Ok(None);
    }
    Ok(Some([
        compiler_env(bcx.gctx, "CLIPPY_ARGS")?,
        compiler_env(bcx.gctx, CLIPPY_CONF_DIR)?,
    ]))
}

/// Hashes the files Clippy reads when it checks `pkg`, whether they are in the
/// package or not: the `Cargo.toml` in the directory it runs in, and its
/// configuration, which it looks for in `CLIPPY_CONF_DIR` or the package, and
/// then in the directories above. None if Clippy does not check it.
fn hash_clippy_files(bcx: &BuildContext<'_, '_>, pkg: &Package) -> CargoResult<FileHashes> {
    if !runs_clippy(bcx, pkg) {
        return Ok(Vec::new());
    }
    let ws_root = bcx.ws.root();
    let conf_dir = match compiler_env(bcx.gctx, CLIPPY_CONF_DIR)? {
        Some(dir) => paths::normalize_path(&ws_root.join(dir)),
        None => pkg.root().to_path_buf(),
    };
    let conf = conf_dir
        .ancestors()
        .flat_map(|dir| [dir.join(".clippy.toml"), dir.join("clippy.toml")])
        .find(|file| file.is_file());
    let manifest = Some(ws_root.join("Cargo.toml")).filter(|file| file.is_file());
    manifest
        .into_iter()
        .chain(conf)
        .map(|file| Ok((file.clone(), hash_file(&file)?)))
        .collect()
}

/// Hashes what a build script watches: `files`, relative to `pkg_root`, with
/// everything in those that are directories, and the variables `env`.
///
/// `None` if their content does not tell whether the script has to run again:
/// one is missing (Cargo then runs it on every build) or cannot be read, or is
/// Git's, whose files stand for the state of the checkout.
fn hash_inputs(
    pkg_root: &Path,
    files: &[PathBuf],
    env: &[String],
    env_config: &Arc<HashMap<String, OsString>>,
) -> Option<u64> {
    let is_git = |path: &Path| path.components().any(|c| c.as_os_str() == ".git");
    let mut hasher = StableHasher::new();
    for file in files {
        if is_git(file) {
            return None;
        }
        file.hash(&mut hasher);
        let path = pkg_root.join(file);
        // Links are followed, as Cargo's mtime check does.
        for entry in walkdir::WalkDir::new(&path)
            .follow_links(true)
            .sort_by_file_name()
        {
            let entry = entry.ok()?;
            let inside = entry.path().strip_prefix(&path).ok()?;
            if is_git(inside) {
                return None;
            }
            inside.hash(&mut hasher);
            entry.file_type().is_file().hash(&mut hasher);
            if entry.file_type().is_file() {
                fs::read(entry.path()).ok()?.hash(&mut hasher);
            }
        }
    }
    for key in env {
        LocalFingerprint::from_env(key, env_config).hash(&mut hasher);
    }
    Some(Hasher::finish(&hasher))
}

/// Whether `file` may be read when compiling `target`: it is not the root of
/// another target, nor in the directory of another target's root unless that
/// directory also holds `target`'s root (like `src/` of `src/main.rs` for
/// `src/lib.rs`). Files left out are still checked by mtime, so this only
/// decides what an edit rebuilds: editing `tests/a.rs` does not rebuild the
/// library and everything that depends on it.
fn belongs_to(file: &Path, target: &Target, targets: &[Target]) -> bool {
    let Some(own) = target.src_path().path() else {
        return true;
    };
    let own_dir = own.parent().unwrap_or(own);
    for other in targets {
        let Some(root) = other.src_path().path() else {
            continue;
        };
        if root == own {
            continue;
        }
        if file == root {
            return false;
        }
        let dir = root.parent().unwrap_or(root);
        if !own_dir.starts_with(dir) && file.starts_with(dir) {
            return false;
        }
    }
    true
}

pub enum Reuse {
    /// Built from the package files the unit's hash names: those need no
    /// mtime check, the rest (files outside the package) do.
    Content(Arc<HashSet<PathBuf>>),
    /// Built by this checkout while its files changed: check freshness as
    /// usual.
    Mtime,
    /// Not reusable by this checkout: always rebuild.
    Rebuild(PathBuf),
}

pub struct Record {
    marker: PathBuf,
    variant: PathBuf,
    checkout: String,
    files: Arc<HashSet<PathBuf>>,
    hashed_at: FileTime,
}

impl Record {
    /// Writes `<unit>/.cargo-checkout` after rustc wrote `rustc_dep_info` and
    /// Cargo translated it to `dep_info`.
    pub fn write(
        &self,
        rustc_dep_info: &Path,
        dep_info: &Path,
        pkg_root: &Path,
        build_root: &Path,
        ws_root: &Path,
    ) -> CargoResult<()> {
        let state = self.state(rustc_dep_info, dep_info, pkg_root, build_root, ws_root)?;
        let mut text = self.checkout.clone();
        if let Some(state) = state {
            text.push('\n');
            text.push_str(state);
        }
        match state {
            Some(BOUND) => Variant {
                checkout: self.checkout.clone(),
                inputs: None,
            }
            .write(&self.variant)?,
            _ if self.variant.exists() => paths::remove_file(&self.variant)?,
            _ => {}
        }
        paths::write(&self.marker, text)
    }

    /// [`UNVERIFIED`], [`BOUND`], or `None` for a unit any checkout can reuse.
    fn state(
        &self,
        rustc_dep_info: &Path,
        dep_info: &Path,
        pkg_root: &Path,
        build_root: &Path,
        ws_root: &Path,
    ) -> CargoResult<Option<&'static str>> {
        let Some(info) = fingerprint::parse_dep_info(pkg_root, build_root, ws_root, dep_info)?
        else {
            return Ok(Some(UNVERIFIED));
        };
        for file in info.files.keys() {
            if !self.files.contains(file) {
                continue;
            }
            match paths::mtime(file) {
                Ok(mtime) if mtime < self.hashed_at => {}
                _ => {
                    debug!("{} changed after hashing", file.display());
                    return Ok(Some(UNVERIFIED));
                }
            }
        }
        // Cargo's own dep-info drops the variables it set itself.
        let rustc_info = fingerprint::parse_rustc_dep_info(rustc_dep_info)?;
        if let Some((key, _)) = rustc_info.env.iter().find(|(k, _)| names_checkout_path(k)) {
            debug!("{} reads {key}, bound to this checkout", dep_info.display());
            return Ok(Some(BOUND));
        }
        Ok(None)
    }
}

/// See [`SharedUnits::script_record`].
pub struct ScriptRecord {
    variant: PathBuf,
    checkout: String,
    roots: Arc<[PathBuf]>,
    pkg_root: PathBuf,
    env_config: Arc<HashMap<String, OsString>>,
}

impl ScriptRecord {
    /// `path` relative to the package, if it is absolute and in the checkout.
    fn relative(&self, path: &Path) -> Option<PathBuf> {
        if !path.is_absolute() {
            return None;
        }
        if let Ok(path) = path.strip_prefix(&self.pkg_root) {
            return Some(path.to_path_buf());
        }
        let path = paths::normalize_path(path);
        let inside = self.roots.iter().find_map(|r| path.strip_prefix(r).ok())?;
        pathdiff::diff_paths(self.roots[0].join(inside), &self.pkg_root)
    }

    /// The build script's `stdout`, with `rerun-if-changed` paths in the
    /// checkout made relative to the package: absolute ones would tie the
    /// run's fingerprint to the checkout.
    pub fn relativize(&self, stdout: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(stdout.len());
        for line in stdout.split_inclusive(|b| *b == b'\n') {
            let relative = std::str::from_utf8(line).ok().and_then(|line| {
                let line = line.trim();
                let (key, path) = line.split_once('=')?;
                if !matches!(key, "cargo:rerun-if-changed" | "cargo::rerun-if-changed") {
                    return None;
                }
                let path = self.relative(Path::new(path))?;
                Some(format!("{key}={}\n", path.to_str()?))
            });
            match relative {
                Some(line) => out.extend(line.into_bytes()),
                None => out.extend(line),
            }
        }
        out
    }

    /// Records what the run `started` depends on, given what it printed
    /// (after [`Self::relativize`]).
    ///
    /// It belongs to this checkout if
    /// * it printed no `rerun-if-*`: Cargo then watches the package's mtimes,
    /// * it watches a file outside of the checkout, like the Git directory of
    ///   a linked worktree, or one [`hash_inputs`] cannot vouch for,
    /// * it watches a file that changed while it ran, or
    /// * its output, or a file it left in `OUT_DIR`, names the checkout.
    pub fn write(
        &self,
        stdout: &[u8],
        rerun_if_changed: &[PathBuf],
        rerun_if_env_changed: &[String],
        out_dir: &Path,
        started: FileTime,
    ) -> CargoResult<()> {
        let in_checkout = |file: &PathBuf| {
            let path = paths::normalize_path(&self.pkg_root.join(file));
            file.is_relative() && self.roots.iter().any(|r| path.starts_with(r))
        };
        let watches = !rerun_if_changed.is_empty() || !rerun_if_env_changed.is_empty();
        let shared = watches
            && rerun_if_changed.iter().all(in_checkout)
            && !names_any(stdout, &self.roots).unwrap_or(true)
            && !dir_names_any(out_dir, &self.roots).unwrap_or(true);
        let inputs = shared
            .then(|| {
                hash_inputs(
                    &self.pkg_root,
                    rerun_if_changed,
                    rerun_if_env_changed,
                    &self.env_config,
                )
            })
            .flatten()
            .filter(|_| {
                rerun_if_changed.iter().all(|file| {
                    paths::mtime_recursive(&self.pkg_root.join(file)).is_ok_and(|m| m < started)
                })
            })
            .map(|hash| Inputs {
                files: rerun_if_changed.to_vec(),
                env: rerun_if_env_changed.to_vec(),
                hash,
            });
        if inputs.is_none() {
            debug!("{} is bound to this checkout", self.variant.display());
        }
        Variant {
            checkout: self.checkout.clone(),
            inputs,
        }
        .write(&self.variant)
    }
}

/// Whether a file or link in `dir` names one of `roots`.
fn dir_names_any(dir: &Path, roots: &[PathBuf]) -> CargoResult<bool> {
    for entry in walkdir::WalkDir::new(dir) {
        let entry = entry?;
        let found = if entry.path_is_symlink() {
            let target = fs::read_link(entry.path())?;
            names_any(target.to_string_lossy().as_bytes(), roots)?
        } else if entry.file_type().is_file() {
            names_any(fs::File::open(entry.path())?, roots)?
        } else {
            false
        };
        if found {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether `text` names one of `roots`, however the path is written: `\` may
/// be escaped, as in the string literals of generated code, or be a `/`.
fn names_any(mut text: impl Read, roots: &[PathBuf]) -> std::io::Result<bool> {
    // Any run of separators becomes one `/`.
    fn normalize(bytes: &[u8], out: &mut Vec<u8>) {
        for &byte in bytes {
            match byte {
                b'/' | b'\\' if out.last() == Some(&b'/') => {}
                b'/' | b'\\' => out.push(b'/'),
                _ if cfg!(windows) => out.push(byte.to_ascii_lowercase()),
                _ => out.push(byte),
            }
        }
    }
    let roots = roots
        .iter()
        .map(|root| {
            let mut out = Vec::new();
            normalize(root.to_string_lossy().as_bytes(), &mut out);
            out
        })
        .collect::<Vec<_>>();
    let longest = roots.iter().map(Vec::len).max().unwrap_or(0);

    // A chunk at a time, keeping the end of the last one: files in `OUT_DIR`
    // can be large.
    let mut chunk = vec![0; 64 * 1024];
    let mut window = Vec::new();
    loop {
        let read = match text.read(&mut chunk) {
            Ok(0) => return Ok(false),
            Ok(read) => read,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        normalize(&chunk[..read], &mut window);
        if roots
            .iter()
            .any(|root| memchr::memmem::find(&window, root).is_some())
        {
            return Ok(true);
        }
        window.drain(..window.len().saturating_sub(longest));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::CrateType;
    use crate::workspace::Edition;

    #[test]
    fn names_of_a_checkout() {
        let windows = [PathBuf::from(r"C:\Users\me\wt")];
        let unix = [PathBuf::from("/home/me/wt")];
        let names = |text: &str, roots: &[PathBuf]| names_any(text.as_bytes(), roots).unwrap();
        assert!(names(r"ROOT=C:\Users\me\wt\src", &windows));
        assert!(names(r#"include!("C:\\Users\\me\\wt\\a.rs")"#, &windows));
        assert!(names(r#"include!("C:/Users/me/wt/a.rs")"#, &windows));
        assert!(names(r"\\?\C:\Users\me\wt\a.rs", &windows));
        assert!(!names(r"C:\Users\me\other\a.rs", &windows));
        assert!(names("ROOT=/home/me/wt", &unix));
        assert!(!names("ROOT=/home/me", &unix));
        // Across the boundary of two chunks.
        for pad in 64 * 1024 - 12..64 * 1024 + 2 {
            let text = format!("{}/home/me/wt/a.rs", "x".repeat(pad));
            assert!(names(&text, &unix), "{pad}");
        }
    }

    #[test]
    fn files_of_a_target() {
        let root = if cfg!(windows) { r"C:\p" } else { "/p" };
        let p = |s: &str| PathBuf::from(root).join(s);
        let lib = Target::lib_target(
            "p",
            vec![CrateType::Lib],
            p("src/lib.rs"),
            Edition::Edition2021,
        );
        let main = Target::bin_target("p", None, p("src/main.rs"), None, Edition::Edition2021);
        let bin = Target::bin_target(
            "x",
            None,
            p("src/bin/x/main.rs"),
            None,
            Edition::Edition2021,
        );
        let test = Target::test_target("t", p("tests/t.rs"), None, Edition::Edition2021);
        let targets = [lib.clone(), main.clone(), bin.clone(), test.clone()];

        let files = |t: &Target| {
            [
                "Cargo.toml",
                "src/lib.rs",
                "src/m.rs",
                "src/main.rs",
                "src/bin/x/main.rs",
                "src/bin/x/y.rs",
                "tests/t.rs",
                "tests/common/mod.rs",
            ]
            .into_iter()
            .filter(|f| belongs_to(&p(f), t, &targets))
            .collect::<Vec<_>>()
        };
        assert_eq!(files(&lib), ["Cargo.toml", "src/lib.rs", "src/m.rs"]);
        assert_eq!(files(&main), ["Cargo.toml", "src/m.rs", "src/main.rs"]);
        assert_eq!(
            files(&bin),
            [
                "Cargo.toml",
                "src/m.rs",
                "src/bin/x/main.rs",
                "src/bin/x/y.rs"
            ]
        );
        assert_eq!(
            files(&test),
            ["Cargo.toml", "tests/t.rs", "tests/common/mod.rs"]
        );
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn dep_links_follow_their_files_and_are_collected() {
        let tmp = tempfile::tempdir().unwrap();
        let write = |unit: &str, name: &str| {
            let file = tmp.path().join(unit).join(name);
            paths::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, unit).unwrap();
            file
        };
        let out = tmp.path().join("out");
        fs::create_dir_all(&out).unwrap();
        let link = tmp.path().join(OUT_LINKS_DIR).join("foo-1234");
        point_out_dir(&link, &out).unwrap();
        let dir = dep_links_dir(&link);
        let read = |name: &str| fs::read_to_string(dir.join(name)).ok();

        link_deps(&dir, &[write("1", "liba.rlib"), write("1", "libb.rlib")]).unwrap();
        assert_eq!(read("liba.rlib").as_deref(), Some("1"));
        assert_eq!(read("libb.rlib").as_deref(), Some("1"));

        // Another version of one, and the other no longer used.
        let a = write("2", "liba.rlib");
        link_deps(&dir, std::slice::from_ref(&a)).unwrap();
        assert_eq!(read("liba.rlib").as_deref(), Some("2"));
        assert_eq!(read("libb.rlib"), None);
        assert_eq!(
            fs::read_to_string(tmp.path().join("1/liba.rlib")).unwrap(),
            "1"
        );

        // Kept while the unit is there; a copy elsewhere does not count.
        fs::hard_link(&a, tmp.path().join("uplifted")).unwrap();
        collect_dep_links(&dir).unwrap();
        assert!(dir.exists());
        fs::remove_file(&a).unwrap();
        let lock = lock_out_dir(&link).unwrap();
        collect_dep_links(&dir).unwrap();
        assert!(dir.exists(), "a compile uses it");
        drop(lock);
        collect_dep_links(&dir).unwrap();
        assert!(!dir.exists());

        // Without the link, nothing uses it.
        link_deps(&dir, &[write("3", "liba.rlib")]).unwrap();
        remove_out_dir_link(&link).unwrap();
        collect_dep_links(&dir).unwrap();
        assert!(!dir.exists());
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn point_out_dir_creates_repoints_and_removes_link() {
        let tmp = tempfile::tempdir().unwrap();
        let out1 = tmp.path().join("out1");
        let out2 = tmp.path().join("out2");
        fs::create_dir_all(&out1).unwrap();
        fs::create_dir_all(&out2).unwrap();
        let link = tmp.path().join(OUT_LINKS_DIR).join("foo-1234");

        point_out_dir(&link, &out1).unwrap();
        assert!(link.is_symlink());
        assert!(link.exists());
        fs::write(link.join("a.txt"), "one").unwrap();
        assert_eq!(fs::read_to_string(out1.join("a.txt")).unwrap(), "one");

        // Idempotent when already pointing to the same directory.
        point_out_dir(&link, &out1).unwrap();
        assert_eq!(fs::read_to_string(link.join("a.txt")).unwrap(), "one");

        // Repointing switches the visible directory without touching the old one.
        point_out_dir(&link, &out2).unwrap();
        assert!(!link.join("a.txt").exists());
        fs::write(link.join("b.txt"), "two").unwrap();
        assert_eq!(fs::read_to_string(out2.join("b.txt")).unwrap(), "two");
        assert_eq!(fs::read_to_string(out1.join("a.txt")).unwrap(), "one");

        // Removing the link leaves the target directory intact.
        remove_out_dir_link(&link).unwrap();
        assert!(!link.is_symlink());
        assert!(!link.exists());
        assert_eq!(fs::read_to_string(out2.join("b.txt")).unwrap(), "two");
    }
}
