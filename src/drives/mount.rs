//! Per-connection private mounts. Only the worker may unmount or remove a claim.
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context};

use super::filesystem::DriveFilesystem;
use super::transport::{Device, Session};
use super::DriveMode;

const PREFIX: &str = "session-";
const FS_NAME: &str = "hypr-rdp-drives";
static NEXT_SESSION: AtomicU64 = AtomicU64::new(0);
const MAX_MOUNTS: usize = 64;
static LIVE_MOUNTS: AtomicUsize = AtomicUsize::new(0);

struct MountPermit;

impl MountPermit {
    fn acquire() -> Option<Self> {
        let mut count = LIVE_MOUNTS.load(Ordering::Acquire);
        loop {
            if count >= MAX_MOUNTS {
                return None;
            }
            match LIVE_MOUNTS.compare_exchange_weak(
                count,
                count + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(Self),
                Err(current) => count = current,
            }
        }
    }
}

impl Drop for MountPermit {
    fn drop(&mut self) {
        LIVE_MOUNTS.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) struct MountService {
    sender: Mutex<Option<mpsc::SyncSender<MountCommand>>>,
    closed: Arc<AtomicBool>,
    session: Session,
}

enum MountCommand {
    Add { device: Device, session: Session },
    Wake,
}

struct Claim {
    path: PathBuf,
    _lock: File,
}

impl Drop for Claim {
    fn drop(&mut self) {
        cleanup_claim(self);
    }
}

struct MountedDrive {
    session: fuser::BackgroundSession,
    path: PathBuf,
    device_session: Session,
    published: Option<PathBuf>,
    detached: bool,
    next_unmount: Instant,
    _permit: MountPermit,
}

impl MountService {
    pub(crate) fn prepare_root(root: &Path) -> anyhow::Result<PathBuf> {
        let root = prepare_directory(root)?;
        OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/fuse")
            .context("Drive redirection requires read/write access to /dev/fuse")?;
        let helper = fuse_helper();
        let executable = |path: &Path| {
            std::fs::metadata(path)
                .is_ok_and(|metadata| metadata.is_file() && metadata.mode() & 0o111 != 0)
        };
        let available = if helper.components().count() > 1 {
            executable(&helper)
        } else {
            std::env::var_os("PATH").is_some_and(|paths| {
                std::env::split_paths(&paths).any(|directory| executable(&directory.join(&helper)))
            })
        };
        if !available {
            bail!(
                "Drive redirection requires an executable FUSE helper: {}",
                helper.display()
            );
        }
        Ok(root)
    }

    pub(crate) fn new(session: Session, root: PathBuf, mode: DriveMode) -> anyhow::Result<Self> {
        if mode == DriveMode::Off {
            bail!("Cannot mount redirected drives in off mode");
        }
        let root = prepare_directory(&root)?;
        let runtime = tokio::runtime::Handle::try_current()
            .context("Drive mounts require the server Tokio runtime")?;
        let claim =
            claim_directory(&root).context("Cannot claim private drive session directory")?;
        let (sender, receiver) = mpsc::sync_channel(128);
        let closed = Arc::new(AtomicBool::new(false));
        let worker_closed = closed.clone();
        let worker_session = session.clone();
        std::thread::Builder::new()
            .name("rdp-drive-mounts".into())
            .spawn(move || {
                // Sweeping and every potentially blocking unmount stay off the RDP callback thread.
                sweep(&root);
                mount_worker(
                    worker_session,
                    claim,
                    mode,
                    runtime,
                    receiver,
                    worker_closed,
                );
            })
            .context("Cannot start redirected drive mount worker")?;
        Ok(Self {
            sender: Mutex::new(Some(sender)),
            closed,
            session,
        })
    }

    pub(crate) fn add(&self, device: Device) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        // Capture the announcement's device epoch here, never after dequeue:
        // a removed/reused ID must not rebind stale work to its replacement.
        let session = self.session.for_device(device.id);
        if session.is_closed() {
            return;
        }
        if let Some(sender) = self
            .sender
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            if let Err(error) = sender.try_send(MountCommand::Add { device, session }) {
                tracing::warn!(%error, "Drives: mount announcement queue unavailable");
            }
        }
    }

    pub(crate) fn remove(&self, _ids: &[u32]) {
        // Wake promptly; the authoritative epoch check also runs on timeout,
        // so a saturated queue can never lose the removal itself.
        if let Some(sender) = self
            .sender
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            let _ = sender.try_send(MountCommand::Wake);
        }
    }

    pub(crate) fn close(&self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            self.sender.lock().unwrap_or_else(|e| e.into_inner()).take();
        }
    }
}

impl Drop for MountService {
    fn drop(&mut self) {
        self.close();
    }
}

fn mount_worker(
    session: Session,
    claim: Claim,
    mode: DriveMode,
    runtime: tokio::runtime::Handle,
    receiver: mpsc::Receiver<MountCommand>,
    closed: Arc<AtomicBool>,
) {
    let mut mounts: HashMap<u32, MountedDrive> = HashMap::new();
    let mut retired = Vec::new();
    let mut next_mount = 0u64;
    let mut reap_cursor = 0usize;
    loop {
        let stopping = closed.load(Ordering::Acquire) || session.is_closed();
        let removed: Vec<_> = mounts
            .keys()
            .copied()
            .filter(|id| {
                stopping
                    || mounts
                        .get(id)
                        .is_some_and(|mount| mount.device_session.is_closed())
            })
            .collect();
        for id in removed {
            if let Some(mount) = mounts.remove(&id) {
                retire(&mut retired, mount);
            }
        }
        reap(&mut retired, &mut reap_cursor);
        if stopping {
            if retired.is_empty() {
                break;
            }
            // Open descriptors may keep a detached FUSE session alive. Keep
            // serving ENODEV, and retain the ownership claim until its exit.
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        match receiver.recv_timeout(Duration::from_millis(100)) {
            Ok(MountCommand::Add {
                device,
                session: device_session,
            }) => {
                if mounts
                    .get(&device.id)
                    .is_some_and(|mount| mount.device_session.is_closed())
                {
                    if let Some(mount) = mounts.remove(&device.id) {
                        retire(&mut retired, mount);
                    }
                }
                if closed.load(Ordering::Acquire) || device_session.is_closed() {
                    continue;
                }
                if mounts.contains_key(&device.id) {
                    continue;
                }
                let Some(permit) = MountPermit::acquire() else {
                    tracing::warn!(
                        device_id = device.id,
                        limit = MAX_MOUNTS,
                        "Drives: process-wide active/retiring mount limit reached"
                    );
                    continue;
                };
                let Some(sequence) = next_mount.checked_add(1) else {
                    tracing::warn!("Drives: mount sequence exhausted");
                    continue;
                };
                next_mount = sequence;
                let name = format!("drive-{}-{}", device.id, safe_label(&device.name));
                // A removed device can be reannounced while an old fd is still
                // open: never reuse its underlying mount point or file IDs.
                let actual_name = format!(
                    ".drive-{}-{sequence}-{}",
                    device.id,
                    safe_label(&device.name)
                );
                let path = claim.path.join(&actual_name);
                let published = claim.path.join(&name);
                if let Err(error) = std::fs::DirBuilder::new().mode(0o700).create(&path) {
                    tracing::warn!(%error, ?path, "Drives: cannot create mount point");
                    continue;
                }
                let filesystem =
                    DriveFilesystem::new(device_session.clone(), device.id, mode, runtime.clone());
                let mut config = fuser::Config::default();
                config.mount_options = vec![
                    fuser::MountOption::FSName(FS_NAME.into()),
                    fuser::MountOption::Subtype(FS_NAME.into()),
                    fuser::MountOption::DefaultPermissions,
                    fuser::MountOption::NoDev,
                    fuser::MountOption::NoSuid,
                    if mode.permits_write() {
                        fuser::MountOption::RW
                    } else {
                        fuser::MountOption::RO
                    },
                ];
                // Default SessionACL is Owner: never enable allow_other/allow_root.
                match fuser::spawn_mount(filesystem, &path, &config) {
                    Ok(background) => {
                        let mut mount = MountedDrive {
                            session: background,
                            path,
                            device_session,
                            published: None,
                            detached: false,
                            next_unmount: Instant::now(),
                            _permit: permit,
                        };
                        if closed.load(Ordering::Acquire) || mount.device_session.is_closed() {
                            retire(&mut retired, mount);
                        } else {
                            // symlink() is exclusive: never replace anything that
                            // appeared at the publication path while mounting.
                            match std::os::unix::fs::symlink(&actual_name, &published) {
                                Ok(()) => {
                                    mount.published = Some(published.clone());
                                    tracing::info!(device_id = device.id, path = ?published, "Drives: redirected filesystem mounted");
                                    mounts.insert(device.id, mount);
                                }
                                Err(error) => {
                                    tracing::warn!(%error, ?published, "Drives: cannot publish mounted filesystem");
                                    retire(&mut retired, mount);
                                }
                            }
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, ?path, "Drives: FUSE mount failed");
                        let _ = std::fs::remove_dir(&path);
                    }
                }
            }
            Ok(MountCommand::Wake) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                closed.store(true, Ordering::Release);
            }
        }
    }
}

fn retire(retired: &mut Vec<MountedDrive>, mut mount: MountedDrive) {
    if let Some(published) = mount.published.take() {
        remove_publication(&published, &mount.path);
    }
    retired.push(mount);
}

fn reap(retired: &mut Vec<MountedDrive>, cursor: &mut usize) {
    let now = Instant::now();
    if let Some(index) = next_ready(retired.len(), cursor, |index| {
        !retired[index].detached && now >= retired[index].next_unmount
    }) {
        let mount = &mut retired[index];
        // Keep ownership on failure. Set the retry deadline after the bounded
        // helper finishes, and rotate selection so slow mounts cannot starve peers.
        mount.detached = unmount_owned(&mount.path);
        mount.next_unmount = Instant::now() + Duration::from_secs(1);
        if !mount.detached {
            tracing::debug!(path = ?mount.path, "Drives: owned unmount pending; retaining claim");
        }
    }
    for index in (0..retired.len()).rev() {
        let mount = &retired[index];
        if mount.detached
            && mount.session.guard.is_finished()
            && mount_state(&mount.path) == Some(MountKind::Absent)
        {
            let mount = retired.swap_remove(index);
            // is_finished was observed; this join cannot wait on an open fd.
            if let Err(error) = mount.session.join() {
                tracing::warn!(%error, path = ?mount.path, "Drives: filesystem worker exited with an error");
            }
            if mount_state(&mount.path) == Some(MountKind::Absent) {
                if let Err(error) = std::fs::remove_dir(&mount.path) {
                    tracing::warn!(%error, path = ?mount.path, "Drives: cannot remove owned mount point");
                }
            }
        }
    }
    *cursor %= retired.len().max(1);
}

fn next_ready(
    len: usize,
    cursor: &mut usize,
    mut ready: impl FnMut(usize) -> bool,
) -> Option<usize> {
    if len == 0 {
        *cursor = 0;
        return None;
    }
    for step in 0..len {
        let index = (*cursor % len + step) % len;
        if ready(index) {
            *cursor = (index + 1) % len;
            return Some(index);
        }
    }
    None
}

fn remove_publication(published: &Path, actual: &Path) {
    let Some(target) = actual.file_name() else {
        return;
    };
    if std::fs::symlink_metadata(published)
        .is_ok_and(|m| m.file_type().is_symlink() && m.uid() == unsafe { libc::geteuid() })
        && std::fs::read_link(published).is_ok_and(|path| path == Path::new(target))
    {
        let _ = std::fs::remove_file(published);
    }
}

fn prepare_directory(root: &Path) -> anyhow::Result<PathBuf> {
    if !root.is_absolute() || root.components().any(|c| matches!(c, Component::ParentDir)) {
        bail!("Drive mount root must be an absolute path without ..");
    }
    let euid = unsafe { libc::geteuid() };
    let mut path = PathBuf::new();
    for component in root.components() {
        path.push(component);
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // The preceding ancestor was validated before descending.
                // Create one private component, never chmod an existing path.
                match std::fs::DirBuilder::new().mode(0o700).create(&path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => {
                        return Err(error).with_context(|| {
                            format!("Cannot create drive mount path {}", path.display())
                        })
                    }
                }
                std::fs::symlink_metadata(&path).with_context(|| {
                    format!("Cannot inspect created drive mount path {}", path.display())
                })?
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("Cannot inspect drive mount path {}", path.display()))
            }
        };
        if !metadata.is_dir() || !trusted_ancestor(metadata.uid(), metadata.mode(), euid) {
            bail!("Drive mount ancestry must be nonsymlink directories owned by root/current user, without unprotected shared write access: {}", path.display());
        }
    }
    if !private_directory(&path) {
        bail!(
            "Drive mount root must be an owned directory with mode 0700: {}",
            path.display()
        );
    }
    // Components normalize repeated separators and interior dots; canonicalize
    // once after rejecting all symlinks, and retain this spelling for mountinfo.
    std::fs::canonicalize(&path).context("Cannot canonicalize validated drive mount root")
}

fn trusted_ancestor(owner: u32, mode: u32, euid: u32) -> bool {
    (owner == 0 || owner == euid) && (mode & 0o022 == 0 || mode & 0o1000 != 0)
}

fn private_directory(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| {
        m.is_dir() && m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o777 == 0o700
    })
}

fn lock_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".lock");
    name.into()
}

fn lock(path: &Path, create: bool) -> std::io::Result<File> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(create)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(lock_path(path))?;
    let m = file.metadata()?;
    if !m.is_file()
        || m.uid() != unsafe { libc::geteuid() }
        || m.mode() & 0o077 != 0
        || m.nlink() != 1
    {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(file)
}

fn claim_directory(root: &Path) -> std::io::Result<Claim> {
    for _ in 0..128 {
        let seq = NEXT_SESSION.fetch_add(1, Ordering::Relaxed);
        let path = root.join(format!("{PREFIX}{}-{seq}", std::process::id()));
        let file = match lock(&path, true) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        match std::fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => return Ok(Claim { path, _lock: file }),
            Err(error) => {
                // The directory, if any, was never ours. Remove only our newly-created lock.
                let _ = std::fs::remove_file(lock_path(&path));
                if error.kind() != std::io::ErrorKind::AlreadyExists {
                    return Err(error);
                }
            }
        }
    }
    Err(std::io::ErrorKind::AlreadyExists.into())
}

fn cleanup_claim(claim: &Claim) {
    if std::fs::remove_dir(&claim.path).is_ok() {
        let _ = std::fs::remove_file(lock_path(&claim.path));
    }
}

fn safe_label(label: &str) -> String {
    let label: String = label
        .chars()
        .take(48)
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if label.is_empty() {
        "drive".into()
    } else {
        label
    }
}

fn session_name(name: &str) -> bool {
    name.strip_prefix(PREFIX)
        .and_then(|s| s.split_once('-'))
        .is_some_and(|(pid, seq)| {
            pid.parse::<u32>().is_ok_and(|p| p > 0) && seq.parse::<u64>().is_ok()
        })
}

fn drive_name(name: &str) -> bool {
    name.strip_prefix("drive-")
        .and_then(|s| s.split_once('-'))
        .is_some_and(|(id, label)| {
            id.parse::<u32>().is_ok() && !label.is_empty() && safe_label(label) == label
        })
}

fn visible_from_actual(name: &str) -> Option<String> {
    let mut fields = name.strip_prefix(".drive-")?.splitn(3, '-');
    let id = fields.next()?;
    let sequence = fields.next()?;
    let label = fields.next()?;
    id.parse::<u32>().ok()?;
    sequence.parse::<u64>().ok()?;
    if label.is_empty() || safe_label(label) != label {
        return None;
    }
    Some(format!("drive-{id}-{label}"))
}

fn sweep(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_name().to_str().is_some_and(session_name)
            || !entry.file_type().is_ok_and(|t| t.is_dir())
            || !private_directory(&entry.path())
        {
            continue;
        }
        let Ok(file) = lock(&entry.path(), false) else {
            continue;
        };
        let claim = Claim {
            path: entry.path(),
            _lock: file,
        };
        if let Ok(drives) = std::fs::read_dir(&claim.path) {
            for drive in drives.flatten() {
                let name = drive.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                if let Some(visible) = visible_from_actual(name) {
                    if drive.file_type().is_ok_and(|t| t.is_dir()) && unmount_owned(&drive.path()) {
                        remove_publication(&claim.path.join(&visible), &drive.path());
                        // Never recursively delete unrelated contents.
                        let _ = std::fs::remove_dir(drive.path());
                    }
                } else if drive_name(name) && drive.file_type().is_ok_and(|t| t.is_symlink()) {
                    let Ok(target) = std::fs::read_link(drive.path()) else {
                        continue;
                    };
                    let Some(target_name) = target.to_str() else {
                        continue;
                    };
                    if visible_from_actual(target_name).as_deref() != Some(name) {
                        continue;
                    }
                    let actual = claim.path.join(&target);
                    if mount_state(&actual) == Some(MountKind::Absent)
                        && std::fs::symlink_metadata(&actual)
                            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                    {
                        remove_publication(&drive.path(), &actual);
                    }
                }
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum MountKind {
    Absent,
    Ours,
    Other,
}

fn mount_state(path: &Path) -> Option<MountKind> {
    std::fs::read("/proc/self/mountinfo")
        .ok()
        .map(|table| mount_kind(path, &table))
}

fn mount_kind(path: &Path, table: &[u8]) -> MountKind {
    let escaped = escape_mount_point(path.as_os_str().as_encoded_bytes());
    let mut result = MountKind::Absent;
    for line in table.split(|b| *b == b'\n') {
        let fields: Vec<_> = line.split(|b| *b == b' ').collect();
        if fields.get(4).copied() != Some(escaped.as_slice()) {
            continue;
        }
        let Some(separator) = fields.iter().position(|f| *f == b"-") else {
            return MountKind::Other;
        };
        let ours = matches!(
            fields.get(separator + 1).copied(),
            Some(b"fuse" | b"fuse.hypr-rdp-drives")
        ) && fields.get(separator + 2).copied() == Some(FS_NAME.as_bytes());
        if !ours {
            return MountKind::Other;
        }
        result = MountKind::Ours;
    }
    result
}

fn escape_mount_point(path: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(path.len());
    for byte in path {
        match byte {
            b' ' => output.extend_from_slice(b"\\040"),
            b'\t' => output.extend_from_slice(b"\\011"),
            b'\n' => output.extend_from_slice(b"\\012"),
            b'\\' => output.extend_from_slice(b"\\134"),
            other => output.push(*other),
        }
    }
    output
}

fn fuse_helper() -> PathBuf {
    std::env::var_os("FUSERMOUNT_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("fusermount3"))
}

fn unmount_owned(path: &Path) -> bool {
    match mount_state(path) {
        Some(MountKind::Absent) => return true,
        Some(MountKind::Ours) => {}
        _ => return false,
    }
    let Ok(mut child) = Command::new(fuse_helper())
        .args(["-u", "-q", "-z"])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return status.success() && mount_state(path) == Some(MountKind::Absent)
            }
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temporary_root() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "hypr-drive-claim-test-{}-{}",
            std::process::id(),
            NEXT_SESSION.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        path
    }

    #[test]
    fn claims_are_exclusive_and_never_adopt_an_existing_directory() {
        let root = temporary_root();
        let first = claim_directory(&root).unwrap();
        assert!(lock(&first.path, false).is_err());
        let second = claim_directory(&root).unwrap();
        assert_ne!(first.path, second.path);
        std::fs::write(first.path.join("unrelated"), b"keep").unwrap();
        cleanup_claim(&first);
        assert_eq!(
            std::fs::read(first.path.join("unrelated")).unwrap(),
            b"keep"
        );
        std::fs::remove_file(first.path.join("unrelated")).unwrap();
        cleanup_claim(&first);
        cleanup_claim(&second);
        drop((first, second));
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn foreign_mounts_and_escaped_paths_are_distinguished() {
        let path = Path::new("/private/a b\\c");
        let ours =
            b"1 2 0:1 / /private/a\\040b\\134c rw - fuse.hypr-rdp-drives hypr-rdp-drives rw\n";
        assert_eq!(mount_kind(path, ours), MountKind::Ours);
        let other = b"1 2 0:1 / /private/a\\040b\\134c rw - fuse.other other rw\n";
        assert_eq!(mount_kind(path, other), MountKind::Other);
        assert_eq!(mount_kind(Path::new("/private/a"), ours), MountKind::Absent);
        let stacked = [ours.as_slice(), other.as_slice()].concat();
        assert_eq!(mount_kind(path, &stacked), MountKind::Other);
    }

    #[test]
    fn insecure_and_symlink_roots_are_not_modified() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let root = temporary_root();
        let link = root.with_extension("link");
        symlink(&root, &link).unwrap();
        assert!(prepare_directory(&link).is_err());
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(prepare_directory(&root).is_err());
        assert_eq!(std::fs::metadata(&root).unwrap().mode() & 0o777, 0o755);
        std::fs::remove_file(link).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn labels_cannot_escape_or_collide_with_session_structure() {
        for name in [
            "../../etc",
            "C:\\",
            "",
            "..",
            "\\\\server\\share",
            "日本語 диск",
        ] {
            let label = safe_label(name);
            assert!(drive_name(&format!("drive-42-{label}")));
            assert!(!label.contains(['/', '\\', '.']));
        }
        assert!(!session_name("session-0-1"));
        assert!(!session_name("session-12-1.lock"));
    }

    #[test]
    fn publication_removal_requires_the_exact_owned_relative_target() {
        use std::os::unix::fs::symlink;
        let root = temporary_root();
        let actual = root.join(".drive-7-C");
        let visible = root.join("drive-7-C");
        let unrelated = root.join("important");
        std::fs::write(&unrelated, b"preserve").unwrap();
        symlink("important", &visible).unwrap();
        remove_publication(&visible, &actual);
        assert_eq!(
            std::fs::read_link(&visible).unwrap(),
            Path::new("important")
        );
        assert_eq!(std::fs::read(&unrelated).unwrap(), b"preserve");
        std::fs::remove_file(&visible).unwrap();
        symlink(".drive-7-C", &visible).unwrap();
        remove_publication(&visible, &actual);
        assert!(std::fs::symlink_metadata(&visible).is_err());
        std::fs::remove_file(unrelated).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn a_full_worker_queue_does_not_block_idempotent_close() {
        let (sender, receiver) = mpsc::sync_channel(1);
        sender.try_send(MountCommand::Wake).unwrap();
        let service = MountService {
            sender: Mutex::new(Some(sender)),
            closed: Arc::new(AtomicBool::new(false)),
            session: Session::new_for_test(),
        };
        service.close();
        service.close();
        service.add(Device {
            id: 1,
            name: "must-not-mount".into(),
        });
        assert!(matches!(receiver.recv(), Ok(MountCommand::Wake)));
        assert!(matches!(receiver.recv(), Err(mpsc::RecvError)));
    }

    #[test]
    fn claims_do_not_follow_symlink_locks_or_remove_foreign_session_contents() {
        use std::os::unix::fs::symlink;
        let root = temporary_root();
        let path = root.join("session-12345-99");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        let important = root.join("important");
        std::fs::write(&important, b"preserve").unwrap();
        symlink(&important, lock_path(&path)).unwrap();
        assert!(lock(&path, false).is_err());
        sweep(&root);
        assert!(path.is_dir());
        assert_eq!(std::fs::read(&important).unwrap(), b"preserve");
        std::fs::remove_file(lock_path(&path)).unwrap();
        std::fs::remove_file(important).unwrap();
        std::fs::remove_dir(path).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn mount_permits_cover_all_sessions_until_the_last_owner_drops() {
        let mut permits: Vec<_> = (0..MAX_MOUNTS)
            .map(|_| MountPermit::acquire().unwrap())
            .collect();
        assert!(MountPermit::acquire().is_none());
        drop(permits.pop());
        let replacement = MountPermit::acquire().unwrap();
        assert!(MountPermit::acquire().is_none());
        drop(replacement);
        drop(permits);
        assert!(MountPermit::acquire().is_some());
    }

    #[test]
    fn recovery_accepts_only_canonical_private_mount_targets() {
        assert_eq!(
            visible_from_actual(".drive-7-123-日本語").as_deref(),
            Some("drive-7-日本語")
        );
        for target in [
            "../.drive-7-1-C",
            "/.drive-7-1-C",
            ".drive-7-C",
            ".drive-x-1-C",
            ".drive-7-x-C",
            ".drive-7-1-..",
            ".drive-7-1-",
        ] {
            assert!(visible_from_actual(target).is_none(), "{target}");
        }
    }

    #[test]
    fn shared_or_foreign_ancestry_is_rejected_before_creating_descendants() {
        use std::os::unix::fs::PermissionsExt;
        assert!(trusted_ancestor(0, 0o755, 1000));
        assert!(trusted_ancestor(1000, 0o700, 1000));
        assert!(trusted_ancestor(0, 0o1777, 1000));
        assert!(!trusted_ancestor(0, 0o777, 1000));
        assert!(!trusted_ancestor(1000, 0o770, 1000));
        assert!(!trusted_ancestor(2000, 0o700, 1000));
        assert!(!trusted_ancestor(2000, 0o1777, 1000));
        let root = temporary_root();
        let shared = root.join("shared");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&shared)
            .unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o777)).unwrap();
        let desired = shared.join("private/drives");
        assert!(prepare_directory(&desired).is_err());
        assert!(!shared.join("private").exists());
        assert_eq!(std::fs::metadata(&shared).unwrap().mode() & 0o7777, 0o777);
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o1777)).unwrap();
        let canonical = prepare_directory(&desired).unwrap();
        assert!(private_directory(&canonical));
        assert!(private_directory(&shared.join("private")));
        std::fs::remove_dir(canonical).unwrap();
        std::fs::remove_dir(shared.join("private")).unwrap();
        std::fs::remove_dir(shared).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn normalized_root_spelling_matches_the_kernel_mount_table() {
        let root = temporary_root();
        let spelling = PathBuf::from(format!("{}//one/./two///", root.display()));
        let canonical = prepare_directory(&spelling).unwrap();
        assert_eq!(
            canonical,
            std::fs::canonicalize(&root).unwrap().join("one/two")
        );
        let actual = canonical.join(".drive-7-1-C");
        let escaped =
            String::from_utf8(escape_mount_point(actual.as_os_str().as_encoded_bytes())).unwrap();
        let table = format!("1 2 0:1 / {escaped} rw - fuse.hypr-rdp-drives hypr-rdp-drives rw\n");
        assert_eq!(mount_kind(&actual, table.as_bytes()), MountKind::Ours);
        assert!(prepare_directory(&root.join("one/../elsewhere")).is_err());
        assert!(!root.join("elsewhere").exists());
        std::fs::remove_dir(canonical).unwrap();
        std::fs::remove_dir(root.join("one")).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn a_symlink_ancestor_cannot_redirect_new_component_creation() {
        let root = temporary_root();
        let real = root.join("real");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&real)
            .unwrap();
        std::os::unix::fs::symlink(&real, root.join("alias")).unwrap();
        assert!(prepare_directory(&root.join("alias/new/drives")).is_err());
        assert!(!real.join("new").exists());
        std::fs::remove_file(root.join("alias")).unwrap();
        std::fs::remove_dir(real).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn slow_failed_retirements_do_not_starve_older_ready_mounts() {
        let start = Instant::now();
        let mut deadlines = [start; 3];
        let mut cursor = 2; // The newest entry was selected last time.
        assert_eq!(
            next_ready(3, &mut cursor, |index| start >= deadlines[index]),
            Some(2)
        );
        let completed = start + Duration::from_secs(3);
        deadlines[2] = completed + Duration::from_secs(1);
        assert_eq!(
            next_ready(3, &mut cursor, |index| completed >= deadlines[index]),
            Some(0)
        );
        assert_eq!(
            next_ready(3, &mut cursor, |index| completed >= deadlines[index]),
            Some(1)
        );
        // Even when every failed helper outlasts the retry interval, selection
        // rotates across all entries instead of repeatedly selecting newest.
        let later = completed + Duration::from_secs(5);
        assert_eq!(
            next_ready(3, &mut cursor, |index| later >= deadlines[index]),
            Some(2)
        );
        assert_eq!(
            next_ready(3, &mut cursor, |index| later >= deadlines[index]),
            Some(0)
        );
        assert_eq!(next_ready(0, &mut cursor, |_| true), None);
    }

    #[test]
    fn queued_announcements_keep_their_original_device_lifetime() {
        let session = Session::new_for_test();
        assert!(session.activate_for_test(7));
        let (sender, receiver) = mpsc::sync_channel(4);
        let service = MountService {
            sender: Mutex::new(Some(sender)),
            closed: Arc::new(AtomicBool::new(false)),
            session: session.clone(),
        };
        service.add(Device {
            id: 7,
            name: "old-label".into(),
        });
        session.remove_devices_for_test(&[7]);
        assert!(session.activate_for_test(7));
        service.add(Device {
            id: 7,
            name: "replacement-label".into(),
        });
        let MountCommand::Add {
            device: old,
            session: old_scope,
        } = receiver.recv().unwrap()
        else {
            panic!("expected old announcement");
        };
        let MountCommand::Add {
            device: new,
            session: new_scope,
        } = receiver.recv().unwrap()
        else {
            panic!("expected replacement announcement");
        };
        assert_eq!(old.name, "old-label");
        assert_eq!(new.name, "replacement-label");
        assert!(old_scope.is_closed());
        assert!(!old_scope.is_device_active(7));
        assert!(!new_scope.is_closed());
        assert!(new_scope.is_device_active(7));
    }
}
