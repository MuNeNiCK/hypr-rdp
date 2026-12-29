//! A bounded, direct-I/O FUSE view of one RDPDR device lifetime.
//!
//! Windows supplies readonly, size, timestamps and handle-based byte-range locks,
//! not Unix owners/modes, links, xattrs or an atomic exchange rename. Unsupported
//! operations fail explicitly. Namespace mutations are serialized with path-table
//! updates; file contents are never cached here or acknowledged before the client.
//! This private no_allow_other mount always masks group/other permission bits.
//! Chmod projects only owner-write onto DOS readonly; it never persists POSIX
//! ACLs, ownership, execute bits, or special bits. Directories retain owner rwx
//! because their DOS readonly attribute does not enforce namespace permissions.
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fuser::{Errno, FileHandle, INodeNo};
use ironrdp_rdpdr::pdu::efs::*;
use ironrdp_server::RdpdrServerMessage as Message;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};

use super::transport::{RemoteHandle, Reply, Session};
use super::DriveMode;

const MAX_OPERATIONS: usize = 64;
const MAX_HANDLES: usize = 512;
const MAX_NODES: usize = 65_536;
const MAX_NAMES_BYTES: usize = 16 * 1024 * 1024;
const MAX_DIRECTORY_ENTRIES: usize = 65_536;
const MAX_LOCKS: usize = 4096;
const MAX_PATH_UNITS: usize = 32_760;
const MAX_NAME_UNITS: usize = 255;
const MAX_NAME_BYTES: usize = MAX_NAME_UNITS * 3;
const OPERATION_DEADLINE: Duration = Duration::from_secs(45);
const WINDOWS_EPOCH_TICKS: i128 = 116_444_736_000_000_000;
type Result<T, E = Errno> = std::result::Result<T, E>;

#[derive(Clone)]
pub(crate) struct DriveFilesystem {
    session: Session,
    device: u32,
    mode: DriveMode,
    runtime: tokio::runtime::Handle,
    state: Arc<Mutex<State>>,
    operations: Arc<Semaphore>,
    forgets: Arc<std::sync::Mutex<HashMap<u64, u64>>>,
}

// The finite deadline includes time waiting for the namespace mutex. A stopped
// client cannot leave a queue of applications waiting for N protocol timeouts.
// RemoteHandle retains cleanup ownership across cancellation; mutations are never retried.
macro_rules! operation {
    ($self:expr, $reply:ident, |$fs:ident, $state:ident| $body:block, |$value:pat_param| $success:block) => {{
        let $fs = $self.clone();
        let Some(permit) = $fs.permit() else {
            $reply.error(Errno::EBUSY);
            return;
        };
        let runtime = $fs.runtime.clone();
        runtime.spawn(async move {
            let _permit = permit;
            if !$fs.active() {
                $reply.error(Errno::ENODEV);
                return;
            }
            let result = tokio::time::timeout(OPERATION_DEADLINE, async {
                let mut guard = $fs.state.lock().await;
                if !$fs.active() {
                    return Err(Errno::ENODEV);
                }
                $fs.drain_forgets(&mut guard);
                let $state = &mut *guard;
                let result: Result<_> = async { $body }.await;
                result
            })
            .await
            .unwrap_or(Err(Errno::ETIMEDOUT));
            match result {
                Ok($value) => $success,
                Err(error) => $reply.error(error),
            }
        });
    }};
}

struct Node {
    path: String,
    directory: bool,
    lookups: u64,
    removed: bool,
}

enum NewEntry {
    Directory,
    EmptyFile,
    OpenFile(i32),
}

struct State {
    nodes: HashMap<u64, Node>,
    paths: HashMap<String, u64>,
    handles: HashMap<u64, Handle>,
    locks: HashMap<(u64, u64), LockSet>,
    next_inode: u64,
    next_handle: u64,
    node_bytes: usize,
    directory_entries: usize,
    directory_bytes: usize,
}

struct Handle {
    file: RemoteFile,
    inode: u64,
    flags: i32,
    directory: Option<DirectoryCursor>,
}

struct DirectoryCursor {
    entries: Vec<DirectoryEntry>,
    initial: bool,
    eof: bool,
    error: Option<Errno>,
    bytes: usize,
}

#[derive(Clone)]
struct DirectoryEntry {
    name: String,
    directory: bool,
}

struct LockSet {
    file: RemoteFile,
    ranges: Vec<LockRange>,
    handle: u64,
    flags: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LockRange {
    start: u64,
    end: u64,
    exclusive: bool,
}

// Transport owns every successful Create from completion onward, including late
// replies whose filesystem future was canceled. Dropping this wrapper never loses
// the FileId or spawns an unbounded per-handle cleanup future.
struct RemoteFile {
    handle: RemoteHandle,
    created: bool,
}

impl RemoteFile {
    fn id(&self) -> u32 {
        self.handle.id()
    }

    async fn close(self) -> Result<()> {
        let response = self
            .handle
            .close()
            .await
            .map_err(|e| Errno::from_i32(e.errno()))?;
        status(response.device_io_response.io_status)
    }
}

impl State {
    fn new() -> Self {
        Self {
            nodes: HashMap::from([(
                1,
                Node {
                    path: "\\".into(),
                    directory: true,
                    lookups: 1,
                    removed: false,
                },
            )]),
            paths: HashMap::from([("\\".into(), 1)]),
            handles: HashMap::new(),
            locks: HashMap::new(),
            next_inode: 2,
            next_handle: 1,
            node_bytes: 1,
            directory_entries: 0,
            directory_bytes: 0,
        }
    }

    fn path(&self, inode: u64) -> Result<String> {
        let node = self.nodes.get(&inode).ok_or(Errno::ESTALE)?;
        if node.removed {
            return Err(Errno::ESTALE);
        }
        Ok(node.path.clone())
    }

    fn child(&self, parent: u64, name: &str) -> Result<String> {
        let node = self.nodes.get(&parent).ok_or(Errno::ESTALE)?;
        if !node.directory {
            return Err(Errno::ENOTDIR);
        }
        if node.removed {
            return Err(Errno::ESTALE);
        }
        join_name(&node.path, name)
    }

    fn evict_unreferenced(&mut self) {
        let victim = self.nodes.iter().find_map(|(ino, node)| {
            (*ino != 1
                && node.lookups == 0
                && !self.handles.values().any(|handle| handle.inode == *ino)
                && !self.locks.keys().any(|(locked, _)| locked == ino))
            .then_some(*ino)
        });
        if let Some(inode) = victim {
            if let Some(node) = self.nodes.remove(&inode) {
                self.node_bytes = self.node_bytes.saturating_sub(node.path.len());
                if self.paths.get(&node.path) == Some(&inode) {
                    self.paths.remove(&node.path);
                }
            }
        }
    }

    fn node(&mut self, path: String, directory: bool, lookup: bool) -> Result<u64> {
        if let Some(inode) = self.paths.get(&path).copied() {
            if let Some(node) = self.nodes.get_mut(&inode) {
                node.directory = directory;
                if lookup {
                    node.lookups = node.lookups.checked_add(1).ok_or(Errno::EOVERFLOW)?;
                }
                return Ok(inode);
            }
        }
        while self.nodes.len() >= MAX_NODES
            || self.node_bytes.saturating_add(path.len()) > MAX_NAMES_BYTES
        {
            let previous = self.nodes.len();
            self.evict_unreferenced();
            if previous == self.nodes.len() {
                return Err(Errno::ENOSPC);
            }
        }
        let inode = self.next_inode;
        self.next_inode = self.next_inode.checked_add(1).ok_or(Errno::EOVERFLOW)?;
        self.node_bytes += path.len();
        self.paths.insert(path.clone(), inode);
        self.nodes.insert(
            inode,
            Node {
                path,
                directory,
                lookups: u64::from(lookup),
                removed: false,
            },
        );
        Ok(inode)
    }

    fn insert_handle(&mut self, handle: Handle) -> Result<u64> {
        if self.handles.len() >= MAX_HANDLES {
            return Err(Errno::EMFILE);
        }
        let id = self.next_handle;
        self.next_handle = self.next_handle.checked_add(1).ok_or(Errno::EOVERFLOW)?;
        self.handles.insert(id, handle);
        Ok(id)
    }

    fn handle(&self, inode: u64, handle: u64, directory: bool) -> Result<&Handle> {
        let value = self.handles.get(&handle).ok_or(Errno::EBADF)?;
        if value.inode != inode || value.directory.is_some() != directory {
            return Err(Errno::EBADF);
        }
        Ok(value)
    }

    fn io_file_id(
        &self,
        inode: u64,
        handle: u64,
        owner: Option<u64>,
        offset: u64,
        length: u64,
        writing: bool,
    ) -> Result<u32> {
        let h = self.handle(inode, handle, false)?;
        let locked = owner
            .and_then(|owner| self.locks.get(&(inode, owner)))
            .map(|set| LockIo {
                id: set.file.id(),
                flags: set.flags,
                ranges: &set.ranges,
            });
        select_io_handle(h.file.id(), h.flags, locked, offset, length, writing)
    }

    fn remove_paths(&mut self, path: &str) {
        let affected: Vec<_> = self
            .paths
            .keys()
            .filter(|candidate| path_contains(path, candidate))
            .cloned()
            .collect();
        for path in affected {
            if let Some(inode) = self.paths.remove(&path) {
                if let Some(node) = self.nodes.get_mut(&inode) {
                    node.removed = true;
                }
            }
        }
    }

    fn rename_paths(&mut self, old: &str, new: &str) {
        if old == new {
            return;
        }
        // Replaced nodes keep their inode for existing open handles, but are no
        // longer discoverable under the destination's name.
        self.remove_paths(new);
        let changes: Vec<_> = self
            .paths
            .iter()
            .filter(|(path, _)| path_contains(old, path))
            .map(|(path, ino)| (path.clone(), *ino, format!("{new}{}", &path[old.len()..])))
            .collect();
        for (old_path, inode, new_path) in changes {
            self.paths.remove(&old_path);
            if let Some(node) = self.nodes.get_mut(&inode) {
                self.node_bytes = self.node_bytes.saturating_sub(node.path.len()) + new_path.len();
                node.path = new_path.clone();
            }
            self.paths.insert(new_path, inode);
        }
    }

    fn check_rename(&self, old: &str, new: &str) -> Result<()> {
        let mut bytes = self.node_bytes;
        let new_units = new.encode_utf16().count();
        for node in self
            .nodes
            .values()
            .filter(|node| !node.removed && path_contains(old, &node.path))
        {
            let tail = &node.path[old.len()..];
            if new_units + tail.encode_utf16().count() > MAX_PATH_UNITS {
                return Err(Errno::ENAMETOOLONG);
            }
            bytes = bytes
                .checked_sub(old.len())
                .and_then(|n| n.checked_add(new.len()))
                .ok_or(Errno::EOVERFLOW)?;
        }
        if bytes > MAX_NAMES_BYTES {
            return Err(Errno::ENOSPC);
        }
        Ok(())
    }

    fn forget(&mut self, inode: u64, count: u64) {
        if inode != 1 {
            if let Some(node) = self.nodes.get_mut(&inode) {
                node.lookups = node.lookups.saturating_sub(count);
            }
        }
    }

    fn drop_directory(&mut self, cursor: &DirectoryCursor) {
        self.directory_entries = self.directory_entries.saturating_sub(cursor.entries.len());
        self.directory_bytes = self.directory_bytes.saturating_sub(cursor.bytes);
    }
}

impl DriveFilesystem {
    pub(crate) fn new(
        session: Session,
        device: u32,
        mode: DriveMode,
        runtime: tokio::runtime::Handle,
    ) -> Self {
        Self {
            session,
            device,
            mode,
            runtime,
            state: Arc::new(Mutex::new(State::new())),
            operations: Arc::new(Semaphore::new(MAX_OPERATIONS)),
            forgets: Arc::new(std::sync::Mutex::new(HashMap::new())),
        }
    }

    fn permit(&self) -> Option<OwnedSemaphorePermit> {
        self.operations.clone().try_acquire_owned().ok()
    }

    fn drain_forgets(&self, state: &mut State) {
        let mut pending = self.forgets.lock().unwrap_or_else(|e| e.into_inner());
        for (inode, count) in pending.drain() {
            state.forget(inode, count);
        }
    }

    fn active(&self) -> bool {
        !self.session.is_closed() && self.session.is_device_active(self.device)
    }

    fn writable(&self) -> Result<()> {
        if self.mode.permits_write() {
            Ok(())
        } else {
            Err(Errno::EROFS)
        }
    }

    fn check_append(&self, flags: i32) -> Result<()> {
        if flags & libc::O_APPEND != 0 && !self.session.supports_append() {
            return Err(Errno::EOPNOTSUPP);
        }
        Ok(())
    }

    async fn request(&self, message: Message) -> Result<Reply> {
        if !self.active() {
            return Err(Errno::ENODEV);
        }
        self.session
            .request(message)
            .await
            .map_err(|e| Errno::from_i32(e.errno()))
    }

    async fn open_remote(
        &self,
        path: String,
        access: DesiredAccess,
        disposition: CreateDisposition,
        options: CreateOptions,
    ) -> Result<RemoteFile> {
        if !self.active() {
            return Err(Errno::ENODEV);
        }
        let open = self
            .session
            .open(Message::Create {
                device_id: self.device,
                path,
                desired_access: access,
                create_disposition: disposition,
                create_options: options | CreateOptions::FILE_OPEN_REPARSE_POINT,
            })
            .await
            .map_err(|e| Errno::from_i32(e.errno()))?;
        status(open.response.device_io_reply.io_status)?;
        let handle = open.handle.ok_or(Errno::EIO)?;
        Ok(RemoteFile {
            handle,
            created: open.response.information == Information::FILE_CREATED,
        })
    }

    // RDPDR does not expose a stable file identity/canonical-path query. Verify
    // exact spelling via a directory query instead of assigning different inodes
    // to Windows case/8.3 aliases. This also preserves genuinely case-sensitive
    // clients: exact names remain distinct, and new names use FILE_CREATE.
    // External namespace changes can still race these separate protocol requests.
    async fn exact_entry(&self, path: &str) -> Result<bool> {
        if path == "\\" {
            return Ok(true);
        }
        let name = path.rsplit('\\').next().ok_or(Errno::EINVAL)?;
        let file = self
            .open_remote(
                parent_path(path),
                DesiredAccess::FILE_READ_ATTRIBUTES
                    | DesiredAccess::FILE_READ_DATA_OR_FILE_LIST_DIRECTORY,
                CreateDisposition::FILE_OPEN,
                CreateOptions::FILE_DIRECTORY_FILE,
            )
            .await?;
        self.basic(file.id()).await?;
        let found = async {
            let mut initial = true;
            let mut count = 0usize;
            loop {
                let response = match self
                    .request(Message::QueryDirectory {
                        device_id: self.device,
                        file_id: file.id(),
                        info_class: FileInformationClassLevel::FILE_DIRECTORY_INFORMATION,
                        path: if initial {
                            path.to_owned()
                        } else {
                            String::new()
                        },
                        initial_query: initial,
                    })
                    .await?
                {
                    Reply::QueryDirectory(response) => response,
                    _ => return Err(Errno::EIO),
                };
                initial = false;
                if !namespace_query_has_entries(response.device_io_reply.io_status)? {
                    return Ok(false);
                }
                count = count
                    .checked_add(response.entries.len())
                    .ok_or(Errno::EOVERFLOW)?;
                if count > MAX_DIRECTORY_ENTRIES {
                    return Err(Errno::EOVERFLOW);
                }
                if exact_directory_match(&response.entries, name)? {
                    return Ok(true);
                }
                if response.entries.is_empty() {
                    return Ok(false);
                }
            }
        }
        .await;
        let close = file.close().await;
        found.and_then(|found| close.map(|()| found))
    }

    async fn open_existing(
        &self,
        path: String,
        access: DesiredAccess,
        options: CreateOptions,
    ) -> Result<RemoteFile> {
        if !self.exact_entry(&path).await? {
            return Err(Errno::ENOENT);
        }
        self.open_remote(path, access, CreateDisposition::FILE_OPEN, options)
            .await
    }

    async fn truncate_open(
        &self,
        path: &str,
        file: &RemoteFile,
        flags: i32,
        links: u32,
    ) -> Result<()> {
        if flags & libc::O_TRUNC == 0 {
            return Ok(());
        }
        check_truncate_identity(flags, links)?;
        // FILE_APPEND_DATA without FILE_WRITE_DATA is essential for atomic append.
        // Never add FILE_WRITE_DATA to that handle merely to implement O_TRUNC.
        let temporary = if flags & libc::O_APPEND != 0 {
            Some(
                self.open_existing(
                    path.to_owned(),
                    DesiredAccess::FILE_READ_ATTRIBUTES
                        | DesiredAccess::FILE_WRITE_DATA_OR_FILE_ADD_FILE,
                    CreateOptions::FILE_NON_DIRECTORY_FILE,
                )
                .await?,
            )
        } else {
            None
        };
        let file_id = temporary.as_ref().map_or_else(|| file.id(), RemoteFile::id);
        self.basic(file_id).await?;
        self.set_information(
            file_id,
            FileInformationClass::EndOfFile(FileEndOfFileInformation { end_of_file: 0 }),
        )
        .await?;
        if let Some(file) = temporary {
            file.close().await?;
        }
        Ok(())
    }

    async fn basic(&self, file: u32) -> Result<FileBasicInformation> {
        match self
            .request(Message::QueryInformation {
                device_id: self.device,
                file_id: file,
                info_class: FileInformationClassLevel::FILE_BASIC_INFORMATION,
            })
            .await?
        {
            Reply::QueryInformation(response) => {
                status(response.device_io_response.io_status)?;
                match response.buffer {
                    Some(FileInformationClass::Basic(basic)) => {
                        if basic
                            .file_attributes
                            .contains(FileAttributes::FILE_ATTRIBUTE_REPARSE_POINT)
                        {
                            return Err(Errno::ELOOP);
                        }
                        Ok(basic)
                    }
                    _ => Err(Errno::EIO),
                }
            }
            _ => Err(Errno::EIO),
        }
    }

    async fn standard(&self, file: u32) -> Result<FileStandardInformation> {
        match self
            .request(Message::QueryInformation {
                device_id: self.device,
                file_id: file,
                info_class: FileInformationClassLevel::FILE_STANDARD_INFORMATION,
            })
            .await?
        {
            Reply::QueryInformation(response) => {
                status(response.device_io_response.io_status)?;
                match response.buffer {
                    Some(FileInformationClass::Standard(standard)) => Ok(standard),
                    _ => Err(Errno::EIO),
                }
            }
            _ => Err(Errno::EIO),
        }
    }

    async fn attributes(&self, inode: u64, file: u32) -> Result<fuser::FileAttr> {
        let basic = self.basic(file).await?;
        let standard = self.standard(file).await?;
        attributes(inode, &basic, &standard, self.mode)
    }

    async fn path_attributes(&self, inode: u64, path: String) -> Result<fuser::FileAttr> {
        let file = self
            .open_existing(
                path,
                DesiredAccess::FILE_READ_ATTRIBUTES,
                CreateOptions::empty(),
            )
            .await?;
        let attr = self.attributes(inode, file.id()).await;
        let close = file.close().await;
        let attr = attr?;
        close?;
        Ok(attr)
    }

    async fn set_information(&self, file: u32, buffer: FileInformationClass) -> Result<()> {
        self.writable()?;
        let expected = buffer.size();
        match self
            .request(Message::SetInformation {
                device_id: self.device,
                file_id: file,
                set_buffer: buffer,
            })
            .await?
        {
            Reply::SetInformation(response) => {
                status(response.device_io_reply().io_status)?;
                if response.length() as usize != expected {
                    return Err(Errno::EIO);
                }
                Ok(())
            }
            _ => Err(Errno::EIO),
        }
    }

    async fn flush_remote(&self, file: u32) -> Result<()> {
        match self
            .request(Message::FlushBuffers {
                device_id: self.device,
                file_id: file,
            })
            .await?
        {
            Reply::Flush(response) => status(response.device_io_response.io_status),
            _ => Err(Errno::EIO),
        }
    }

    async fn open_file(
        &self,
        state: &mut State,
        inode: u64,
        flags: i32,
        directory: bool,
    ) -> Result<u64> {
        if state.handles.len() >= MAX_HANDLES {
            return Err(Errno::EMFILE);
        }
        let access = open_access(flags, directory, self.mode)?;
        self.check_append(flags)?;
        let path = state.path(inode)?;
        let options = if directory {
            CreateOptions::FILE_DIRECTORY_FILE
        } else {
            CreateOptions::FILE_NON_DIRECTORY_FILE
        };
        let file = self.open_existing(path.clone(), access, options).await?;
        let attr = self.attributes(inode, file.id()).await?;
        if directory != (attr.kind == fuser::FileType::Directory) {
            return Err(if directory {
                Errno::ENOTDIR
            } else {
                Errno::EISDIR
            });
        }
        if !directory {
            self.truncate_open(&path, &file, flags, attr.nlink).await?;
        }
        let cursor = if directory {
            if state.directory_entries.saturating_add(2) > MAX_DIRECTORY_ENTRIES
                || state.directory_bytes.saturating_add(3) > MAX_NAMES_BYTES
            {
                return Err(Errno::ENOSPC);
            }
            state.directory_entries += 2;
            state.directory_bytes += 3;
            Some(DirectoryCursor {
                entries: vec![
                    DirectoryEntry {
                        name: ".".into(),
                        directory: true,
                    },
                    DirectoryEntry {
                        name: "..".into(),
                        directory: true,
                    },
                ],
                initial: true,
                eof: false,
                error: None,
                bytes: 3,
            })
        } else {
            None
        };
        state.insert_handle(Handle {
            file,
            inode,
            flags,
            directory: cursor,
        })
    }

    async fn create_file(
        &self,
        state: &mut State,
        parent: u64,
        name: &str,
        mode: u32,
        entry: NewEntry,
    ) -> Result<(fuser::FileAttr, Option<u64>)> {
        let (flags, directory, keep_open) = match entry {
            NewEntry::Directory => (libc::O_RDONLY | libc::O_EXCL, true, false),
            NewEntry::EmptyFile => (libc::O_WRONLY | libc::O_EXCL, false, false),
            NewEntry::OpenFile(flags) => (flags, false, true),
        };
        self.check_append(flags)?;
        self.writable()?;
        let projected = project_mode(mode, directory)?;
        if keep_open && state.handles.len() >= MAX_HANDLES {
            return Err(Errno::EMFILE);
        }
        let path = state.child(parent, name)?;
        let mut access = if directory {
            DesiredAccess::FILE_READ_ATTRIBUTES
        } else {
            open_access(flags, false, self.mode)?
        };
        access |= DesiredAccess::FILE_WRITE_ATTRIBUTES;
        let options = if directory {
            CreateOptions::FILE_DIRECTORY_FILE
        } else {
            CreateOptions::FILE_NON_DIRECTORY_FILE
        };
        let exact = if directory || flags & libc::O_EXCL != 0 {
            false
        } else {
            self.exact_entry(&path).await?
        };
        let disposition = create_disposition(exact, directory, flags);
        let file = self
            .open_remote(path.clone(), access, disposition, options)
            .await?;
        if !directory && !file.created && flags & libc::O_TRUNC != 0 {
            let attr = self.attributes(0, file.id()).await?;
            self.truncate_open(&path, &file, flags, attr.nlink).await?;
        }
        if file.created && !directory && projected & 0o200 == 0 {
            let mut basic = self.basic(file.id()).await?;
            readonly_attributes(&mut basic.file_attributes, true);
            basic.creation_time = 0;
            basic.last_access_time = 0;
            basic.last_write_time = 0;
            basic.change_time = 0;
            self.set_information(file.id(), FileInformationClass::Basic(basic))
                .await?;
        }
        let inode = state.node(path, directory, false)?;
        let attr = self.attributes(inode, file.id()).await?;
        if directory != (attr.kind == fuser::FileType::Directory) {
            return Err(Errno::EIO);
        }
        let handle = if keep_open {
            Some(state.insert_handle(Handle {
                file,
                inode,
                flags,
                directory: None,
            })?)
        } else {
            file.close().await?;
            None
        };
        let node = state.nodes.get_mut(&inode).ok_or(Errno::ESTALE)?;
        node.lookups = node.lookups.checked_add(1).ok_or(Errno::EOVERFLOW)?;
        Ok((attr, handle))
    }

    async fn delete(
        &self,
        state: &mut State,
        parent: u64,
        name: &str,
        directory: bool,
    ) -> Result<()> {
        self.writable()?;
        let path = state.child(parent, name)?;
        let file = self
            .open_existing(
                path.clone(),
                DesiredAccess::DELETE | DesiredAccess::FILE_READ_ATTRIBUTES,
                if directory {
                    CreateOptions::FILE_DIRECTORY_FILE
                } else {
                    CreateOptions::FILE_NON_DIRECTORY_FILE
                },
            )
            .await?;
        self.basic(file.id()).await?;
        self.set_information(
            file.id(),
            FileInformationClass::Disposition(FileDispositionInformation { delete_pending: 1 }),
        )
        .await?;
        state.remove_paths(&path);
        file.close().await
    }

    async fn directory_page(
        &self,
        state: &mut State,
        inode: u64,
        handle: u64,
        offset: u64,
    ) -> Result<Vec<(u64, bool, String, u64)>> {
        let offset = usize::try_from(offset).map_err(|_| Errno::EINVAL)?;
        let path = state.path(inode)?;
        let h = state.handle(inode, handle, true)?;
        let file_id = h.file.id();
        for _ in 0..32 {
            let cursor = state
                .handles
                .get(&handle)
                .and_then(|h| h.directory.as_ref())
                .ok_or(Errno::EBADF)?;
            if offset < cursor.entries.len() || cursor.eof {
                break;
            }
            if offset > cursor.entries.len() {
                return Err(Errno::EINVAL);
            }
            if let Some(error) = cursor.error {
                return Err(error);
            }
            let initial = cursor.initial;
            // Until this response has been incorporated, a canceled/failed
            // request makes this cursor unusable: the client may have advanced.
            state
                .handles
                .get_mut(&handle)
                .and_then(|h| h.directory.as_mut())
                .ok_or(Errno::EBADF)?
                .error = Some(Errno::EIO);
            let response = match self
                .request(Message::QueryDirectory {
                    device_id: self.device,
                    file_id,
                    info_class: FileInformationClassLevel::FILE_DIRECTORY_INFORMATION,
                    path: if initial {
                        if path == "\\" {
                            "\\*".into()
                        } else {
                            format!("{path}\\*")
                        }
                    } else {
                        String::new()
                    },
                    initial_query: initial,
                })
                .await
            {
                Ok(Reply::QueryDirectory(response)) => response,
                Ok(_) => return Err(Errno::EIO),
                Err(error) => {
                    state
                        .handles
                        .get_mut(&handle)
                        .and_then(|h| h.directory.as_mut())
                        .ok_or(Errno::EBADF)?
                        .error = Some(error);
                    return Err(error);
                }
            };
            let cursor = state
                .handles
                .get_mut(&handle)
                .and_then(|h| h.directory.as_mut())
                .ok_or(Errno::EBADF)?;
            cursor.initial = false;
            cursor.error = None;
            if response.device_io_reply.io_status == NtStatus::NO_MORE_FILES {
                cursor.eof = true;
                break;
            }
            if let Err(error) = status(response.device_io_reply.io_status) {
                cursor.error = Some(error);
                return Err(error);
            }
            let empty = response.entries.is_empty();
            let entries = match directory_entries(response.entries) {
                Ok(entries) => entries,
                Err(error) => {
                    cursor.error = Some(error);
                    return Err(error);
                }
            };
            if empty {
                cursor.eof = true;
                break;
            }
            // Dot entries and unsupported reparse points may be the entire
            // batch. They are not EOF; continue the same remote enumeration.
            let added_bytes: usize = entries.iter().map(|e| e.name.len()).sum();
            if state.directory_entries.saturating_add(entries.len()) > MAX_DIRECTORY_ENTRIES
                || state.directory_bytes.saturating_add(added_bytes) > MAX_NAMES_BYTES
            {
                cursor.error = Some(Errno::EOVERFLOW);
                return Err(Errno::EOVERFLOW);
            }
            state.directory_entries += entries.len();
            state.directory_bytes += added_bytes;
            cursor.bytes += added_bytes;
            cursor.entries.extend(entries);
        }
        let cursor = state
            .handles
            .get(&handle)
            .and_then(|h| h.directory.as_ref())
            .ok_or(Errno::EBADF)?;
        if offset >= cursor.entries.len() && !cursor.eof {
            return Err(cursor.error.unwrap_or(Errno::EIO));
        }
        let page: Vec<_> = cursor
            .entries
            .iter()
            .enumerate()
            .skip(offset)
            .take(128)
            .map(|(index, entry)| (index, entry.clone()))
            .collect();
        let parent_path = parent_path(&path);
        let mut output = Vec::with_capacity(page.len());
        for (index, entry) in page {
            let child = match entry.name.as_str() {
                "." => inode,
                ".." => {
                    if path == "\\" {
                        1
                    } else {
                        state.node(parent_path.clone(), true, false)?
                    }
                }
                _ => state.node(join_name(&path, &entry.name)?, entry.directory, false)?,
            };
            output.push((child, entry.directory, entry.name, (index + 1) as u64));
        }
        Ok(output)
    }

    async fn lock_request(
        &self,
        file_id: u32,
        operation: LockOperation,
        ranges: &[LockRange],
    ) -> Result<()> {
        status(self.lock_completion(file_id, operation, ranges).await?)
    }

    // Preserve the difference between a definite client rejection and a transport
    // failure whose remote effects are unknown to the filesystem.
    async fn lock_completion(
        &self,
        file_id: u32,
        operation: LockOperation,
        ranges: &[LockRange],
    ) -> Result<NtStatus> {
        let locks = ranges
            .iter()
            .map(|range| {
                Ok(RdpLockInfo {
                    offset: range.start,
                    length: range
                        .end
                        .checked_sub(range.start)
                        .and_then(|n| n.checked_add(1))
                        .ok_or(Errno::EOVERFLOW)?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        match self
            .request(Message::LockControl {
                device_id: self.device,
                file_id,
                operation,
                wait: false,
                locks,
            })
            .await?
        {
            Reply::LockControl(response) => Ok(response.device_io_reply.io_status),
            _ => Err(Errno::EIO),
        }
    }

    async fn unlock_owner(&self, state: &mut State, inode: u64, owner: u64) -> Result<()> {
        if let Some(set) = state.locks.remove(&(inode, owner)) {
            let unlock = if set.ranges.is_empty() {
                Ok(())
            } else {
                self.lock_request(set.file.id(), LockOperation::UnlockMultiple, &set.ranges)
                    .await
            };
            let close = set.file.close().await;
            unlock?;
            close?;
        }
        Ok(())
    }

    async fn release_handle(
        &self,
        inode: u64,
        handle: u64,
        directory: bool,
        owner: Option<u64>,
        flush: bool,
    ) -> Result<()> {
        // Release cannot be dropped because the ordinary operation queue is
        // saturated: the kernel sends it exactly once. Only the bounded set of
        // live handles can create these cleanup tasks.
        let (h, locks) = {
            let mut state = self.state.lock().await;
            self.drain_forgets(&mut state);
            state.handle(inode, handle, directory)?;
            let h = state.handles.remove(&handle).ok_or(Errno::EBADF)?;
            if let Some(cursor) = &h.directory {
                state.drop_directory(cursor);
            }
            let keys: Vec<_> = state
                .locks
                .iter()
                .filter_map(|(key, set)| {
                    (key.0 == inode && (owner == Some(key.1) || set.handle == handle))
                        .then_some(*key)
                })
                .collect();
            let locks: Vec<_> = keys
                .into_iter()
                .filter_map(|key| state.locks.remove(&key))
                .collect();
            state.evict_unreferenced();
            (h, locks)
        };
        // No network wait under the namespace mutex during final cleanup.
        let mut result = if flush && close_needs_flush(h.flags) {
            self.flush_remote(h.file.id()).await
        } else {
            Ok(())
        };
        for set in locks {
            let unlock = if set.ranges.is_empty() {
                Ok(())
            } else {
                self.lock_request(set.file.id(), LockOperation::UnlockMultiple, &set.ranges)
                    .await
            };
            let close = set.file.close().await;
            if result.is_ok() {
                result = unlock.and(close);
            }
        }
        let close = h.file.close().await;
        result.and(close)
    }

    async fn set_lock(
        &self,
        state: &mut State,
        inode: u64,
        handle: u64,
        owner: u64,
        range: LockRange,
        unlock: bool,
    ) -> Result<()> {
        let h = state.handle(inode, handle, false)?;
        if range.exclusive && !unlock && h.flags & libc::O_ACCMODE == libc::O_RDONLY {
            return Err(Errno::EBADF);
        }
        if !range.exclusive && !unlock && h.flags & libc::O_ACCMODE == libc::O_WRONLY {
            return Err(Errno::EBADF);
        }
        let flags = h.flags;
        if !unlock {
            self.check_append(flags)?;
        }
        if !unlock && range.exclusive {
            self.writable()?;
        }
        let existing = state.locks.get(&(inode, owner));
        let affected: Vec<_> = existing
            .into_iter()
            .flat_map(|s| &s.ranges)
            .filter(|old| ranges_overlap(**old, range))
            .copied()
            .collect();
        if unlock {
            // Windows unlock requires an exact previously locked range. Splitting
            // a POSIX range would introduce an unlocked race, so do not emulate it.
            if affected
                .iter()
                .any(|old| old.start < range.start || old.end > range.end)
            {
                return Err(Errno::EOPNOTSUPP);
            }
            if affected.is_empty() {
                return Ok(());
            }
            let mut set = state.locks.remove(&(inode, owner)).ok_or(Errno::EIO)?;
            let result = match self
                .lock_completion(set.file.id(), LockOperation::UnlockMultiple, &affected)
                .await
            {
                Ok(completion) => record_unlock_reply(&mut set.ranges, &affected, completion),
                // Busy is a definite pre-dispatch rejection, not an ambiguous
                // remote unlock; preserve the owner and all established ranges.
                Err(error) if error == Errno::EBUSY => Err(error),
                Err(error) => return Err(error),
            };
            if result.is_err() || !set.ranges.is_empty() {
                state.locks.insert((inode, owner), set);
            } else {
                set.file.close().await?;
            }
            return result;
        }
        if affected.iter().any(|old| {
            old.exclusive == range.exclusive && old.start <= range.start && old.end >= range.end
        }) {
            return Ok(());
        }
        if !affected.is_empty() {
            return Err(Errno::EOPNOTSUPP);
        }
        if state.locks.values().map(|s| s.ranges.len()).sum::<usize>() >= MAX_LOCKS {
            return Err(Errno::ENOLCK);
        }
        if state
            .locks
            .iter()
            .any(|((locked_inode, locked_owner), set)| {
                *locked_inode == inode
                    && *locked_owner != owner
                    && set.ranges.iter().any(|old| {
                        ranges_overlap(*old, range) && (old.exclusive || range.exclusive)
                    })
            })
        {
            return Err(Errno::EAGAIN);
        }
        let existed = state.locks.contains_key(&(inode, owner));
        let mut set = if let Some(set) = state.locks.remove(&(inode, owner)) {
            set
        } else {
            if state.locks.len() >= MAX_HANDLES {
                return Err(Errno::ENOLCK);
            }
            let path = state.path(inode)?;
            let access = open_access(flags & !libc::O_TRUNC, false, self.mode)?;
            let file = self
                .open_existing(path, access, CreateOptions::FILE_NON_DIRECTORY_FILE)
                .await?;
            self.basic(file.id()).await?;
            LockSet {
                file,
                ranges: Vec::new(),
                handle,
                flags: flags & !libc::O_TRUNC,
            }
        };
        // An unknown completion/cancellation closes this owned handle rather than
        // leaving an untracked lock. A definite rejection, however, must preserve
        // every previously acknowledged range and its original handle.
        let result = match self
            .lock_completion(
                set.file.id(),
                if range.exclusive {
                    LockOperation::Exclusive
                } else {
                    LockOperation::Shared
                },
                &[range],
            )
            .await
        {
            Ok(completion) => record_lock_reply(&mut set.ranges, range, completion),
            Err(error) if error == Errno::EBUSY => Err(error),
            Err(error) => return Err(error),
        };
        if existed || result.is_ok() {
            state.locks.insert((inode, owner), set);
        }
        result
    }
}

impl fuser::Filesystem for DriveFilesystem {
    fn init(
        &mut self,
        _req: &fuser::Request,
        config: &mut fuser::KernelConfig,
    ) -> std::io::Result<()> {
        let _ = config.set_max_write(self.session.max_chunk().min(256 * 1024));
        let _ = config.set_max_background(32);
        let _ = config.set_time_granularity(Duration::from_nanos(100));
        // No writeback cache: a write reply means an actual client acknowledgment.
        // Windows cannot query POSIX locks or atomically split/upgrade them. The
        // representable setlk operations below still reach the remote lock API.
        let _ = config.add_capabilities(fuser::InitFlags::FUSE_POSIX_LOCKS);
        Ok(())
    }

    fn lookup(
        &self,
        _req: &fuser::Request,
        parent: INodeNo,
        name: &OsStr,
        reply: fuser::ReplyEntry,
    ) {
        let name = match component(name) {
            Ok(name) => name,
            Err(error) => {
                reply.error(error);
                return;
            }
        };
        operation!(
            self,
            reply,
            |fs, state| {
                let path = state.child(parent.0, &name)?;
                let mut attr = fs.path_attributes(0, path.clone()).await?;
                let inode = state.node(path, attr.kind == fuser::FileType::Directory, true)?;
                attr.ino = INodeNo(inode);
                Ok(attr)
            },
            |attr| {
                reply.entry(&Duration::ZERO, &attr, fuser::Generation(1));
            }
        );
    }

    fn forget(&self, _req: &fuser::Request, inode: INodeNo, count: u64) {
        if inode.0 == 1 {
            return;
        }
        // At most MAX_NODES inodes can have outstanding lookup references.
        // Coalescing synchronously cannot lose a forget under I/O saturation.
        let mut pending = self.forgets.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(value) = pending.get_mut(&inode.0) {
            *value = value.saturating_add(count);
        } else if pending.len() < MAX_NODES {
            pending.insert(inode.0, count);
        }
    }

    fn getattr(
        &self,
        _req: &fuser::Request,
        inode: INodeNo,
        handle: Option<FileHandle>,
        reply: fuser::ReplyAttr,
    ) {
        operation!(
            self,
            reply,
            |fs, state| {
                if let Some(handle) = handle {
                    let h = state
                        .handles
                        .get(&handle.0)
                        .filter(|h| h.inode == inode.0)
                        .ok_or(Errno::EBADF)?;
                    fs.attributes(inode.0, h.file.id()).await
                } else {
                    fs.path_attributes(inode.0, state.path(inode.0)?).await
                }
            },
            |attr| {
                reply.attr(&Duration::ZERO, &attr);
            }
        );
    }

    fn open(
        &self,
        _req: &fuser::Request,
        inode: INodeNo,
        flags: fuser::OpenFlags,
        reply: fuser::ReplyOpen,
    ) {
        operation!(
            self,
            reply,
            |fs, state| { fs.open_file(state, inode.0, flags.0, false).await },
            |handle| {
                reply.opened(FileHandle(handle), fuser::FopenFlags::FOPEN_DIRECT_IO);
            }
        );
    }

    fn opendir(
        &self,
        _req: &fuser::Request,
        inode: INodeNo,
        flags: fuser::OpenFlags,
        reply: fuser::ReplyOpen,
    ) {
        operation!(
            self,
            reply,
            |fs, state| { fs.open_file(state, inode.0, flags.0, true).await },
            |handle| {
                reply.opened(FileHandle(handle), fuser::FopenFlags::empty());
            }
        );
    }

    fn read(
        &self,
        _req: &fuser::Request,
        inode: INodeNo,
        handle: FileHandle,
        offset: u64,
        size: u32,
        _flags: fuser::OpenFlags,
        owner: Option<fuser::LockOwner>,
        reply: fuser::ReplyData,
    ) {
        operation!(
            self,
            reply,
            |fs, state| {
                let length = size.min(fs.session.max_chunk());
                check_offset(offset, u64::from(length))?;
                let file_id = state.io_file_id(
                    inode.0,
                    handle.0,
                    owner.map(|o| o.0),
                    offset,
                    u64::from(length),
                    false,
                )?;
                match fs
                    .request(Message::Read {
                        device_id: fs.device,
                        file_id,
                        length,
                        offset,
                    })
                    .await?
                {
                    Reply::Read(response) => read_completion(response, length),
                    _ => Err(Errno::EIO),
                }
            },
            |data| {
                reply.data(&data);
            }
        );
    }

    fn write(
        &self,
        _req: &fuser::Request,
        inode: INodeNo,
        handle: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: fuser::WriteFlags,
        flags: fuser::OpenFlags,
        owner: Option<fuser::LockOwner>,
        reply: fuser::ReplyWrite,
    ) {
        if !self.mode.permits_write() {
            reply.error(Errno::EROFS);
            return;
        }
        if data.len() > self.session.max_chunk() as usize {
            reply.error(Errno::E2BIG);
            return;
        }
        let data = data.to_vec();
        operation!(
            self,
            reply,
            |fs, state| {
                fs.writable()?;
                let handle_flags = state.handle(inode.0, handle.0, false)?.flags;
                fs.check_append(handle_flags)?;
                // Validate and route locks with the original positional range.
                // Only the wire request uses the negotiated EOF append sentinel.
                check_offset(offset, data.len() as u64)?;
                let file_id = state.io_file_id(
                    inode.0,
                    handle.0,
                    owner.map(|o| o.0),
                    offset,
                    data.len() as u64,
                    true,
                )?;
                let expected = data.len();
                match fs
                    .request(Message::Write {
                        device_id: fs.device,
                        file_id,
                        data,
                        offset: write_offset(handle_flags, offset),
                    })
                    .await?
                {
                    Reply::Write(response) => {
                        let written = write_completion(response, expected)?;
                        if (flags.0 | handle_flags) & (libc::O_SYNC | libc::O_DSYNC) != 0 {
                            fs.flush_remote(file_id).await?;
                        }
                        Ok(written)
                    }
                    _ => Err(Errno::EIO),
                }
            },
            |length| {
                reply.written(length);
            }
        );
    }

    fn readdir(
        &self,
        _req: &fuser::Request,
        inode: INodeNo,
        handle: FileHandle,
        offset: u64,
        mut reply: fuser::ReplyDirectory,
    ) {
        operation!(
            self,
            reply,
            |fs, state| { fs.directory_page(state, inode.0, handle.0, offset).await },
            |entries| {
                for (inode, directory, name, offset) in entries {
                    if reply.add(INodeNo(inode), offset, kind(directory), name) {
                        break;
                    }
                }
                reply.ok();
            }
        );
    }

    fn create(
        &self,
        _req: &fuser::Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: i32,
        reply: fuser::ReplyCreate,
    ) {
        let name = match component(name) {
            Ok(name) => name,
            Err(error) => {
                reply.error(error);
                return;
            }
        };
        operation!(
            self,
            reply,
            |fs, state| {
                fs.create_file(
                    state,
                    parent.0,
                    &name,
                    mode & !umask,
                    NewEntry::OpenFile(flags),
                )
                .await
            },
            |(attr, handle)| {
                match handle {
                    Some(handle) => reply.created(
                        &Duration::ZERO,
                        &attr,
                        fuser::Generation(1),
                        FileHandle(handle),
                        fuser::FopenFlags::FOPEN_DIRECT_IO,
                    ),
                    None => reply.error(Errno::EIO),
                }
            }
        );
    }

    fn mkdir(
        &self,
        _req: &fuser::Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        reply: fuser::ReplyEntry,
    ) {
        let name = match component(name) {
            Ok(name) => name,
            Err(error) => {
                reply.error(error);
                return;
            }
        };
        operation!(
            self,
            reply,
            |fs, state| {
                fs.create_file(state, parent.0, &name, mode & !umask, NewEntry::Directory)
                    .await
            },
            |(attr, _)| {
                reply.entry(&Duration::ZERO, &attr, fuser::Generation(1));
            }
        );
    }

    fn mknod(
        &self,
        _req: &fuser::Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        _rdev: u32,
        reply: fuser::ReplyEntry,
    ) {
        if mode & libc::S_IFMT != libc::S_IFREG {
            reply.error(Errno::EOPNOTSUPP);
            return;
        }
        let name = match component(name) {
            Ok(name) => name,
            Err(error) => {
                reply.error(error);
                return;
            }
        };
        operation!(
            self,
            reply,
            |fs, state| {
                fs.create_file(state, parent.0, &name, mode & !umask, NewEntry::EmptyFile)
                    .await
            },
            |(attr, _)| {
                reply.entry(&Duration::ZERO, &attr, fuser::Generation(1));
            }
        );
    }

    fn unlink(
        &self,
        _req: &fuser::Request,
        parent: INodeNo,
        name: &OsStr,
        reply: fuser::ReplyEmpty,
    ) {
        let name = match component(name) {
            Ok(name) => name,
            Err(error) => {
                reply.error(error);
                return;
            }
        };
        operation!(
            self,
            reply,
            |fs, state| { fs.delete(state, parent.0, &name, false).await },
            |()| {
                reply.ok();
            }
        );
    }

    fn rmdir(
        &self,
        _req: &fuser::Request,
        parent: INodeNo,
        name: &OsStr,
        reply: fuser::ReplyEmpty,
    ) {
        let name = match component(name) {
            Ok(name) => name,
            Err(error) => {
                reply.error(error);
                return;
            }
        };
        operation!(
            self,
            reply,
            |fs, state| { fs.delete(state, parent.0, &name, true).await },
            |()| {
                reply.ok();
            }
        );
    }

    fn rename(
        &self,
        _req: &fuser::Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: fuser::RenameFlags,
        reply: fuser::ReplyEmpty,
    ) {
        if flags.bits() & !libc::RENAME_NOREPLACE != 0 {
            reply.error(Errno::EOPNOTSUPP);
            return;
        }
        let name = match component(name) {
            Ok(name) => name,
            Err(error) => {
                reply.error(error);
                return;
            }
        };
        let newname = match component(newname) {
            Ok(name) => name,
            Err(error) => {
                reply.error(error);
                return;
            }
        };
        operation!(
            self,
            reply,
            |fs, state| {
                fs.writable()?;
                let old = state.child(parent.0, &name)?;
                let new = state.child(newparent.0, &newname)?;
                if old != new && path_contains(&old, &new) {
                    return Err(Errno::EINVAL);
                }
                state.check_rename(&old, &new)?;
                let destination_exists = fs.exact_entry(&new).await?;
                let file = fs
                    .open_existing(
                        old.clone(),
                        DesiredAccess::DELETE | DesiredAccess::FILE_READ_ATTRIBUTES,
                        CreateOptions::empty(),
                    )
                    .await?;
                fs.basic(file.id()).await?;
                fs.set_information(
                    file.id(),
                    FileInformationClass::Rename(FileRenameInformation {
                        replace_if_exists: rename_replacement(destination_exists, flags.bits()),
                        file_name: new.clone(),
                    }),
                )
                .await?;
                state.rename_paths(&old, &new);
                file.close().await
            },
            |()| {
                reply.ok();
            }
        );
    }

    fn setattr(
        &self,
        _req: &fuser::Request,
        inode: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<fuser::TimeOrNow>,
        mtime: Option<fuser::TimeOrNow>,
        ctime: Option<SystemTime>,
        handle: Option<FileHandle>,
        crtime: Option<SystemTime>,
        chgtime: Option<SystemTime>,
        bkuptime: Option<SystemTime>,
        flags: Option<fuser::BsdFileFlags>,
        reply: fuser::ReplyAttr,
    ) {
        operation!(
            self,
            reply,
            |fs, state| {
                fs.writable()?;
                if uid.is_some_and(|id| id != unsafe { libc::geteuid() })
                    || gid.is_some_and(|id| id != unsafe { libc::getegid() })
                    || bkuptime.is_some()
                    || flags.is_some_and(|f| !f.is_empty())
                {
                    return Err(Errno::EOPNOTSUPP);
                }
                if let Some(size) = size {
                    check_offset(size, 0)?;
                }
                // Open a separate metadata handle; an O_RDONLY fh need not have
                // FILE_WRITE_ATTRIBUTES, and using a temporary handle preserves it.
                let mut access =
                    DesiredAccess::FILE_READ_ATTRIBUTES | DesiredAccess::FILE_WRITE_ATTRIBUTES;
                if size.is_some() {
                    access |= DesiredAccess::FILE_WRITE_DATA_OR_FILE_ADD_FILE;
                }
                let temporary;
                let file_id = if let Some(handle) = handle {
                    let h = state
                        .handles
                        .get(&handle.0)
                        .filter(|h| h.inode == inode.0)
                        .ok_or(Errno::EBADF)?;
                    if size.is_some() && h.flags & libc::O_ACCMODE == libc::O_RDONLY {
                        return Err(Errno::EBADF);
                    }
                    if state.nodes.get(&inode.0).is_some_and(|n| n.removed) {
                        if mode.is_some()
                            || atime.is_some()
                            || mtime.is_some()
                            || ctime.is_some()
                            || crtime.is_some()
                            || chgtime.is_some()
                        {
                            return Err(Errno::EOPNOTSUPP);
                        }
                        if h.flags & libc::O_ACCMODE == libc::O_RDONLY {
                            return Err(Errno::EBADF);
                        }
                        if size.is_some() && h.flags & libc::O_APPEND != 0 {
                            return Err(Errno::EOPNOTSUPP);
                        }
                        temporary = None;
                        h.file.id()
                    } else {
                        let file = fs
                            .open_existing(state.path(inode.0)?, access, CreateOptions::empty())
                            .await?;
                        let id = file.id();
                        temporary = Some(file);
                        id
                    }
                } else {
                    let file = fs
                        .open_existing(state.path(inode.0)?, access, CreateOptions::empty())
                        .await?;
                    let id = file.id();
                    temporary = Some(file);
                    id
                };
                let mut basic = fs.basic(file_id).await?;
                let directory = basic
                    .file_attributes
                    .contains(FileAttributes::FILE_ATTRIBUTE_DIRECTORY);
                if directory && size.is_some() {
                    return Err(Errno::EISDIR);
                }
                if size.is_some() {
                    // Explicit ftruncate/set_len must have the same no-clobber
                    // protection as O_TRUNC, before any metadata or EOF mutation.
                    let standard = fs.standard(file_id).await?;
                    check_truncate_identity(libc::O_TRUNC, standard.number_of_links)?;
                }
                if let Some(mode) = mode {
                    let projected = project_mode(mode, directory)?;
                    if !directory {
                        readonly_attributes(&mut basic.file_attributes, projected & 0o200 == 0);
                    }
                }
                basic.creation_time = crtime.map(windows_time).transpose()?.unwrap_or(0);
                basic.last_access_time = atime
                    .map(resolve_time)
                    .map(windows_time)
                    .transpose()?
                    .unwrap_or(0);
                basic.last_write_time = mtime
                    .map(resolve_time)
                    .map(windows_time)
                    .transpose()?
                    .unwrap_or(0);
                basic.change_time = chgtime
                    .or(ctime)
                    .map(windows_time)
                    .transpose()?
                    .unwrap_or(0);
                if basic.file_attributes.is_empty() {
                    basic.file_attributes = FileAttributes::FILE_ATTRIBUTE_NORMAL;
                }
                if mode.is_some()
                    || atime.is_some()
                    || mtime.is_some()
                    || ctime.is_some()
                    || crtime.is_some()
                    || chgtime.is_some()
                {
                    fs.set_information(file_id, FileInformationClass::Basic(basic))
                        .await?;
                }
                if let Some(size) = size {
                    fs.set_information(
                        file_id,
                        FileInformationClass::EndOfFile(FileEndOfFileInformation {
                            end_of_file: size as i64,
                        }),
                    )
                    .await?;
                }
                let attr = fs.attributes(inode.0, file_id).await?;
                if let Some(file) = temporary {
                    file.close().await?;
                }
                Ok(attr)
            },
            |attr| {
                reply.attr(&Duration::ZERO, &attr);
            }
        );
    }

    fn flush(
        &self,
        _req: &fuser::Request,
        inode: INodeNo,
        handle: FileHandle,
        owner: fuser::LockOwner,
        reply: fuser::ReplyEmpty,
    ) {
        operation!(
            self,
            reply,
            |fs, state| {
                let h = state.handle(inode.0, handle.0, false)?;
                // FUSE flush runs on read-only close too; Windows FlushBuffers
                // requires write access. Explicit fsync still requests real durability.
                let flush = if close_needs_flush(h.flags) {
                    fs.flush_remote(h.file.id()).await
                } else {
                    Ok(())
                };
                let unlock = fs.unlock_owner(state, inode.0, owner.0).await;
                flush?;
                unlock
            },
            |()| {
                reply.ok();
            }
        );
    }

    fn fsync(
        &self,
        _req: &fuser::Request,
        inode: INodeNo,
        handle: FileHandle,
        _datasync: bool,
        reply: fuser::ReplyEmpty,
    ) {
        operation!(
            self,
            reply,
            |fs, state| {
                fs.flush_remote(state.handle(inode.0, handle.0, false)?.file.id())
                    .await
            },
            |()| {
                reply.ok();
            }
        );
    }

    fn fsyncdir(
        &self,
        _req: &fuser::Request,
        inode: INodeNo,
        handle: FileHandle,
        _datasync: bool,
        reply: fuser::ReplyEmpty,
    ) {
        operation!(
            self,
            reply,
            |fs, state| {
                fs.flush_remote(state.handle(inode.0, handle.0, true)?.file.id())
                    .await
            },
            |()| {
                reply.ok();
            }
        );
    }

    fn release(
        &self,
        _req: &fuser::Request,
        inode: INodeNo,
        handle: FileHandle,
        _flags: fuser::OpenFlags,
        owner: Option<fuser::LockOwner>,
        flush: bool,
        reply: fuser::ReplyEmpty,
    ) {
        let fs = self.clone();
        self.runtime.spawn(async move {
            match fs
                .release_handle(inode.0, handle.0, false, owner.map(|o| o.0), flush)
                .await
            {
                Ok(()) => reply.ok(),
                Err(error) => reply.error(error),
            }
        });
    }

    fn releasedir(
        &self,
        _req: &fuser::Request,
        inode: INodeNo,
        handle: FileHandle,
        _flags: fuser::OpenFlags,
        reply: fuser::ReplyEmpty,
    ) {
        let fs = self.clone();
        self.runtime.spawn(async move {
            match fs
                .release_handle(inode.0, handle.0, true, None, false)
                .await
            {
                Ok(()) => reply.ok(),
                Err(error) => reply.error(error),
            }
        });
    }

    fn statfs(&self, _req: &fuser::Request, _inode: INodeNo, reply: fuser::ReplyStatfs) {
        operation!(
            self,
            reply,
            |fs, _state| {
                let file = fs
                    .open_remote(
                        "\\".into(),
                        DesiredAccess::FILE_READ_ATTRIBUTES,
                        CreateDisposition::FILE_OPEN,
                        CreateOptions::FILE_DIRECTORY_FILE,
                    )
                    .await?;
                let mut class = FileSystemInformationClassLevel::FILE_FS_FULL_SIZE_INFORMATION;
                let mut response = match fs
                    .request(Message::QueryVolumeInformation {
                        device_id: fs.device,
                        file_id: file.id(),
                        fs_info_class: class.clone(),
                    })
                    .await?
                {
                    Reply::QueryVolume(response) => response,
                    _ => return Err(Errno::EIO),
                };
                if matches!(
                    status(response.device_io_reply.io_status),
                    Err(Errno::EOPNOTSUPP)
                ) {
                    class = FileSystemInformationClassLevel::FILE_FS_SIZE_INFORMATION;
                    response = match fs
                        .request(Message::QueryVolumeInformation {
                            device_id: fs.device,
                            file_id: file.id(),
                            fs_info_class: class,
                        })
                        .await?
                    {
                        Reply::QueryVolume(response) => response,
                        _ => return Err(Errno::EIO),
                    };
                }
                status(response.device_io_reply.io_status)?;
                let capacity = capacity(response.buffer.ok_or(Errno::EIO)?)?;
                file.close().await?;
                Ok(capacity)
            },
            |(blocks, free, available, block_size)| {
                reply.statfs(
                    blocks,
                    free,
                    available,
                    0,
                    0,
                    block_size,
                    MAX_NAME_BYTES as u32,
                    block_size,
                );
            }
        );
    }

    fn setlk(
        &self,
        _req: &fuser::Request,
        inode: INodeNo,
        handle: FileHandle,
        owner: fuser::LockOwner,
        start: u64,
        end: u64,
        typ: i32,
        _pid: u32,
        sleep: bool,
        reply: fuser::ReplyEmpty,
    ) {
        if sleep {
            reply.error(Errno::EOPNOTSUPP);
            return;
        }
        if start > end || end > i64::MAX as u64 {
            reply.error(Errno::EINVAL);
            return;
        }
        if typ != libc::F_RDLCK && typ != libc::F_WRLCK && typ != libc::F_UNLCK {
            reply.error(Errno::EINVAL);
            return;
        }
        operation!(
            self,
            reply,
            |fs, state| {
                fs.set_lock(
                    state,
                    inode.0,
                    handle.0,
                    owner.0,
                    LockRange {
                        start,
                        end,
                        exclusive: typ == libc::F_WRLCK,
                    },
                    typ == libc::F_UNLCK,
                )
                .await
            },
            |()| {
                reply.ok();
            }
        );
    }

    fn getlk(
        &self,
        _req: &fuser::Request,
        _inode: INodeNo,
        _handle: FileHandle,
        _owner: fuser::LockOwner,
        _start: u64,
        _end: u64,
        _typ: i32,
        _pid: u32,
        reply: fuser::ReplyLock,
    ) {
        // RDPDR has no lock-query request. Probing by locking/unlocking would
        // mutate the remote state and can destroy a lock; never fake F_UNLCK.
        reply.error(Errno::EOPNOTSUPP);
    }

    fn readlink(&self, _req: &fuser::Request, _inode: INodeNo, reply: fuser::ReplyData) {
        reply.error(Errno::EOPNOTSUPP);
    }
    fn symlink(
        &self,
        _req: &fuser::Request,
        _parent: INodeNo,
        _name: &OsStr,
        _target: &Path,
        reply: fuser::ReplyEntry,
    ) {
        reply.error(Errno::EOPNOTSUPP);
    }
    fn link(
        &self,
        _req: &fuser::Request,
        _inode: INodeNo,
        _parent: INodeNo,
        _name: &OsStr,
        reply: fuser::ReplyEntry,
    ) {
        reply.error(Errno::EOPNOTSUPP);
    }
    fn setxattr(
        &self,
        _req: &fuser::Request,
        _inode: INodeNo,
        _name: &OsStr,
        _value: &[u8],
        _flags: i32,
        _position: u32,
        reply: fuser::ReplyEmpty,
    ) {
        reply.error(Errno::EOPNOTSUPP);
    }
    fn getxattr(
        &self,
        _req: &fuser::Request,
        _inode: INodeNo,
        _name: &OsStr,
        _size: u32,
        reply: fuser::ReplyXattr,
    ) {
        reply.error(Errno::EOPNOTSUPP);
    }
    fn listxattr(
        &self,
        _req: &fuser::Request,
        _inode: INodeNo,
        _size: u32,
        reply: fuser::ReplyXattr,
    ) {
        reply.error(Errno::EOPNOTSUPP);
    }
    fn removexattr(
        &self,
        _req: &fuser::Request,
        _inode: INodeNo,
        _name: &OsStr,
        reply: fuser::ReplyEmpty,
    ) {
        reply.error(Errno::EOPNOTSUPP);
    }
}

fn status(value: NtStatus) -> Result<()> {
    let error = match u32::from(value) {
        0 => return Ok(()),
        0xC000_0002 | 0xC000_0010 | 0xC000_00BB => Errno::EOPNOTSUPP,
        0xC000_000F | 0xC000_0034 | 0xC000_003A => Errno::ENOENT,
        0xC000_0022 | 0xC000_0061 => Errno::EACCES,
        0xC000_0008 => Errno::EBADF,
        0xC000_000D | 0xC000_0033 => Errno::EINVAL,
        0xC000_0035 => Errno::EEXIST,
        0xC000_0043 | 0xC000_0056 => Errno::EBUSY,
        0xC000_0054 | 0xC000_0055 => Errno::EAGAIN,
        0xC000_007F => Errno::ENOSPC,
        0xC000_009A => Errno::ENOMEM,
        0xC000_00A2 => Errno::EROFS,
        0xC000_00BA => Errno::EISDIR,
        0xC000_0101 => Errno::ENOTEMPTY,
        0xC000_0103 => Errno::ENOTDIR,
        0xC000_0120 => Errno::ECANCELED,
        0xC000_000E | 0xC000_009D | 0xC000_020C | 0xC000_020D => Errno::ENODEV,
        0xC000_0023 | 0x8000_0005 => Errno::EOVERFLOW,
        0xC000_007E | 0xC000_0098 => Errno::EIO,
        _ => Errno::EIO,
    };
    Err(error)
}

fn read_completion(response: DeviceReadResponse, maximum: u32) -> Result<Vec<u8>> {
    if response.device_io_reply.io_status == NtStatus::END_OF_FILE {
        if !response.read_data.is_empty() {
            return Err(Errno::EIO);
        }
        return Ok(Vec::new());
    }
    status(response.device_io_reply.io_status)?;
    if response.read_data.len() > maximum as usize {
        return Err(Errno::EIO);
    }
    Ok(response.read_data)
}

fn write_completion(response: DeviceWriteResponse, expected: usize) -> Result<u32> {
    status(response.device_io_reply.io_status)?;
    if response.length as usize > expected || (expected != 0 && response.length == 0) {
        return Err(Errno::EIO);
    }
    Ok(response.length)
}

fn readonly_attributes(attributes: &mut FileAttributes, readonly: bool) {
    attributes.set(FileAttributes::FILE_ATTRIBUTE_READONLY, readonly);
    // FILE_ATTRIBUTE_NORMAL is valid only on its own.
    if attributes.bits() & !FileAttributes::FILE_ATTRIBUTE_NORMAL.bits() != 0 {
        attributes.remove(FileAttributes::FILE_ATTRIBUTE_NORMAL);
    }
    if attributes.is_empty() {
        attributes.insert(FileAttributes::FILE_ATTRIBUTE_NORMAL);
    }
}

fn validate_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.ends_with(['.', ' '])
        || name
            .chars()
            .any(|c| c < ' ' || matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
    {
        return Err(Errno::EINVAL);
    }
    if name.len() > MAX_NAME_BYTES || name.encode_utf16().count() > MAX_NAME_UNITS {
        return Err(Errno::ENAMETOOLONG);
    }
    let base = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches([' ', '.'])
        .to_ascii_uppercase();
    if matches!(
        base.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        base.strip_prefix(prefix).is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    }) {
        return Err(Errno::EINVAL);
    }
    Ok(())
}

fn component(name: &OsStr) -> Result<String> {
    let name = name.to_str().ok_or(Errno::EILSEQ)?;
    validate_name(name)?;
    Ok(name.to_owned())
}

fn join_name(parent: &str, name: &str) -> Result<String> {
    validate_name(name)?;
    let path = if parent == "\\" {
        format!("\\{name}")
    } else {
        format!("{parent}\\{name}")
    };
    if path.encode_utf16().count() > MAX_PATH_UNITS {
        return Err(Errno::ENAMETOOLONG);
    }
    Ok(path)
}

fn path_contains(parent: &str, path: &str) -> bool {
    path == parent
        || path
            .strip_prefix(parent)
            .is_some_and(|tail| tail.starts_with('\\'))
}

fn parent_path(path: &str) -> String {
    match path.rsplit_once('\\') {
        Some(("", _)) | None => "\\".into(),
        Some((parent, _)) => parent.into(),
    }
}

fn check_offset(offset: u64, length: u64) -> Result<()> {
    if offset
        .checked_add(length)
        .is_none_or(|end| end > i64::MAX as u64)
    {
        Err(Errno::EFBIG)
    } else {
        Ok(())
    }
}

fn open_access(flags: i32, directory: bool, mode: DriveMode) -> Result<DesiredAccess> {
    if flags & libc::O_ACCMODE == libc::O_ACCMODE {
        return Err(Errno::EINVAL);
    }
    let writing = flags & libc::O_ACCMODE != libc::O_RDONLY || flags & libc::O_TRUNC != 0;
    if writing && !mode.permits_write() {
        return Err(Errno::EROFS);
    }
    if flags & libc::O_TRUNC != 0 && flags & libc::O_ACCMODE == libc::O_RDONLY {
        return Err(Errno::EACCES);
    }
    if directory {
        if writing {
            return Err(Errno::EISDIR);
        }
        return Ok(DesiredAccess::FILE_READ_ATTRIBUTES
            | DesiredAccess::FILE_READ_DATA_OR_FILE_LIST_DIRECTORY);
    }
    let mut access = DesiredAccess::FILE_READ_ATTRIBUTES;
    if flags & libc::O_ACCMODE != libc::O_WRONLY {
        access |= DesiredAccess::FILE_READ_DATA_OR_FILE_LIST_DIRECTORY;
    }
    if writing {
        access |= DesiredAccess::FILE_WRITE_ATTRIBUTES;
        access |= if flags & libc::O_APPEND != 0 {
            DesiredAccess::FILE_APPEND_DATA_OR_FILE_ADD_SUBDIRECTORY
        } else {
            DesiredAccess::FILE_WRITE_DATA_OR_FILE_ADD_FILE
        };
    }
    Ok(access)
}

fn project_mode(mode: u32, directory: bool) -> Result<u16> {
    // Group/other bits are a mount mask, not emulated remote POSIX metadata.
    // Owner read and directory search are required; file execute/special bits
    // cannot be represented, and DOS readonly does not remove directory write.
    if mode & 0o7000 != 0 {
        return Err(Errno::EOPNOTSUPP);
    }
    let owner = mode & 0o700;
    if (directory && owner != 0o700) || (!directory && owner != 0o400 && owner != 0o600) {
        return Err(Errno::EOPNOTSUPP);
    }
    Ok(owner as u16)
}

fn check_truncate_identity(flags: i32, links: u32) -> Result<()> {
    // Existing remote hardlinks have distinct names but no stable identity in
    // RDPDR's supported information classes. Refuse destructive open/truncate
    // rather than defeat cp's same-file protection and erase its own source.
    if flags & libc::O_TRUNC != 0 && links > 1 {
        Err(Errno::EOPNOTSUPP)
    } else {
        Ok(())
    }
}

fn close_needs_flush(flags: i32) -> bool {
    flags & libc::O_ACCMODE != libc::O_RDONLY
}

fn create_disposition(exact: bool, directory: bool, flags: i32) -> CreateDisposition {
    // FILE_OPEN_IF could open a differently-cased/short-name alias and truncate
    // the source of a copy. A missing exact name must be created exclusively.
    if !exact || directory || flags & libc::O_EXCL != 0 {
        CreateDisposition::FILE_CREATE
    } else {
        CreateDisposition::FILE_OPEN
    }
}

fn rename_replacement(exact: bool, flags: u32) -> Boolean {
    if exact && flags & libc::RENAME_NOREPLACE == 0 {
        Boolean::True
    } else {
        Boolean::False
    }
}

fn namespace_query_has_entries(completion: NtStatus) -> Result<bool> {
    // Native Windows may report NO_SUCH_FILE for an initial pattern without a
    // match, whereas subsequent exhausted queries report NO_MORE_FILES.
    if completion == NtStatus::NO_MORE_FILES || completion == NtStatus::NO_SUCH_FILE {
        return Ok(false);
    }
    status(completion)?;
    Ok(true)
}

fn exact_directory_match(entries: &[FileInformationClass], name: &str) -> Result<bool> {
    let mut exact = false;
    for entry in entries {
        let FileInformationClass::Directory(entry) = entry else {
            return Err(Errno::EIO);
        };
        if entry.file_name == "." || entry.file_name == ".." {
            continue;
        }
        validate_name(&entry.file_name).map_err(|_| Errno::EIO)?;
        exact |= entry.file_name == name;
    }
    Ok(exact)
}

fn kind(directory: bool) -> fuser::FileType {
    if directory {
        fuser::FileType::Directory
    } else {
        fuser::FileType::RegularFile
    }
}

fn attributes(
    inode: u64,
    basic: &FileBasicInformation,
    standard: &FileStandardInformation,
    mode: DriveMode,
) -> Result<fuser::FileAttr> {
    if basic
        .file_attributes
        .contains(FileAttributes::FILE_ATTRIBUTE_REPARSE_POINT)
    {
        return Err(Errno::ELOOP);
    }
    let directory = standard.directory == Boolean::True;
    let size = u64::try_from(standard.end_of_file).map_err(|_| Errno::EIO)?;
    let allocation = u64::try_from(standard.allocation_size).map_err(|_| Errno::EIO)?;
    let writable = mode.permits_write()
        && (directory
            || !basic
                .file_attributes
                .contains(FileAttributes::FILE_ATTRIBUTE_READONLY));
    Ok(fuser::FileAttr {
        ino: INodeNo(inode),
        size: if directory { 0 } else { size },
        blocks: allocation.div_ceil(512),
        atime: unix_time(basic.last_access_time)?,
        mtime: unix_time(basic.last_write_time)?,
        ctime: unix_time(basic.change_time)?,
        crtime: unix_time(basic.creation_time)?,
        kind: kind(directory),
        perm: (if directory { 0o500 } else { 0o400 }) | if writable { 0o200 } else { 0 },
        nlink: if directory {
            2
        } else {
            standard.number_of_links.max(1)
        },
        uid: unsafe { libc::geteuid() },
        gid: unsafe { libc::getegid() },
        rdev: 0,
        blksize: 4096,
        flags: 0,
    })
}

fn unix_time(ticks: i64) -> Result<SystemTime> {
    if ticks < 0 {
        return Err(Errno::EIO);
    }
    let nanos = (i128::from(ticks) - WINDOWS_EPOCH_TICKS) * 100;
    let magnitude = nanos.unsigned_abs();
    let duration = Duration::new(
        u64::try_from(magnitude / 1_000_000_000).map_err(|_| Errno::EOVERFLOW)?,
        (magnitude % 1_000_000_000) as u32,
    );
    if nanos < 0 {
        UNIX_EPOCH.checked_sub(duration)
    } else {
        UNIX_EPOCH.checked_add(duration)
    }
    .ok_or(Errno::EOVERFLOW)
}

fn windows_time(time: SystemTime) -> Result<i64> {
    let nanos = match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => i128::try_from(duration.as_nanos()).map_err(|_| Errno::EOVERFLOW)?,
        Err(error) => -i128::try_from(error.duration().as_nanos()).map_err(|_| Errno::EOVERFLOW)?,
    };
    let ticks = nanos.div_euclid(100) + WINDOWS_EPOCH_TICKS;
    // Zero and negative values mean "unchanged" / special flags in SetBasicInformation.
    if ticks <= 0 {
        return Err(Errno::EINVAL);
    }
    i64::try_from(ticks).map_err(|_| Errno::EOVERFLOW)
}

fn resolve_time(time: fuser::TimeOrNow) -> SystemTime {
    match time {
        fuser::TimeOrNow::SpecificTime(time) => time,
        fuser::TimeOrNow::Now => SystemTime::now(),
    }
}

fn directory_entries(entries: Vec<FileInformationClass>) -> Result<Vec<DirectoryEntry>> {
    let mut output = Vec::with_capacity(entries.len());
    for entry in entries {
        let FileInformationClass::Directory(entry) = entry else {
            return Err(Errno::EIO);
        };
        if entry.file_name == "." || entry.file_name == ".." {
            continue;
        }
        validate_name(&entry.file_name).map_err(|_| Errno::EIO)?;
        if entry.end_of_file < 0 || entry.allocation_size < 0 {
            return Err(Errno::EIO);
        }
        // Never expose a junction/symlink as an ordinary traversable directory.
        if entry
            .file_attributes
            .contains(FileAttributes::FILE_ATTRIBUTE_REPARSE_POINT)
        {
            continue;
        }
        output.push(DirectoryEntry {
            name: entry.file_name,
            directory: entry
                .file_attributes
                .contains(FileAttributes::FILE_ATTRIBUTE_DIRECTORY),
        });
    }
    Ok(output)
}

fn capacity(information: FileSystemInformationClass) -> Result<(u64, u64, u64, u32)> {
    let (total, free, available, sectors, bytes) = match information {
        FileSystemInformationClass::FileFsFullSizeInformation(value) => (
            value.total_alloc_units,
            value.actual_available_alloc_units,
            value.caller_available_alloc_units,
            value.sectors_per_alloc_unit,
            value.bytes_per_sector,
        ),
        FileSystemInformationClass::FileFsSizeInformation(value) => (
            value.total_alloc_units,
            value.available_alloc_units,
            value.available_alloc_units,
            value.sectors_per_alloc_unit,
            value.bytes_per_sector,
        ),
        _ => return Err(Errno::EIO),
    };
    let block_size = sectors
        .checked_mul(bytes)
        .filter(|n| *n > 0)
        .ok_or(Errno::EIO)?;
    let total = u64::try_from(total).map_err(|_| Errno::EIO)?;
    let free = u64::try_from(free).map_err(|_| Errno::EIO)?;
    let available = u64::try_from(available).map_err(|_| Errno::EIO)?;
    if free > total || available > free {
        return Err(Errno::EIO);
    }
    Ok((total, free, available, block_size))
}

struct LockIo<'a> {
    id: u32,
    flags: i32,
    ranges: &'a [LockRange],
}

fn write_offset(flags: i32, offset: u64) -> u64 {
    if flags & libc::O_APPEND != 0 {
        u64::MAX
    } else {
        offset
    }
}

fn select_io_handle(
    file: u32,
    flags: i32,
    locked: Option<LockIo<'_>>,
    offset: u64,
    length: u64,
    writing: bool,
) -> Result<u32> {
    if (writing && flags & libc::O_ACCMODE == libc::O_RDONLY)
        || (!writing && flags & libc::O_ACCMODE == libc::O_WRONLY)
    {
        return Err(Errno::EBADF);
    }
    let Some(locked) = locked else {
        return Ok(file);
    };
    if length == 0 {
        return Ok(file);
    }
    let append = writing && flags & libc::O_APPEND != 0;
    let positional = if append {
        None
    } else {
        Some(LockRange {
            start: offset,
            end: offset.checked_add(length - 1).ok_or(Errno::EFBIG)?,
            exclusive: writing,
        })
    };
    // EOF can move before the remote write, so append overlaps every lock.
    let overlaps = |range: &LockRange| positional.is_none_or(|io| ranges_overlap(*range, io));
    if !locked.ranges.iter().any(overlaps) {
        return Ok(file);
    }
    let permitted = if writing {
        locked.flags & libc::O_ACCMODE != libc::O_RDONLY
    } else {
        locked.flags & libc::O_ACCMODE != libc::O_WRONLY
    };
    let same_append = !writing || (flags & libc::O_APPEND) == (locked.flags & libc::O_APPEND);
    // Windows locks are mandatory and handle-based. A shared lock cannot permit
    // its owner's overlapping writes, and another handle cannot bypass an
    // exclusive lock. Report the unrepresentable POSIX case explicitly instead
    // of routing unrelated I/O through an underprivileged lock handle.
    if !permitted
        || !same_append
        || (writing && locked.ranges.iter().any(|r| overlaps(r) && !r.exclusive))
    {
        return Err(Errno::EOPNOTSUPP);
    }
    Ok(locked.id)
}

fn record_lock_reply(
    ranges: &mut Vec<LockRange>,
    range: LockRange,
    completion: NtStatus,
) -> Result<()> {
    status(completion)?;
    ranges.push(range);
    Ok(())
}

fn record_unlock_reply(
    ranges: &mut Vec<LockRange>,
    unlocked: &[LockRange],
    completion: NtStatus,
) -> Result<()> {
    status(completion)?;
    ranges.retain(|range| !unlocked.contains(range));
    Ok(())
}

fn ranges_overlap(a: LockRange, b: LockRange) -> bool {
    a.start <= b.end && b.start <= a.end
}

#[cfg(test)]
mod tests {
    use super::*;

    fn basic(attributes: FileAttributes) -> FileBasicInformation {
        FileBasicInformation {
            creation_time: WINDOWS_EPOCH_TICKS as i64,
            last_access_time: WINDOWS_EPOCH_TICKS as i64,
            last_write_time: WINDOWS_EPOCH_TICKS as i64,
            change_time: WINDOWS_EPOCH_TICKS as i64,
            file_attributes: attributes,
        }
    }

    #[test]
    fn windows_aliases_and_path_escapes_are_rejected_without_normalizing_unicode() {
        for name in [
            "",
            ".",
            "..",
            ".. ",
            "x.",
            "x ",
            "a/b",
            "a\\b",
            "C:escape",
            "\\\\server",
            "a\0b",
            "*",
            "CON",
            "con.txt",
            "LPT1.log",
            "COM¹",
        ] {
            assert!(validate_name(name).is_err(), "{name:?}");
        }
        for name in [".git", "日本語.txt", "диск 🦀", "e\u{301}", "é", "COM10"] {
            assert!(validate_name(name).is_ok(), "{name:?}");
            assert_eq!(join_name("\\", name).unwrap(), format!("\\{name}"));
        }
        assert_ne!(
            join_name("\\", "e\u{301}").unwrap(),
            join_name("\\", "é").unwrap()
        );
    }

    #[test]
    fn rename_preserves_descendant_inodes_and_invalidates_replaced_open_identity() {
        let mut state = State::new();
        let source = state.node("\\a".into(), true, true).unwrap();
        let child = state.node("\\a\\child".into(), false, true).unwrap();
        let sibling = state.node("\\ab".into(), false, true).unwrap();
        let replaced = state.node("\\dest".into(), false, true).unwrap();
        state.rename_paths("\\a", "\\dest");
        assert_eq!(state.path(source).unwrap(), "\\dest");
        assert_eq!(state.path(child).unwrap(), "\\dest\\child");
        assert_eq!(state.path(sibling).unwrap(), "\\ab");
        assert_eq!(state.path(replaced), Err(Errno::ESTALE));
        assert_eq!(state.paths.get("\\dest"), Some(&source));
        assert_eq!(
            state.node_bytes,
            state
                .nodes
                .values()
                .map(|node| node.path.len())
                .sum::<usize>()
        );
    }

    #[test]
    fn unlink_and_recreate_never_reuse_the_open_inode() {
        let mut state = State::new();
        let old = state.node("\\file".into(), false, true).unwrap();
        state.remove_paths("\\file");
        let fresh = state.node("\\file".into(), false, true).unwrap();
        assert_ne!(old, fresh);
        assert_eq!(state.path(old), Err(Errno::ESTALE));
        assert_eq!(state.path(fresh).unwrap(), "\\file");
    }

    #[test]
    fn directory_batch_validation_consumes_every_record_and_rejects_escapes() {
        let entry = |name: &str| {
            FileInformationClass::Directory(FileDirectoryInformation::new(
                0,
                0,
                0,
                0,
                42,
                FileAttributes::FILE_ATTRIBUTE_NORMAL,
                name.into(),
            ))
        };
        let entries = directory_entries(vec![
            entry("."),
            entry("first"),
            entry("日本語"),
            entry(".."),
        ])
        .unwrap();
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            ["first", "日本語"]
        );
        assert!(directory_entries(vec![entry("good"), entry("..\\escape")]).is_err());
        assert!(directory_entries(vec![FileInformationClass::Basic(basic(
            FileAttributes::empty()
        ))])
        .is_err());
    }

    #[test]
    fn attributes_project_readonly_and_reject_impossible_sizes_and_reparse_points() {
        let mut standard = FileStandardInformation {
            allocation_size: 8192,
            end_of_file: 6_000_000_000,
            number_of_links: 1,
            delete_pending: Boolean::False,
            directory: Boolean::False,
        };
        let attr = attributes(
            17,
            &basic(FileAttributes::FILE_ATTRIBUTE_NORMAL),
            &standard,
            DriveMode::ReadWrite,
        )
        .unwrap();
        assert_eq!(attr.size, 6_000_000_000);
        assert_eq!(attr.blocks, 16);
        assert_eq!(attr.perm, 0o600);
        assert_eq!(
            attributes(
                17,
                &basic(FileAttributes::FILE_ATTRIBUTE_READONLY),
                &standard,
                DriveMode::ReadWrite
            )
            .unwrap()
            .perm,
            0o400
        );
        assert_eq!(
            attributes(
                17,
                &basic(FileAttributes::empty()),
                &standard,
                DriveMode::ReadOnly
            )
            .unwrap()
            .perm,
            0o400
        );
        assert_eq!(
            attributes(
                17,
                &basic(FileAttributes::FILE_ATTRIBUTE_REPARSE_POINT),
                &standard,
                DriveMode::ReadWrite
            ),
            Err(Errno::ELOOP)
        );
        standard.end_of_file = -1;
        assert!(attributes(
            17,
            &basic(FileAttributes::empty()),
            &standard,
            DriveMode::ReadWrite
        )
        .is_err());
    }

    #[test]
    fn offsets_and_timestamps_preserve_large_and_pre_unix_values() {
        assert!(check_offset(8_000_000_000, 256 * 1024).is_ok());
        assert_eq!(check_offset(i64::MAX as u64, 1), Err(Errno::EFBIG));
        assert_eq!(check_offset(u64::MAX, 1), Err(Errno::EFBIG));
        for time in [
            UNIX_EPOCH,
            UNIX_EPOCH - Duration::from_secs(86400),
            UNIX_EPOCH + Duration::new(1_800_000_000, 123_456_700),
        ] {
            assert_eq!(unix_time(windows_time(time).unwrap()).unwrap(), time);
        }
        assert_eq!(windows_time(unix_time(0).unwrap()), Err(Errno::EINVAL));
        assert_eq!(unix_time(-1), Err(Errno::EIO));
    }

    #[test]
    fn policies_and_client_statuses_preserve_real_failures() {
        assert!(open_access(libc::O_RDONLY, false, DriveMode::ReadOnly).is_ok());
        for flags in [libc::O_WRONLY, libc::O_RDWR, libc::O_RDONLY | libc::O_TRUNC] {
            assert_eq!(
                open_access(flags, false, DriveMode::ReadOnly),
                Err(Errno::EROFS)
            );
        }
        assert_eq!(status(NtStatus::NOT_SUPPORTED), Err(Errno::EOPNOTSUPP));
        assert_eq!(status(NtStatus::SHARING_VIOLATION), Err(Errno::EBUSY));
        assert_eq!(status(NtStatus::DISK_FULL), Err(Errno::ENOSPC));
        assert_eq!(status(NtStatus::NO_MORE_FILES), Err(Errno::EIO));
        assert_eq!(status(NtStatus::END_OF_FILE), Err(Errno::EIO));
    }

    #[test]
    fn capacity_checks_geometry_and_signed_remote_values() {
        let value = |total, free, sectors, bytes| {
            FileSystemInformationClass::FileFsSizeInformation(FileFsSizeInformation {
                total_alloc_units: total,
                available_alloc_units: free,
                sectors_per_alloc_unit: sectors,
                bytes_per_sector: bytes,
            })
        };
        assert_eq!(
            capacity(value(1_000_000, 500_000, 8, 512)).unwrap(),
            (1_000_000, 500_000, 500_000, 4096)
        );
        assert!(capacity(value(-1, 0, 8, 512)).is_err());
        assert!(capacity(value(1, 2, 8, 512)).is_err());
        assert!(capacity(value(1, 0, u32::MAX, 512)).is_err());
        assert!(capacity(value(1, 0, 0, 512)).is_err());
    }

    #[test]
    fn short_io_is_preserved_and_false_write_acknowledgments_are_rejected() {
        let header = |io_status| DeviceIoResponse {
            device_id: 7,
            completion_id: 19,
            io_status,
        };
        let write = |length, io_status| DeviceWriteResponse {
            device_io_reply: header(io_status),
            length,
        };
        assert_eq!(write_completion(write(3, NtStatus::SUCCESS), 8), Ok(3));
        assert_eq!(
            write_completion(write(0, NtStatus::SUCCESS), 8),
            Err(Errno::EIO)
        );
        assert_eq!(
            write_completion(write(9, NtStatus::SUCCESS), 8),
            Err(Errno::EIO)
        );
        assert_eq!(
            write_completion(write(8, NtStatus::DISK_FULL), 8),
            Err(Errno::ENOSPC)
        );
        let read = |read_data, io_status| DeviceReadResponse {
            device_io_reply: header(io_status),
            read_data,
        };
        assert_eq!(
            read_completion(read(vec![1, 2, 3], NtStatus::SUCCESS), 8).unwrap(),
            [1, 2, 3]
        );
        assert!(read_completion(read(vec![0; 9], NtStatus::SUCCESS), 8).is_err());
        assert!(read_completion(read(vec![1], NtStatus::END_OF_FILE), 8).is_err());
        assert_eq!(
            read_completion(read(Vec::new(), NtStatus::END_OF_FILE), 8).unwrap(),
            Vec::<u8>::new()
        );
        assert_eq!(
            read_completion(read(Vec::new(), NtStatus::ACCESS_DENIED), 8),
            Err(Errno::EACCES)
        );
    }

    #[test]
    fn metadata_budget_keeps_referenced_nodes_and_reclaims_forgotten_ones() {
        let mut state = State::new();
        let mut victim = 0;
        for index in 1..MAX_NODES {
            let inode = state.node(format!("\\{index:08}"), false, true).unwrap();
            if index == 1 {
                victim = inode;
            }
        }
        assert_eq!(
            state.node("\\overflow".into(), false, true),
            Err(Errno::ENOSPC)
        );
        assert!(state.path(victim).is_ok());
        state.forget(victim, 1);
        let fresh = state.node("\\new".into(), false, true).unwrap();
        assert_ne!(fresh, victim);
        assert_eq!(state.path(victim), Err(Errno::ESTALE));
        assert_eq!(state.nodes.len(), MAX_NODES);
        assert!(state.node_bytes <= MAX_NAMES_BYTES);
    }

    #[test]
    fn rename_checks_descendant_path_limits_before_mutating_the_namespace() {
        let mut state = State::new();
        state.node("\\s".into(), true, true).unwrap();
        let path = format!("\\s{}", "\\x".repeat((MAX_PATH_UNITS - 2) / 2));
        let inode = state.node(path.clone(), false, true).unwrap();
        assert!(state.check_rename("\\s", "\\t").is_ok());
        assert_eq!(
            state.check_rename("\\s", "\\longer"),
            Err(Errno::ENAMETOOLONG)
        );
        assert_eq!(state.path(inode).unwrap(), path);
    }

    #[test]
    fn readonly_changes_keep_normal_exclusive_and_preserve_other_dos_attributes() {
        let mut attributes = FileAttributes::FILE_ATTRIBUTE_NORMAL;
        readonly_attributes(&mut attributes, true);
        assert_eq!(attributes, FileAttributes::FILE_ATTRIBUTE_READONLY);
        readonly_attributes(&mut attributes, false);
        assert_eq!(attributes, FileAttributes::FILE_ATTRIBUTE_NORMAL);
        attributes = FileAttributes::FILE_ATTRIBUTE_HIDDEN | FileAttributes::FILE_ATTRIBUTE_ARCHIVE;
        readonly_attributes(&mut attributes, true);
        readonly_attributes(&mut attributes, false);
        assert_eq!(
            attributes,
            FileAttributes::FILE_ATTRIBUTE_HIDDEN | FileAttributes::FILE_ATTRIBUTE_ARCHIVE
        );
        assert!(validate_name("CON .txt").is_err());
        assert!(validate_name("CLOCK$").is_err());
    }

    #[test]
    fn namespace_aliases_cannot_select_an_overwrite_disposition() {
        let entry = |name: &str| {
            FileInformationClass::Directory(FileDirectoryInformation::new(
                0,
                0,
                0,
                0,
                1,
                FileAttributes::FILE_ATTRIBUTE_NORMAL,
                name.into(),
            ))
        };
        let entries = vec![entry("file"), entry("Long File.txt")];
        let exact = exact_directory_match(&entries, "file").unwrap();
        let alias = exact_directory_match(&entries, "FILE").unwrap();
        let short_alias = exact_directory_match(&entries, "LONGFI~1.TXT").unwrap();
        assert!(exact);
        assert!(!alias);
        assert!(!short_alias);
        assert_eq!(
            create_disposition(exact, false, libc::O_WRONLY | libc::O_TRUNC),
            CreateDisposition::FILE_OPEN
        );
        for missing in [alias, short_alias] {
            assert_eq!(
                create_disposition(missing, false, libc::O_WRONLY | libc::O_TRUNC),
                CreateDisposition::FILE_CREATE
            );
            assert_eq!(rename_replacement(missing, 0), Boolean::False);
        }
        assert_eq!(rename_replacement(exact, 0), Boolean::True);
        assert_eq!(
            rename_replacement(exact, libc::RENAME_NOREPLACE),
            Boolean::False
        );
        assert_eq!(
            create_disposition(exact, false, libc::O_EXCL),
            CreateDisposition::FILE_CREATE
        );
        assert_eq!(
            create_disposition(exact, true, 0),
            CreateDisposition::FILE_CREATE
        );

        // A case-sensitive client can expose both exact spellings independently.
        let entries = vec![entry("file"), entry("FILE")];
        let mut state = State::new();
        for name in ["file", "FILE"] {
            assert!(exact_directory_match(&entries, name).unwrap());
            state
                .node(join_name("\\", name).unwrap(), false, true)
                .unwrap();
        }
        assert_ne!(state.paths["\\file"], state.paths["\\FILE"]);
        assert!(!exact_directory_match(&entries, "File").unwrap());
    }

    #[test]
    fn missing_initial_namespace_query_allows_exclusive_creation() {
        for completion in [NtStatus::NO_SUCH_FILE, NtStatus::NO_MORE_FILES] {
            let exact = namespace_query_has_entries(completion).unwrap();
            assert!(!exact);
            assert_eq!(
                create_disposition(exact, false, libc::O_CREAT | libc::O_TRUNC),
                CreateDisposition::FILE_CREATE
            );
        }
        assert_eq!(namespace_query_has_entries(NtStatus::SUCCESS), Ok(true));
        assert_eq!(
            namespace_query_has_entries(NtStatus::ACCESS_DENIED),
            Err(Errno::EACCES)
        );
        assert_eq!(
            namespace_query_has_entries(NtStatus::NOT_SUPPORTED),
            Err(Errno::EOPNOTSUPP)
        );
    }

    #[test]
    fn unicode_directory_entries_preserve_full_windows_component_length() {
        let name = "界".repeat(255);
        assert_eq!(name.encode_utf16().count(), 255);
        assert_eq!(name.len(), MAX_NAME_BYTES);
        assert!(component(OsStr::new(&name)).is_ok());
        let entry = |name: String| {
            FileInformationClass::Directory(FileDirectoryInformation::new(
                0,
                0,
                0,
                0,
                1,
                FileAttributes::FILE_ATTRIBUTE_NORMAL,
                name,
            ))
        };
        let wire = vec![
            entry("before".into()),
            entry(name.clone()),
            entry("after".into()),
        ];
        assert!(exact_directory_match(&wire, &name).unwrap());
        let decoded = directory_entries(wire).unwrap();
        assert_eq!(
            decoded.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            ["before", &name, "after"]
        );
        assert_eq!(join_name("\\", &name).unwrap(), format!("\\{name}"));
        assert_eq!(validate_name(&"界".repeat(256)), Err(Errno::ENAMETOOLONG));
        assert!(validate_name(&format!("{}x", "🦀".repeat(127))).is_ok());
        assert_eq!(validate_name(&"🦀".repeat(128)), Err(Errno::ENAMETOOLONG));
    }

    #[test]
    fn close_flush_policy_does_not_require_write_access_for_readers() {
        for flags in [
            libc::O_RDONLY,
            libc::O_RDONLY | libc::O_APPEND,
            libc::O_RDONLY | libc::O_NONBLOCK,
        ] {
            assert!(!close_needs_flush(flags));
            let access = open_access(flags, false, DriveMode::ReadOnly).unwrap();
            assert!(!access.contains(DesiredAccess::FILE_WRITE_DATA_OR_FILE_ADD_FILE));
            assert!(!access.contains(DesiredAccess::FILE_APPEND_DATA_OR_FILE_ADD_SUBDIRECTORY));
        }
        for flags in [
            libc::O_WRONLY,
            libc::O_RDWR,
            libc::O_WRONLY | libc::O_APPEND,
        ] {
            assert!(close_needs_flush(flags));
        }
    }

    #[test]
    fn append_and_truncate_never_share_a_positional_write_handle() {
        for flags in [
            libc::O_WRONLY | libc::O_APPEND,
            libc::O_RDWR | libc::O_APPEND | libc::O_TRUNC,
        ] {
            let access = open_access(flags, false, DriveMode::ReadWrite).unwrap();
            assert!(access.contains(DesiredAccess::FILE_APPEND_DATA_OR_FILE_ADD_SUBDIRECTORY));
            assert!(!access.contains(DesiredAccess::FILE_WRITE_DATA_OR_FILE_ADD_FILE));
            // Every short-write continuation remains native append, without a stale EOF query.
            assert_eq!(write_offset(flags, 8_000_000_000), u64::MAX);
            assert_eq!(write_offset(flags, 8_000_000_003), u64::MAX);
        }
        let access =
            open_access(libc::O_WRONLY | libc::O_TRUNC, false, DriveMode::ReadWrite).unwrap();
        assert!(access.contains(DesiredAccess::FILE_WRITE_DATA_OR_FILE_ADD_FILE));
        assert!(!access.contains(DesiredAccess::FILE_APPEND_DATA_OR_FILE_ADD_SUBDIRECTORY));
        assert_eq!(write_offset(libc::O_WRONLY, 8_000_000_003), 8_000_000_003);
    }

    #[test]
    fn positional_offsets_keep_signed_bounds_separate_from_the_append_sentinel() {
        let last = i64::MAX as u64;
        for (offset, length) in [(0, 0), (0, last), (last - 4, 4), (last, 0)] {
            assert_eq!(check_offset(offset, length), Ok(()));
            assert_eq!(write_offset(libc::O_WRONLY, offset), offset);
            assert_eq!(
                write_offset(libc::O_WRONLY | libc::O_APPEND, offset),
                u64::MAX
            );
        }
        for (offset, length) in [
            (last, 1),
            (last - 4, 5),
            (last + 1, 0),
            (u64::MAX, 0),
            (u64::MAX, 1),
            (1, u64::MAX),
        ] {
            assert_eq!(check_offset(offset, length), Err(Errno::EFBIG));
        }
    }

    #[tokio::test]
    async fn unknown_append_support_rejects_open_and_create_before_remote_mutations() {
        let fs = DriveFilesystem::new(
            Session::new_for_test(),
            7,
            DriveMode::ReadWrite,
            tokio::runtime::Handle::current(),
        );
        let mut state = State::new();
        let inode = state.node("\\existing".into(), false, true).unwrap();
        for flags in [
            libc::O_WRONLY | libc::O_APPEND,
            libc::O_RDWR | libc::O_APPEND | libc::O_TRUNC,
        ] {
            assert_eq!(
                fs.open_file(&mut state, inode, flags, false).await,
                Err(Errno::EOPNOTSUPP)
            );
        }
        for flags in [
            libc::O_WRONLY | libc::O_APPEND | libc::O_CREAT,
            libc::O_RDWR | libc::O_APPEND | libc::O_CREAT | libc::O_TRUNC,
            libc::O_WRONLY | libc::O_APPEND | libc::O_CREAT | libc::O_EXCL,
        ] {
            assert_eq!(
                fs.create_file(&mut state, 1, "new", 0o600, NewEntry::OpenFile(flags))
                    .await
                    .err(),
                Some(Errno::EOPNOTSUPP)
            );
        }
        // This disconnected session rejects any actual remote open with ENODEV.
        // Nonappend controls prove the append errors precede remote operations,
        // including create and the separate O_TRUNC handle.
        assert_eq!(
            fs.open_file(&mut state, inode, libc::O_WRONLY | libc::O_TRUNC, false)
                .await,
            Err(Errno::ENODEV)
        );
        assert_eq!(
            fs.create_file(
                &mut state,
                1,
                "new",
                0o600,
                NewEntry::OpenFile(libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL),
            )
            .await
            .err(),
            Some(Errno::ENODEV)
        );
        assert_eq!(state.path(inode).unwrap(), "\\existing");
        assert_eq!(state.nodes.len(), 2);
        assert_eq!(state.paths.len(), 2);
        assert!(state.handles.is_empty());
        assert!(state.locks.is_empty());
    }

    #[test]
    fn rejected_lock_changes_preserve_every_acknowledged_range() {
        let first = LockRange {
            start: 0,
            end: 9,
            exclusive: true,
        };
        let second = LockRange {
            start: 100,
            end: 109,
            exclusive: true,
        };
        let mut ranges = vec![first];
        assert_eq!(
            record_lock_reply(&mut ranges, second, NtStatus::LOCK_NOT_GRANTED),
            Err(Errno::EAGAIN)
        );
        assert_eq!(ranges, [first]);
        record_lock_reply(&mut ranges, second, NtStatus::SUCCESS).unwrap();
        assert_eq!(ranges, [first, second]);
        assert_eq!(
            record_unlock_reply(&mut ranges, &[first], NtStatus::ACCESS_DENIED),
            Err(Errno::EACCES)
        );
        assert_eq!(ranges, [first, second]);
        record_unlock_reply(&mut ranges, &[first], NtStatus::SUCCESS).unwrap();
        assert_eq!(ranges, [second]);
    }

    #[test]
    fn lock_owner_routing_preserves_descriptor_access_outside_locked_ranges() {
        let shared = [LockRange {
            start: 0,
            end: 9,
            exclusive: false,
        }];
        let exclusive = [LockRange {
            start: 0,
            end: 9,
            exclusive: true,
        }];
        let readonly = || {
            Some(LockIo {
                id: 22,
                flags: libc::O_RDONLY,
                ranges: &shared,
            })
        };
        let writeonly = || {
            Some(LockIo {
                id: 33,
                flags: libc::O_WRONLY,
                ranges: &exclusive,
            })
        };
        let readwrite = || {
            Some(LockIo {
                id: 44,
                flags: libc::O_RDWR,
                ranges: &exclusive,
            })
        };
        assert_eq!(
            select_io_handle(11, libc::O_RDWR, readonly(), 100, 4, true),
            Ok(11)
        );
        assert_eq!(
            select_io_handle(11, libc::O_RDWR, readonly(), 10, 4, true),
            Ok(11)
        );
        assert_eq!(
            select_io_handle(11, libc::O_RDONLY, writeonly(), 100, 4, false),
            Ok(11)
        );
        assert_eq!(
            select_io_handle(11, libc::O_RDWR, readonly(), 2, 4, false),
            Ok(22)
        );
        assert_eq!(
            select_io_handle(11, libc::O_RDWR, readwrite(), 2, 4, true),
            Ok(44)
        );
        assert_eq!(
            select_io_handle(11, libc::O_RDONLY, readwrite(), 2, 4, false),
            Ok(44)
        );
        assert_eq!(
            select_io_handle(11, libc::O_RDWR, readonly(), 2, 4, true),
            Err(Errno::EOPNOTSUPP)
        );
        assert_eq!(
            select_io_handle(11, libc::O_RDONLY, writeonly(), 2, 4, false),
            Err(Errno::EOPNOTSUPP)
        );
        assert_eq!(
            select_io_handle(11, libc::O_RDONLY, None, 100, 4, true),
            Err(Errno::EBADF)
        );
        assert_eq!(
            select_io_handle(11, libc::O_WRONLY, None, 100, 4, false),
            Err(Errno::EBADF)
        );
        assert_eq!(
            select_io_handle(11, libc::O_RDWR, readonly(), 2, 0, true),
            Ok(11)
        );
    }

    #[test]
    fn lock_routing_never_turns_append_into_a_positional_write() {
        let ranges = [LockRange {
            start: 0,
            end: 99,
            exclusive: true,
        }];
        let flags = libc::O_WRONLY | libc::O_APPEND;
        for offset in [0, 1_000_000, i64::MAX as u64 - 4, u64::MAX] {
            let positional = Some(LockIo {
                id: 22,
                flags: libc::O_WRONLY,
                ranges: &ranges,
            });
            assert_eq!(
                select_io_handle(11, flags, positional, offset, 4, true),
                Err(Errno::EOPNOTSUPP)
            );
            let append = Some(LockIo {
                id: 33,
                flags,
                ranges: &ranges,
            });
            assert_eq!(select_io_handle(11, flags, append, offset, 4, true), Ok(33));
        }
    }

    #[test]
    fn remote_hardlink_aliases_cannot_be_destructively_opened_without_identity() {
        assert_eq!(
            check_truncate_identity(libc::O_WRONLY | libc::O_TRUNC, 2),
            Err(Errno::EOPNOTSUPP)
        );
        assert_eq!(
            check_truncate_identity(libc::O_RDWR | libc::O_TRUNC | libc::O_APPEND, 3),
            Err(Errno::EOPNOTSUPP)
        );
        assert!(check_truncate_identity(libc::O_WRONLY | libc::O_TRUNC, 1).is_ok());
        assert!(check_truncate_identity(libc::O_RDONLY, 2).is_ok());
        assert!(check_truncate_identity(libc::O_WRONLY | libc::O_APPEND, 2).is_ok());
    }

    #[test]
    fn ordinary_copy_modes_are_masked_and_owner_write_changes_real_readonly() {
        let standard = FileStandardInformation {
            allocation_size: 4096,
            end_of_file: 10,
            number_of_links: 1,
            delete_pending: Boolean::False,
            directory: Boolean::False,
        };
        for (requested, expected, readonly) in [
            (0o644, 0o600, false),
            (0o444, 0o400, true),
            (0o666, 0o600, false),
        ] {
            let projected = project_mode(requested, false).unwrap();
            assert_eq!(projected, expected);
            let mut basic = basic(FileAttributes::FILE_ATTRIBUTE_NORMAL);
            readonly_attributes(&mut basic.file_attributes, projected & 0o200 == 0);
            assert_eq!(
                basic
                    .file_attributes
                    .contains(FileAttributes::FILE_ATTRIBUTE_READONLY),
                readonly
            );
            let attr = attributes(7, &basic, &standard, DriveMode::ReadWrite).unwrap();
            assert_eq!(attr.perm, expected);
            assert_eq!(attr.perm & 0o077, 0);
        }
        assert_eq!(project_mode(0o755, true), Ok(0o700));
        assert_eq!(project_mode(0o777, true), Ok(0o700));
        for mode in [0o000, 0o200, 0o744, 0o4644, 0o2644, 0o1644] {
            assert_eq!(project_mode(mode, false), Err(Errno::EOPNOTSUPP));
        }
        assert_eq!(project_mode(0o644, true), Err(Errno::EOPNOTSUPP));
        assert_eq!(project_mode(0o555, true), Err(Errno::EOPNOTSUPP));
        // Explicit EOF/set_len paths use this guard even when no O_TRUNC open
        // occurred; detached handles with no remaining links remain editable.
        assert_eq!(
            check_truncate_identity(libc::O_TRUNC, 2),
            Err(Errno::EOPNOTSUPP)
        );
        assert!(check_truncate_identity(libc::O_TRUNC, 0).is_ok());
    }
}
