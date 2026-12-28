use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use ironrdp_core::impl_as_any;
use ironrdp_pdu::rdp::server_error_info::{ErrorInfo, ProtocolIndependentCode};
use ironrdp_pdu::PduResult;
use ironrdp_rdpdr::pdu::efs::*;
use ironrdp_server::{
    RdpdrServerBackend, RdpdrServerFactory, RdpdrServerMessage, ServerEvent, ServerEventSender,
};
use tokio::sync::{mpsc, oneshot, Notify};

use super::mount::MountService;
use super::DriveMode;

const MAX_PENDING: usize = 64;
const NORMAL_PENDING: usize = MAX_PENDING - 1;
const MAX_OPEN_HANDLES: usize = 512;
const CLOSE_RESERVATION: usize = 32;
const MAX_BUFFERED: usize = 16 * 1024 * 1024;
const MAX_CHUNK: u32 = 256 * 1024;
const MAX_MESSAGE: usize = MAX_CHUNK as usize + 64 * 1024;
const MAX_DEVICES: usize = 64;
const MAX_PATH_BYTES: usize = 64 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

type Answer = Result<Reply, RequestError>;
type AnswerReceiver = oneshot::Receiver<Answer>;
type OpenAnswer = Result<OpenReply, RequestError>;
type CloseAnswer = Result<DeviceCloseResponse, RequestError>;

#[derive(Debug)]
pub(crate) enum Reply {
    Read(DeviceReadResponse),
    Write(DeviceWriteResponse),
    Flush(DeviceFlushBuffersResponse),
    QueryInformation(ClientDriveQueryInformationResponse),
    SetInformation(ClientDriveSetInformationResponse),
    QueryDirectory(ClientDriveQueryDirectoryResponse),
    QueryVolume(ClientDriveQueryVolumeInformationResponse),
    LockControl(ClientDriveLockControlResponse),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RequestError {
    Disconnected,
    Timeout,
    Busy,
    Unsupported,
    InvalidResponse,
}

impl RequestError {
    pub(crate) fn errno(&self) -> i32 {
        match self {
            Self::Disconnected => libc::ENODEV,
            Self::Timeout => libc::ETIMEDOUT,
            Self::Busy => libc::EAGAIN,
            Self::Unsupported => libc::EOPNOTSUPP,
            Self::InvalidResponse => libc::EIO,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Device {
    pub(crate) id: u32,
    pub(crate) name: String,
}

#[derive(Debug)]
pub(crate) struct OpenReply {
    pub(crate) response: DeviceCreateResponse,
    /// Present exactly when the client's Create completed with STATUS_SUCCESS.
    pub(crate) handle: Option<RemoteHandle>,
}

/// Unique local ownership of a client FileId. Dropping the owner only queues
/// cleanup; the session retains its handle charge until Close is confirmed.
#[derive(Debug)]
pub(crate) struct RemoteHandle {
    session: Session,
    key: HandleKey,
    released: bool,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct HandleKey {
    device_id: u32,
    epoch: u64,
    file_id: u32,
}

#[derive(Debug, Default)]
struct HandleRecord {
    close_deadline: Option<tokio::time::Instant>,
    answer: Option<oneshot::Sender<CloseAnswer>>,
}

#[derive(Debug)]
enum Waiter {
    Reply(oneshot::Sender<Answer>),
    Open(oneshot::Sender<OpenAnswer>),
}

impl Waiter {
    fn is_closed(&self) -> bool {
        match self {
            Self::Reply(answer) => answer.is_closed(),
            Self::Open(answer) => answer.is_closed(),
        }
    }

    fn fail(self, error: RequestError) {
        match self {
            Self::Reply(answer) => {
                let _ = answer.send(Err(error));
            }
            Self::Open(answer) => {
                let _ = answer.send(Err(error));
            }
        }
    }
}

/// The unscoped session belongs to the backend and mount manager. Each mounted
/// filesystem must use `for_device`, so a reused DeviceId cannot revive old FUSE
/// handles or let a retiring worker send requests to a newly attached drive.
#[derive(Clone, Debug)]
pub(crate) struct Session {
    inner: Arc<SessionInner>,
    device: Option<(u32, u64)>,
}

#[derive(Debug)]
struct SessionInner {
    state: Mutex<State>,
    sender: Option<mpsc::UnboundedSender<ServerEvent>>,
    timeout: Duration,
    wake_cleanup: Arc<Notify>,
}

#[derive(Debug, Default)]
struct State {
    closed: bool,
    backend_alive: bool,
    append_supported: bool,
    devices: HashMap<u32, u64>,
    next_epoch: u64,
    next_request: u64,
    pending: HashMap<u64, Pending>,
    completions: HashMap<u32, u64>,
    reserved: usize,
    normal_pending: usize,
    pending_creates: usize,
    handles: HashMap<HandleKey, HandleRecord>,
    cleanup_queue: VecDeque<HandleKey>,
    cleanup_in_flight: Option<u64>,
}

#[derive(Debug)]
struct Pending {
    device_id: u32,
    epoch: u64,
    expected: Expected,
    completion_id: Option<u32>,
    answer: Option<Waiter>,
    reserved: usize,
    finished: bool,
    deadline: tokio::time::Instant,
    create_charge: bool,
    cleanup: Option<HandleKey>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind {
    Create,
    Close,
    Read,
    Write,
    Flush,
    QueryInformation,
    SetInformation,
    QueryDirectory,
    QueryVolume,
    LockControl,
}

#[derive(Clone, Copy, Debug)]
struct Expected {
    kind: Kind,
    length: usize,
    reserved: usize,
}

impl Expected {
    fn for_message(message: &RdpdrServerMessage) -> Result<(u32, Self), RequestError> {
        use RdpdrServerMessage as Message;
        let chunk = MAX_CHUNK as usize;
        let (device_id, kind, length, outgoing) = match message {
            Message::Create {
                device_id, path, ..
            } => (*device_id, Kind::Create, 0, path_bytes(path)?),
            Message::Read {
                device_id,
                length,
                offset,
                ..
            } => {
                if *length > MAX_CHUNK || offset.checked_add(u64::from(*length)).is_none() {
                    return Err(RequestError::InvalidResponse);
                }
                (*device_id, Kind::Read, *length as usize, 0)
            }
            Message::Write {
                device_id,
                data,
                offset,
                ..
            } => {
                if data.len() > chunk
                    || (*offset != u64::MAX && offset.checked_add(data.len() as u64).is_none())
                {
                    return Err(RequestError::InvalidResponse);
                }
                (*device_id, Kind::Write, data.len(), data.len())
            }
            Message::Close { device_id, .. } => (*device_id, Kind::Close, 0, 0),
            Message::FlushBuffers { device_id, .. } => (*device_id, Kind::Flush, 0, 0),
            Message::QueryInformation { device_id, .. } => {
                (*device_id, Kind::QueryInformation, chunk, 0)
            }
            Message::SetInformation {
                device_id,
                set_buffer,
                ..
            } => {
                let size = set_buffer.size();
                if size > chunk {
                    return Err(RequestError::InvalidResponse);
                }
                (*device_id, Kind::SetInformation, size, size)
            }
            Message::QueryDirectory {
                device_id, path, ..
            } => (*device_id, Kind::QueryDirectory, chunk, path_bytes(path)?),
            Message::QueryVolumeInformation { device_id, .. } => {
                (*device_id, Kind::QueryVolume, chunk, 0)
            }
            Message::LockControl {
                device_id, locks, ..
            } => {
                let size = locks
                    .len()
                    .checked_mul(16)
                    .ok_or(RequestError::InvalidResponse)?;
                if size > chunk
                    || locks
                        .iter()
                        .any(|lock| lock.offset.checked_add(lock.length).is_none())
                {
                    return Err(RequestError::InvalidResponse);
                }
                (*device_id, Kind::LockControl, 0, size)
            }
            // No filesystem operation uses these, and Reply deliberately has no
            // misleading success variant for unsupported security/IOCTL/watches.
            Message::NotifyChangeDirectory { .. }
            | Message::QuerySecurity { .. }
            | Message::SetSecurity { .. }
            | Message::DeviceControl { .. } => return Err(RequestError::InvalidResponse),
        };
        let incoming = match kind {
            Kind::Read | Kind::QueryInformation | Kind::QueryDirectory | Kind::QueryVolume => {
                length
            }
            _ => 32,
        };
        Ok((
            device_id,
            Self {
                kind,
                length,
                reserved: outgoing.max(incoming).max(32),
            },
        ))
    }
}

fn path_bytes(path: &str) -> Result<usize, RequestError> {
    if path.contains('\0') || path.len() > MAX_PATH_BYTES {
        return Err(RequestError::InvalidResponse);
    }
    let bytes = (path.encode_utf16().count() + 1) * 2;
    if bytes > MAX_PATH_BYTES {
        return Err(RequestError::InvalidResponse);
    }
    Ok(bytes)
}

impl State {
    fn remove(&mut self, id: u64) -> Option<Pending> {
        let pending = self.pending.remove(&id)?;
        self.reserved -= pending.reserved;
        if pending.cleanup.is_none() {
            self.normal_pending -= 1;
        } else if self.cleanup_in_flight == Some(id) {
            self.cleanup_in_flight = None;
        }
        if pending.create_charge {
            self.pending_creates -= 1;
        }
        if let Some(completion) = pending.completion_id {
            self.completions.remove(&completion);
        }
        Some(pending)
    }

    fn fail(&mut self, id: u64, error: RequestError) {
        if let Some(mut pending) = self.remove(id) {
            if let Some(answer) = pending.answer.take() {
                answer.fail(error);
            }
        }
    }

    fn finish(&mut self, id: u64) -> Option<Waiter> {
        let pending = self.pending.get_mut(&id)?;
        if let Some(completion) = pending.completion_id.take() {
            self.completions.remove(&completion);
        }
        pending.finished = true;
        pending.answer.take()
    }

    fn stop_devices(&mut self, ids: Option<&[u32]>) {
        self.devices
            .retain(|id, _| ids.is_some_and(|ids| !ids.contains(id)));
        self.handles.retain(|key, handle| {
            if ids.is_some_and(|ids| !ids.contains(&key.device_id)) {
                return true;
            }
            if let Some(answer) = handle.answer.take() {
                let _ = answer.send(Err(RequestError::Disconnected));
            }
            false
        });
        self.cleanup_queue
            .retain(|key| ids.is_some_and(|ids| !ids.contains(&key.device_id)));
        // Queued events still own their payloads. Device removal releases handle
        // charges, but must not turn canceled writes into an unbounded queue.
        let completions = &mut self.completions;
        let reserved = &mut self.reserved;
        let normal_pending = &mut self.normal_pending;
        let pending_creates = &mut self.pending_creates;
        let cleanup_in_flight = &mut self.cleanup_in_flight;
        self.pending.retain(|id, pending| {
            if ids.is_some_and(|ids| !ids.contains(&pending.device_id)) {
                return true;
            }
            if let Some(answer) = pending.answer.take() {
                answer.fail(RequestError::Disconnected);
            }
            if pending.create_charge {
                *pending_creates -= 1;
                pending.create_charge = false;
            }
            if pending.completion_id.is_some() || pending.finished {
                if let Some(completion) = pending.completion_id {
                    completions.remove(&completion);
                }
                *reserved -= pending.reserved;
                if pending.cleanup.is_none() {
                    *normal_pending -= 1;
                } else if *cleanup_in_flight == Some(*id) {
                    *cleanup_in_flight = None;
                }
                false
            } else {
                true
            }
        });
    }

    fn fail_waiters(&mut self) {
        for pending in self.pending.values_mut() {
            if let Some(answer) = pending.answer.take() {
                answer.fail(RequestError::Disconnected);
            }
        }
        for handle in self.handles.values_mut() {
            if let Some(answer) = handle.answer.take() {
                let _ = answer.send(Err(RequestError::Disconnected));
            }
        }
    }

    fn next_deadline(&self) -> Option<tokio::time::Instant> {
        self.pending
            .values()
            .filter(|pending| {
                !pending.finished
                    && self.devices.get(&pending.device_id) == Some(&pending.epoch)
                    && (pending.cleanup.is_some()
                        || (pending.expected.kind == Kind::Create
                            && pending.completion_id.is_some()))
            })
            .map(|pending| pending.deadline)
            .chain(
                self.handles
                    .values()
                    .filter_map(|handle| handle.close_deadline),
            )
            .min()
    }
}

impl Drop for SessionInner {
    fn drop(&mut self) {
        self.wake_cleanup.notify_one();
    }
}

impl Session {
    fn new(sender: Option<mpsc::UnboundedSender<ServerEvent>>) -> Self {
        Self::with_timeout(sender, REQUEST_TIMEOUT)
    }

    fn with_timeout(sender: Option<mpsc::UnboundedSender<ServerEvent>>, timeout: Duration) -> Self {
        let connected = sender.is_some();
        let session = Self {
            inner: Arc::new(SessionInner {
                state: Mutex::new(State {
                    backend_alive: true,
                    ..State::default()
                }),
                sender,
                timeout,
                wake_cleanup: Arc::new(Notify::new()),
            }),
            device: None,
        };
        if connected {
            // Exactly one worker owns cleanup, irrespective of how many FUSE
            // handles drop. Factories run on the RDP runtime.
            tokio::runtime::Handle::current().spawn(cleanup_worker(
                Arc::downgrade(&session.inner),
                Arc::clone(&session.inner.wake_cleanup),
            ));
        }
        session
    }

    #[cfg(test)]
    pub(crate) fn new_for_test() -> Self {
        Self::new(None)
    }

    #[cfg(test)]
    pub(crate) fn activate_for_test(&self, id: u32) -> bool {
        self.activate(id)
    }

    #[cfg(test)]
    pub(crate) fn remove_devices_for_test(&self, ids: &[u32]) {
        self.remove_devices(ids);
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn for_device(&self, id: u32) -> Self {
        if self.device.is_some() {
            return Self {
                inner: Arc::clone(&self.inner),
                device: Some(
                    self.device
                        .filter(|(bound, _)| *bound == id)
                        .unwrap_or((id, 0)),
                ),
            };
        }
        let epoch = self.state().devices.get(&id).copied().unwrap_or(0);
        Self {
            inner: Arc::clone(&self.inner),
            device: Some((id, epoch)),
        }
    }

    pub(crate) fn is_closed(&self) -> bool {
        let state = self.state();
        state.closed
            || self
                .device
                .is_some_and(|(id, epoch)| state.devices.get(&id) != Some(&epoch))
    }

    pub(crate) fn supports_append(&self) -> bool {
        let state = self.state();
        !state.closed
            && state.append_supported
            && self
                .device
                .is_none_or(|(id, epoch)| state.devices.get(&id) == Some(&epoch))
    }

    pub(crate) fn is_device_active(&self, id: u32) -> bool {
        let state = self.state();
        !state.closed
            && state.devices.get(&id).is_some_and(|epoch| {
                self.device
                    .is_none_or(|(bound, expected)| bound == id && expected == *epoch)
            })
    }

    pub(crate) fn max_chunk(&self) -> u32 {
        MAX_CHUNK
    }

    fn activate(&self, id: u32) -> bool {
        let mut state = self.state();
        if state.closed || state.devices.len() >= MAX_DEVICES || state.devices.contains_key(&id) {
            return false;
        }
        let Some(epoch) = state.next_epoch.checked_add(1) else {
            return false;
        };
        state.next_epoch = epoch;
        state.devices.insert(id, epoch);
        true
    }

    fn remove_devices(&self, ids: &[u32]) {
        self.state().stop_devices(Some(ids));
        self.inner.wake_cleanup.notify_one();
    }

    fn reinitialize(&self) {
        let mut state = self.state();
        state.append_supported = false;
        state.stop_devices(None);
        self.inner.wake_cleanup.notify_one();
    }

    fn close(&self) {
        let mut state = self.state();
        if !state.backend_alive {
            return;
        }
        // Backend lifetime is distinct from a redirection fault. No cleanup
        // worker may enqueue a disconnect after this close/send barrier.
        state.backend_alive = false;
        state.closed = true;
        state.devices.clear();
        state.fail_waiters();
        state.pending.clear();
        state.completions.clear();
        state.handles.clear();
        state.cleanup_queue.clear();
        state.cleanup_in_flight = None;
        state.reserved = 0;
        state.normal_pending = 0;
        state.pending_creates = 0;
        self.inner.wake_cleanup.notify_one();
    }

    fn revoke_locked(&self, state: &mut State, reason: &'static str) {
        if state.closed || !state.backend_alive {
            return;
        }
        tracing::error!(
            reason,
            "Drives: revoking connection after uncertain remote handle cleanup"
        );
        state.closed = true;
        state.devices.clear();
        state.fail_waiters();
        // Retain live FileIds and uncertain Create charges until backend close.
        // IronRDP's discard_stale_session_events allowlist excludes Disconnect,
        // and its outgoing backends are dropped before that boundary drain.
        if let Some(sender) = &self.inner.sender {
            let _ = sender.send(ServerEvent::Disconnect(ErrorInfo::ProtocolIndependentCode(
                ProtocolIndependentCode::CloseStackOnDriverFailure,
            )));
        }
        self.inner.wake_cleanup.notify_one();
    }

    fn enqueue(
        &self,
        message: RdpdrServerMessage,
        expected: Expected,
        answer: Option<Waiter>,
        cleanup: Option<HandleKey>,
    ) -> Result<u64, RequestError> {
        let Some((device_id, epoch)) = self.device else {
            return Err(RequestError::Disconnected);
        };
        let mut state = self.state();
        if state.closed || state.devices.get(&device_id) != Some(&epoch) {
            return Err(RequestError::Disconnected);
        }
        if matches!(
            &message,
            RdpdrServerMessage::Write {
                offset: u64::MAX,
                ..
            }
        ) && !state.append_supported
        {
            return Err(RequestError::Unsupported);
        }
        let sender = self
            .inner
            .sender
            .as_ref()
            .ok_or(RequestError::Disconnected)?;
        if cleanup.is_some() {
            if state.cleanup_in_flight.is_some()
                || state.pending.len() >= MAX_PENDING
                || expected.reserved > MAX_BUFFERED.saturating_sub(state.reserved)
            {
                return Err(RequestError::Busy);
            }
        } else if state.normal_pending >= NORMAL_PENDING
            || expected.reserved > (MAX_BUFFERED - CLOSE_RESERVATION).saturating_sub(state.reserved)
        {
            return Err(RequestError::Busy);
        }
        let create_charge = expected.kind == Kind::Create;
        if create_charge && state.pending_creates + state.handles.len() >= MAX_OPEN_HANDLES {
            return Err(RequestError::Busy);
        }
        let id = state.next_request;
        state.next_request = id.checked_add(1).ok_or(RequestError::Busy)?;
        let deadline = cleanup
            .and_then(|key| {
                state
                    .handles
                    .get(&key)
                    .and_then(|handle| handle.close_deadline)
            })
            .unwrap_or_else(|| tokio::time::Instant::now() + self.inner.timeout);
        let reserved = expected.reserved;
        state.pending.insert(
            id,
            Pending {
                device_id,
                epoch,
                expected,
                completion_id: None,
                answer,
                reserved,
                finished: false,
                deadline,
                create_charge,
                cleanup,
            },
        );
        state.reserved += reserved;
        if cleanup.is_some() {
            state.cleanup_in_flight = Some(id);
        } else {
            state.normal_pending += 1;
        }
        if create_charge {
            state.pending_creates += 1;
        }
        let mut registration = Registration {
            inner: Arc::downgrade(&self.inner),
            id,
            invoked: false,
        };
        let current = Arc::downgrade(&self.inner);
        let event = ServerEvent::RdpdrWithCompletionId {
            message,
            registered: Box::new(move |completion_id| registration.register(completion_id)),
            is_current: Box::new(move || {
                let Some(inner) = current.upgrade() else {
                    return false;
                };
                let state = inner
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                !state.closed
                    && state.pending.get(&id).is_some_and(|pending| {
                        state.devices.get(&pending.device_id) == Some(&pending.epoch)
                            && (pending.cleanup.is_some()
                                || pending
                                    .answer
                                    .as_ref()
                                    .is_some_and(|answer| !answer.is_closed()))
                            && tokio::time::Instant::now() < pending.deadline
                    })
            }),
        };
        let sent = sender.send(event);
        if sent.is_err() {
            state.fail(id, RequestError::Disconnected);
        }
        // Failed send owns Registration, whose Drop locks this same state.
        drop(state);
        self.inner.wake_cleanup.notify_one();
        if sent.is_err() {
            drop(sent);
            return Err(RequestError::Disconnected);
        }
        Ok(id)
    }

    fn submit(
        &self,
        message: RdpdrServerMessage,
    ) -> Result<(AnswerReceiver, RequestGuard), RequestError> {
        let (device_id, expected) = Expected::for_message(&message)?;
        if matches!(expected.kind, Kind::Create | Kind::Close) {
            return Err(RequestError::InvalidResponse);
        }
        if self.device.is_none_or(|(id, _)| id != device_id) {
            return Err(RequestError::Disconnected);
        }
        let (answer, receiver) = oneshot::channel();
        let id = self.enqueue(message, expected, Some(Waiter::Reply(answer)), None)?;
        Ok((
            receiver,
            RequestGuard {
                session: self.clone(),
                id,
            },
        ))
    }

    fn submit_open(
        &self,
        message: RdpdrServerMessage,
    ) -> Result<(oneshot::Receiver<OpenAnswer>, RequestGuard), RequestError> {
        let (device_id, expected) = Expected::for_message(&message)?;
        if expected.kind != Kind::Create {
            return Err(RequestError::InvalidResponse);
        }
        if self.device.is_none_or(|(id, _)| id != device_id) {
            return Err(RequestError::Disconnected);
        }
        let (answer, receiver) = oneshot::channel();
        let id = self.enqueue(message, expected, Some(Waiter::Open(answer)), None)?;
        Ok((
            receiver,
            RequestGuard {
                session: self.clone(),
                id,
            },
        ))
    }

    /// Issues non-lifecycle I/O. Create and Close must use `open` and
    /// `RemoteHandle::close`, so no caller can bypass handle ownership.
    pub(crate) async fn request(&self, message: RdpdrServerMessage) -> Answer {
        let (receiver, _guard) = self.submit(message)?;
        let result = match tokio::time::timeout(self.inner.timeout, receiver).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) => Err(RequestError::Disconnected),
            Err(_) => Err(RequestError::Timeout),
        };
        if self.is_closed() {
            Err(RequestError::Disconnected)
        } else {
            result
        }
    }

    /// Reserves handle capacity before Create and transfers unique RAII
    /// ownership with a successful response, including through cancellation.
    pub(crate) async fn open(&self, message: RdpdrServerMessage) -> OpenAnswer {
        let (receiver, _guard) = self.submit_open(message)?;
        let result = match tokio::time::timeout(self.inner.timeout, receiver).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) => Err(RequestError::Disconnected),
            Err(_) => Err(RequestError::Timeout),
        };
        // Rejected RAII replies are dropped outside the state mutex.
        if self.is_closed() {
            Err(RequestError::Disconnected)
        } else {
            result
        }
    }

    fn queue_close(
        &self,
        key: HandleKey,
        answer: Option<oneshot::Sender<CloseAnswer>>,
    ) -> Result<(), RequestError> {
        let mut state = self.state();
        if state.closed || state.devices.get(&key.device_id) != Some(&key.epoch) {
            return Err(RequestError::Disconnected);
        }
        let handle = state
            .handles
            .get_mut(&key)
            .ok_or(RequestError::Disconnected)?;
        if answer.is_some()
            && handle
                .answer
                .as_ref()
                .is_some_and(|answer| !answer.is_closed())
        {
            return Err(RequestError::Busy);
        }
        if answer.is_some() {
            handle.answer = answer;
        }
        if handle.close_deadline.is_none() {
            handle.close_deadline = Some(tokio::time::Instant::now() + self.inner.timeout);
            state.cleanup_queue.push_back(key);
        }
        drop(state);
        self.inner.wake_cleanup.notify_one();
        Ok(())
    }

    fn fail_correlated(&self, state: &mut State, id: u64, error: RequestError) {
        let uncertain_handle = state.pending.get(&id).is_some_and(|pending| {
            pending.expected.kind == Kind::Create || pending.cleanup.is_some()
        });
        if uncertain_handle {
            self.revoke_locked(
                state,
                "handle completion could not be decoded or correlated",
            );
        } else {
            state.fail(id, error);
        }
    }

    fn complete(
        &self,
        header: &DeviceIoResponse,
        kind: Kind,
        reply: impl FnOnce(&Expected) -> Answer,
    ) {
        let mut state = self.state();
        let Some(id) = state.completions.get(&header.completion_id).copied() else {
            return;
        };
        let Some(pending) = state.pending.get(&id) else {
            return;
        };
        if pending.device_id != header.device_id {
            return;
        }
        if state.closed || state.devices.get(&pending.device_id) != Some(&pending.epoch) {
            state.fail(id, RequestError::Disconnected);
            return;
        }
        if pending.expected.kind != kind {
            self.fail_correlated(&mut state, id, RequestError::InvalidResponse);
            return;
        }
        if pending.answer.as_ref().is_none_or(Waiter::is_closed) {
            state.remove(id);
            return;
        }
        let expected = pending.expected;
        let result = reply(&expected);
        if let Some(Waiter::Reply(answer)) = state.finish(id) {
            let _ = answer.send(result);
        }
        // Keep the reservation until the receiver consumes/drops the answer.
    }

    fn complete_open(&self, response: &DeviceCreateResponse) {
        let header = &response.device_io_reply;
        let mut state = self.state();
        let Some(id) = state.completions.get(&header.completion_id).copied() else {
            return;
        };
        let Some(pending) = state.pending.get(&id) else {
            return;
        };
        if pending.device_id != header.device_id {
            return;
        }
        if state.closed || state.devices.get(&pending.device_id) != Some(&pending.epoch) {
            state.fail(id, RequestError::Disconnected);
            return;
        }
        if pending.expected.kind != Kind::Create {
            self.revoke_locked(&mut state, "unexpected handle response");
            return;
        }
        let key = HandleKey {
            device_id: pending.device_id,
            epoch: pending.epoch,
            file_id: response.file_id,
        };
        let handle = if header.io_status == NtStatus::SUCCESS {
            if state.handles.contains_key(&key) {
                self.revoke_locked(&mut state, "client reused an open FileId");
                return;
            }
            state
                .pending
                .get_mut(&id)
                .expect("pending create")
                .create_charge = false;
            state.pending_creates -= 1;
            state.handles.insert(key, HandleRecord::default());
            Some(RemoteHandle {
                session: Session {
                    inner: Arc::clone(&self.inner),
                    device: Some((key.device_id, key.epoch)),
                },
                key,
                released: false,
            })
        } else {
            None
        };
        let waiter = state.finish(id);
        if waiter.as_ref().is_none_or(Waiter::is_closed) {
            state.remove(id);
        }
        drop(state);
        let reply = OpenReply {
            response: response.clone(),
            handle,
        };
        // Send failure and delivered-but-unconsumed replies both drop their
        // owner outside this mutex, synchronously queuing canonical cleanup.
        if let Some(Waiter::Open(answer)) = waiter {
            let _ = answer.send(Ok(reply));
        }
        self.inner.wake_cleanup.notify_one();
    }

    fn complete_close(&self, response: &DeviceCloseResponse) {
        let header = &response.device_io_response;
        let mut state = self.state();
        let Some(id) = state.completions.get(&header.completion_id).copied() else {
            return;
        };
        let Some(pending) = state.pending.get(&id) else {
            return;
        };
        if pending.device_id != header.device_id {
            return;
        }
        if state.closed || state.devices.get(&pending.device_id) != Some(&pending.epoch) {
            state.fail(id, RequestError::Disconnected);
            return;
        }
        let Some(key) = pending.cleanup else {
            self.fail_correlated(&mut state, id, RequestError::InvalidResponse);
            return;
        };
        state.remove(id);
        let answer = state
            .handles
            .get_mut(&key)
            .and_then(|handle| handle.answer.take());
        if header.io_status == NtStatus::SUCCESS {
            state.handles.remove(&key);
        } else {
            self.revoke_locked(&mut state, "client rejected handle cleanup");
        }
        drop(state);
        if let Some(answer) = answer {
            let _ = answer.send(Ok(response.clone()));
        }
        self.inner.wake_cleanup.notify_one();
    }

    fn abandon(&self, completion_ids: &[u32]) {
        let mut state = self.state();
        for completion in completion_ids {
            if let Some(id) = state.completions.get(completion).copied() {
                self.fail_correlated(&mut state, id, RequestError::InvalidResponse);
            }
        }
        self.inner.wake_cleanup.notify_one();
    }

    fn irrelevant(&self, header: &DeviceIoResponse) {
        let mut state = self.state();
        if let Some(id) = state.completions.get(&header.completion_id).copied() {
            if state
                .pending
                .get(&id)
                .is_some_and(|pending| pending.device_id == header.device_id)
            {
                self.fail_correlated(&mut state, id, RequestError::InvalidResponse);
            }
        }
    }
}

impl RemoteHandle {
    pub(crate) fn id(&self) -> u32 {
        self.key.file_id
    }

    /// Commits central cleanup ownership and awaits its definitive response.
    /// Canceling this future never cancels or retries the canonical wire Close.
    pub(crate) async fn close(mut self) -> CloseAnswer {
        let (answer, receiver) = oneshot::channel();
        // Commit queue ownership before the first await. If this future is
        // canceled before being polled, its still-owned handle queues on Drop.
        self.session.queue_close(self.key, Some(answer))?;
        self.released = true;
        receiver.await.unwrap_or(Err(RequestError::Disconnected))
    }
}

impl Drop for RemoteHandle {
    fn drop(&mut self) {
        if !self.released {
            let _ = self.session.queue_close(self.key, None);
        }
    }
}

async fn cleanup_worker(inner: Weak<SessionInner>, wake: Arc<Notify>) {
    loop {
        let Some(inner) = inner.upgrade() else {
            return;
        };
        let session = Session {
            inner,
            device: None,
        };
        let (next, deadline) = {
            let mut state = session.state();
            if state.closed {
                return;
            }
            let deadline = state.next_deadline();
            if deadline.is_some_and(|deadline| deadline <= tokio::time::Instant::now()) {
                session.revoke_locked(&mut state, "remote handle operation timed out");
                return;
            }
            let mut next = None;
            if state.cleanup_in_flight.is_none() {
                while let Some(key) = state.cleanup_queue.pop_front() {
                    if state.handles.contains_key(&key) {
                        next = Some(key);
                        break;
                    }
                }
            }
            (next, deadline)
        };
        if let Some(key) = next {
            let scoped = Session {
                inner: Arc::clone(&session.inner),
                device: Some((key.device_id, key.epoch)),
            };
            let message = RdpdrServerMessage::Close {
                device_id: key.device_id,
                file_id: key.file_id,
            };
            let expected = Expected {
                kind: Kind::Close,
                length: 0,
                reserved: CLOSE_RESERVATION,
            };
            if scoped.enqueue(message, expected, None, Some(key)).is_err() && !scoped.is_closed() {
                let mut state = session.state();
                session.revoke_locked(&mut state, "reserved handle cleanup could not be queued");
                return;
            }
            continue;
        }
        // Idle workers hold only a weak session. Backend close and Inner Drop
        // both wake them, so they cannot outlive an abandoned connection.
        drop(session);
        tokio::select! {
            _ = wake.notified() => {},
            _ = wait_deadline(deadline) => {},
        }
    }
}

async fn wait_deadline(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending::<()>().await,
    }
}

struct RequestGuard {
    session: Session,
    id: u64,
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        let mut state = self.session.state();
        if let Some(pending) = state.pending.get_mut(&self.id) {
            pending.answer.take();
            if pending.finished {
                state.remove(self.id);
            }
        }
        self.session.inner.wake_cleanup.notify_one();
    }
}

struct Registration {
    inner: Weak<SessionInner>,
    id: u64,
    invoked: bool,
}

impl Registration {
    fn register(&mut self, completion_id: u32) {
        self.invoked = true;
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        let session = Session {
            inner,
            device: None,
        };
        let mut state = session.state();
        let Some(pending) = state.pending.get(&self.id) else {
            return;
        };
        if state.closed || state.devices.get(&pending.device_id) != Some(&pending.epoch) {
            state.fail(self.id, RequestError::Disconnected);
            return;
        }
        if state.completions.contains_key(&completion_id) {
            session.revoke_locked(&mut state, "completion allocator reused a live identifier");
            return;
        }
        state
            .pending
            .get_mut(&self.id)
            .expect("pending request")
            .completion_id = Some(completion_id);
        state.completions.insert(completion_id, self.id);
        session.inner.wake_cleanup.notify_one();
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        if self.invoked {
            return;
        }
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        let session = Session {
            inner,
            device: None,
        };
        let mut state = session.state();
        if state.pending.get(&self.id).is_some_and(|pending| {
            pending.cleanup.is_some()
                && state.devices.get(&pending.device_id) == Some(&pending.epoch)
        }) {
            session.revoke_locked(&mut state, "handle cleanup was not dispatched");
        }
        state.fail(self.id, RequestError::Disconnected);
        session.inner.wake_cleanup.notify_one();
    }
}

pub(crate) struct HyprRdpdrFactory {
    sender: Option<mpsc::UnboundedSender<ServerEvent>>,
    root: PathBuf,
    mode: DriveMode,
}

impl HyprRdpdrFactory {
    pub(crate) fn new(mode: DriveMode, root: PathBuf) -> anyhow::Result<Self> {
        if mode == DriveMode::Off {
            anyhow::bail!("drive redirection factory cannot be enabled in off mode");
        }
        let root = MountService::prepare_root(&root)?;
        Ok(Self {
            sender: None,
            root,
            mode,
        })
    }
}

impl ServerEventSender for HyprRdpdrFactory {
    fn set_sender(&mut self, sender: mpsc::UnboundedSender<ServerEvent>) {
        self.sender = Some(sender);
    }
}

impl RdpdrServerFactory for HyprRdpdrFactory {
    fn build_backend(&self) -> Box<dyn RdpdrServerBackend> {
        let session = Session::new(self.sender.clone());
        let mounts = if self.sender.is_some() {
            match MountService::new(session.clone(), self.root.clone(), self.mode) {
                Ok(mounts) => Some(mounts),
                Err(error) => {
                    tracing::error!(%error, "Drive redirection mount service could not start; refusing redirected devices");
                    None
                }
            }
        } else {
            tracing::error!(
                "Drive redirection factory has no event sender; refusing redirected devices"
            );
            None
        };
        Box::new(HyprRdpdrBackend {
            session,
            mounts,
            root: self.root.clone(),
            mode: self.mode,
        })
    }
}

struct HyprRdpdrBackend {
    session: Session,
    mounts: Option<MountService>,
    root: PathBuf,
    mode: DriveMode,
}

impl fmt::Debug for HyprRdpdrBackend {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HyprRdpdrBackend")
            .field("session", &self.session)
            .field("mount_service_available", &self.mounts.is_some())
            .finish()
    }
}

impl_as_any!(HyprRdpdrBackend);

impl HyprRdpdrBackend {
    fn close_session(&mut self) {
        self.session.close();
        if let Some(mounts) = self.mounts.take() {
            mounts.close();
        }
    }
}

impl Drop for HyprRdpdrBackend {
    fn drop(&mut self) {
        // Covers an unwinding connection too: IronRDP deliberately omits its
        // callbacks while unwinding, but old filesystem workers must still stop.
        self.close_session();
    }
}

impl RdpdrServerBackend for HyprRdpdrBackend {
    fn max_message_size(&self) -> Option<usize> {
        Some(MAX_MESSAGE)
    }

    fn on_client_announce(&mut self, version_major: u16, version_minor: u16) {
        self.session.state().append_supported = version_major == 1 && version_minor >= 0x000D;
    }

    fn on_device_announce(&mut self, devices: &[DeviceAnnounceHeader]) -> Vec<(u32, bool)> {
        let mut counts = HashMap::new();
        for device in devices {
            *counts.entry(device.device_id()).or_insert(0usize) += 1;
        }
        devices
            .iter()
            .map(|announcement| {
                let id = announcement.device_id();
                let accepted = self.mounts.is_some()
                    && announcement.device_type() == DeviceType::Filesystem
                    && counts.get(&id) == Some(&1)
                    && self.session.activate(id);
                if accepted {
                    let device = Device {
                        id,
                        name: announcement.preferred_dos_name().to_owned(),
                    };
                    if let Some(mounts) = &self.mounts {
                        mounts.add(device);
                    }
                }
                (id, accepted)
            })
            .collect()
    }

    fn on_device_remove(&mut self, ids: &[u32]) {
        self.session.remove_devices(ids);
        if let Some(mounts) = &self.mounts {
            mounts.remove(ids);
        }
    }

    fn on_reinitialize(&mut self, _ids: &[u32]) -> PduResult<()> {
        self.session.reinitialize();
        if let Some(mounts) = self.mounts.take() {
            mounts.close();
        }
        if !self.session.is_closed() && self.session.inner.sender.is_some() {
            match MountService::new(self.session.clone(), self.root.clone(), self.mode) {
                Ok(mounts) => self.mounts = Some(mounts),
                Err(error) => {
                    tracing::error!(%error, "Drive redirection mount service could not restart; refusing redirected devices")
                }
            }
        }
        Ok(())
    }

    fn on_client_name(&mut self, _computer_name: &str) {
        // Mount paths are private, generated per session, not client-controlled.
    }

    fn on_create_complete(&mut self, response: &DeviceCreateResponse) -> PduResult<()> {
        self.session.complete_open(response);
        Ok(())
    }

    fn on_close_complete(&mut self, response: &DeviceCloseResponse) -> PduResult<()> {
        self.session.complete_close(response);
        Ok(())
    }

    fn on_read_complete(&mut self, response: &DeviceReadResponse) -> PduResult<()> {
        self.session
            .complete(&response.device_io_reply, Kind::Read, |expected| {
                if response.read_data.len() > expected.length {
                    return Err(RequestError::InvalidResponse);
                }
                Ok(Reply::Read(DeviceReadResponse {
                    device_io_reply: response.device_io_reply.clone(),
                    read_data: response.read_data.clone(),
                }))
            });
        Ok(())
    }

    fn on_write_complete(&mut self, response: &DeviceWriteResponse) -> PduResult<()> {
        self.session
            .complete(&response.device_io_reply, Kind::Write, |expected| {
                if response.length as usize > expected.length {
                    return Err(RequestError::InvalidResponse);
                }
                Ok(Reply::Write(response.clone()))
            });
        Ok(())
    }

    fn on_flush_buffers_complete(
        &mut self,
        response: &DeviceFlushBuffersResponse,
    ) -> PduResult<()> {
        self.session
            .complete(&response.device_io_response, Kind::Flush, |_| {
                Ok(Reply::Flush(response.clone()))
            });
        Ok(())
    }

    fn on_query_information_complete(
        &mut self,
        response: &ClientDriveQueryInformationResponse,
    ) -> PduResult<()> {
        self.session.complete(
            &response.device_io_response,
            Kind::QueryInformation,
            |expected| {
                if (response.device_io_response.io_status == NtStatus::SUCCESS
                    && response.buffer.is_none())
                    || response
                        .buffer
                        .as_ref()
                        .is_some_and(|buffer| buffer.size() > expected.length)
                {
                    return Err(RequestError::InvalidResponse);
                }
                Ok(Reply::QueryInformation(response.clone()))
            },
        );
        Ok(())
    }

    fn on_set_information_complete(
        &mut self,
        response: &ClientDriveSetInformationResponse,
    ) -> PduResult<()> {
        self.session.complete(
            response.device_io_reply(),
            Kind::SetInformation,
            |expected| {
                if response.device_io_reply().io_status == NtStatus::SUCCESS
                    && response.length() as usize != expected.length
                {
                    return Err(RequestError::InvalidResponse);
                }
                Ok(Reply::SetInformation(response.clone()))
            },
        );
        Ok(())
    }

    fn on_query_directory_complete(
        &mut self,
        response: &ClientDriveQueryDirectoryResponse,
    ) -> PduResult<()> {
        self.session.complete(
            &response.device_io_reply,
            Kind::QueryDirectory,
            |expected| {
                if (response.device_io_reply.io_status == NtStatus::SUCCESS
                    && response.entries.is_empty())
                    || response
                        .entries
                        .iter()
                        .try_fold(0usize, |total, entry| total.checked_add(entry.size()))
                        .is_none_or(|size| size > expected.length)
                {
                    return Err(RequestError::InvalidResponse);
                }
                Ok(Reply::QueryDirectory(response.clone()))
            },
        );
        Ok(())
    }

    fn on_query_volume_information_complete(
        &mut self,
        response: &ClientDriveQueryVolumeInformationResponse,
    ) -> PduResult<()> {
        self.session
            .complete(&response.device_io_reply, Kind::QueryVolume, |expected| {
                if (response.device_io_reply.io_status == NtStatus::SUCCESS
                    && response.buffer.is_none())
                    || response.size() > expected.length + response.device_io_reply.size() + 4
                {
                    return Err(RequestError::InvalidResponse);
                }
                Ok(Reply::QueryVolume(response.clone()))
            });
        Ok(())
    }

    fn on_lock_control_complete(
        &mut self,
        response: &ClientDriveLockControlResponse,
    ) -> PduResult<()> {
        self.session
            .complete(&response.device_io_reply, Kind::LockControl, |_| {
                Ok(Reply::LockControl(response.clone()))
            });
        Ok(())
    }

    fn on_device_control_complete(&mut self, response: &DeviceControlResponse) -> PduResult<()> {
        self.session.irrelevant(&response.device_io_reply);
        Ok(())
    }

    fn on_notify_change_directory_complete(
        &mut self,
        response: &ClientDriveNotifyChangeDirectoryResponse,
    ) -> PduResult<()> {
        self.session.irrelevant(&response.device_io_reply);
        Ok(())
    }

    fn on_query_security_complete(
        &mut self,
        response: &ClientDriveQuerySecurityResponse,
    ) -> PduResult<()> {
        self.session.irrelevant(&response.device_io_response);
        Ok(())
    }

    fn on_set_security_complete(
        &mut self,
        response: &ClientDriveSetSecurityResponse,
    ) -> PduResult<()> {
        self.session.irrelevant(&response.device_io_response);
        Ok(())
    }

    fn on_requests_abandoned(&mut self, ids: &[u32]) {
        self.session.abandon(ids);
    }

    fn close(&mut self) {
        self.close_session();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;

    fn setup() -> (
        HyprRdpdrBackend,
        Session,
        mpsc::UnboundedReceiver<ServerEvent>,
    ) {
        let (sender, events) = mpsc::unbounded_channel();
        let session = Session::new(Some(sender));
        assert!(session.activate(7));
        let scoped = session.for_device(7);
        let backend = HyprRdpdrBackend {
            session,
            mounts: None,
            root: PathBuf::from("/unused-unit-test-drive-root"),
            mode: DriveMode::ReadWrite,
        };
        (backend, scoped, events)
    }

    fn read(length: u32) -> RdpdrServerMessage {
        RdpdrServerMessage::Read {
            device_id: 7,
            file_id: 11,
            length,
            offset: 1u64 << 40,
        }
    }
    #[tokio::test]
    async fn legacy_or_reinitialized_clients_cannot_receive_ambiguous_append() {
        let (mut backend, session, mut events) = setup();
        let append = || RdpdrServerMessage::Write {
            device_id: 7,
            file_id: 11,
            data: vec![1],
            offset: u64::MAX,
        };
        for (major, minor) in [(1, 12), (2, 13), (0, 0)] {
            backend.on_client_announce(major, minor);
            assert!(!session.supports_append());
            assert_eq!(
                session.request(append()).await.unwrap_err(),
                RequestError::Unsupported
            );
            assert!(
                events.try_recv().is_err(),
                "unsupported append must never reach the client"
            );
        }
        backend.on_client_announce(1, 13);
        assert!(session.supports_append());
        backend.session.reinitialize();
        assert!(backend.session.activate(7));
        let replacement = backend.session.for_device(7);
        assert!(!replacement.supports_append());
        assert_eq!(
            replacement.request(append()).await.unwrap_err(),
            RequestError::Unsupported
        );
        assert!(
            events.try_recv().is_err(),
            "previous version must not survive reinitialization"
        );
    }

    fn write(data: Vec<u8>) -> RdpdrServerMessage {
        RdpdrServerMessage::Write {
            device_id: 7,
            file_id: 11,
            data,
            offset: 1u64 << 40,
        }
    }

    fn header(completion_id: u32, io_status: NtStatus) -> DeviceIoResponse {
        DeviceIoResponse {
            device_id: 7,
            completion_id,
            io_status,
        }
    }

    fn register(
        events: &mut mpsc::UnboundedReceiver<ServerEvent>,
        completion: u32,
    ) -> RdpdrServerMessage {
        let ServerEvent::RdpdrWithCompletionId {
            message,
            registered,
            is_current,
        } = events.try_recv().unwrap()
        else {
            panic!("expected drive event");
        };
        assert!(is_current());
        registered(completion);
        message
    }

    fn create() -> RdpdrServerMessage {
        RdpdrServerMessage::Create {
            device_id: 7,
            path: "\\document.txt".to_owned(),
            desired_access: DesiredAccess::FILE_READ_ATTRIBUTES,
            create_disposition: CreateDisposition::FILE_OPEN,
            create_options: CreateOptions::FILE_NON_DIRECTORY_FILE,
        }
    }

    async fn owned_handle(
        backend: &mut HyprRdpdrBackend,
        session: &Session,
        events: &mut mpsc::UnboundedReceiver<ServerEvent>,
        completion: u32,
        file_id: u32,
    ) -> RemoteHandle {
        let (answer, guard) = session.submit_open(create()).unwrap();
        register(events, completion);
        backend
            .on_create_complete(&DeviceCreateResponse {
                device_io_reply: header(completion, NtStatus::SUCCESS),
                file_id,
                information: Information::empty(),
            })
            .unwrap();
        let reply = answer.await.unwrap().unwrap();
        drop(guard);
        reply.handle.expect("successful open owns a handle")
    }

    async fn next_close(events: &mut mpsc::UnboundedReceiver<ServerEvent>, completion: u32) -> u32 {
        let event = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .unwrap()
            .unwrap();
        let ServerEvent::RdpdrWithCompletionId {
            message,
            registered,
            is_current,
        } = event
        else {
            panic!("expected cleanup close");
        };
        assert!(is_current(), "cleanup must not depend on a canceled caller");
        let RdpdrServerMessage::Close { device_id, file_id } = message else {
            panic!("expected cleanup close");
        };
        assert_eq!(device_id, 7);
        registered(completion);
        file_id
    }

    async fn disconnected(events: &mut mpsc::UnboundedReceiver<ServerEvent>) {
        let event = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(event, ServerEvent::Disconnect(_)));
    }

    async fn poll_close_once(close: std::pin::Pin<&mut impl Future<Output = CloseAnswer>>) {
        let mut close = close;
        std::future::poll_fn(|context| {
            assert!(close.as_mut().poll(context).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
    }

    #[tokio::test]
    async fn completions_correlate_device_and_completion_before_returning_short_io() {
        let (mut backend, session, mut events) = setup();
        let (mut answer, guard) = session.submit(read(4)).unwrap();
        assert!(
            matches!(register(&mut events, 19), RdpdrServerMessage::Read { offset, .. } if offset == 1u64 << 40)
        );
        backend
            .on_read_complete(&DeviceReadResponse {
                device_io_reply: header(20, NtStatus::SUCCESS),
                read_data: b"bad".to_vec(),
            })
            .unwrap();
        let mut wrong_device = header(19, NtStatus::SUCCESS);
        wrong_device.device_id = 8;
        backend
            .on_read_complete(&DeviceReadResponse {
                device_io_reply: wrong_device,
                read_data: b"bad".to_vec(),
            })
            .unwrap();
        assert!(matches!(
            answer.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        backend
            .on_read_complete(&DeviceReadResponse {
                device_io_reply: header(19, NtStatus::SUCCESS),
                read_data: b"ok".to_vec(),
            })
            .unwrap();
        let Reply::Read(response) = answer.await.unwrap().unwrap() else {
            panic!("expected read");
        };
        assert_eq!(response.read_data, b"ok");
        // A completed but not yet consumed answer still owns its memory budget.
        assert_eq!(session.state().pending.len(), 1);
        drop(guard);
        assert!(session.state().pending.is_empty());
        assert_eq!(session.state().reserved, 0);
    }

    #[tokio::test]
    async fn concurrent_operations_complete_out_of_order_without_crossing_answers() {
        let (mut backend, session, mut events) = setup();
        let (read_answer, read_guard) = session.submit(read(10)).unwrap();
        register(&mut events, 5);
        let (write_answer, write_guard) = session.submit(write(b"content".to_vec())).unwrap();
        register(&mut events, 6);
        backend
            .on_write_complete(&DeviceWriteResponse {
                device_io_reply: header(6, NtStatus::SUCCESS),
                length: 3,
            })
            .unwrap();
        backend
            .on_read_complete(&DeviceReadResponse {
                device_io_reply: header(5, NtStatus::END_OF_FILE),
                read_data: Vec::new(),
            })
            .unwrap();
        assert!(
            matches!(write_answer.await.unwrap().unwrap(), Reply::Write(response) if response.length == 3)
        );
        assert!(
            matches!(read_answer.await.unwrap().unwrap(), Reply::Read(response) if response.device_io_reply.io_status == NtStatus::END_OF_FILE)
        );
        drop((read_guard, write_guard));
        assert_eq!(session.state().reserved, 0);
    }

    #[tokio::test]
    async fn oversized_and_mismatched_completions_are_transport_errors() {
        let (mut backend, session, mut events) = setup();
        let (answer, guard) = session.submit(read(2)).unwrap();
        register(&mut events, 1);
        backend
            .on_read_complete(&DeviceReadResponse {
                device_io_reply: header(1, NtStatus::SUCCESS),
                read_data: b"big".to_vec(),
            })
            .unwrap();
        assert_eq!(
            answer.await.unwrap().unwrap_err(),
            RequestError::InvalidResponse
        );
        drop(guard);
        let (answer, guard) = session.submit(write(vec![1, 2])).unwrap();
        register(&mut events, 2);
        backend
            .on_write_complete(&DeviceWriteResponse {
                device_io_reply: header(2, NtStatus::SUCCESS),
                length: 3,
            })
            .unwrap();
        assert_eq!(
            answer.await.unwrap().unwrap_err(),
            RequestError::InvalidResponse
        );
        drop(guard);
        let (answer, guard) = session.submit(read(2)).unwrap();
        register(&mut events, 3);
        backend
            .on_flush_buffers_complete(&DeviceFlushBuffersResponse {
                device_io_response: header(3, NtStatus::SUCCESS),
            })
            .unwrap();
        assert_eq!(
            answer.await.unwrap().unwrap_err(),
            RequestError::InvalidResponse
        );
        drop(guard);
    }

    #[tokio::test]
    async fn directory_batches_and_no_more_files_keep_protocol_statuses() {
        let (mut backend, session, mut events) = setup();
        let query = || RdpdrServerMessage::QueryDirectory {
            device_id: 7,
            file_id: 11,
            info_class: FileInformationClassLevel::FILE_DIRECTORY_INFORMATION,
            path: "\\*".to_owned(),
            initial_query: true,
        };
        let (answer, guard) = session.submit(query()).unwrap();
        register(&mut events, 8);
        let entries = ["first", "second"]
            .into_iter()
            .map(|name| {
                FileInformationClass::Directory(FileDirectoryInformation::new(
                    0,
                    0,
                    0,
                    0,
                    0,
                    FileAttributes::empty(),
                    name.to_owned(),
                ))
            })
            .collect();
        backend
            .on_query_directory_complete(&ClientDriveQueryDirectoryResponse {
                device_io_reply: header(8, NtStatus::SUCCESS),
                entries,
            })
            .unwrap();
        let Reply::QueryDirectory(response) = answer.await.unwrap().unwrap() else {
            panic!("expected directory");
        };
        assert_eq!(response.entries.len(), 2);
        drop(guard);
        let (answer, guard) = session.submit(query()).unwrap();
        register(&mut events, 9);
        backend
            .on_query_directory_complete(&ClientDriveQueryDirectoryResponse {
                device_io_reply: header(9, NtStatus::NO_MORE_FILES),
                entries: Vec::new(),
            })
            .unwrap();
        assert!(
            matches!(answer.await.unwrap().unwrap(), Reply::QueryDirectory(response) if response.device_io_reply.io_status == NtStatus::NO_MORE_FILES)
        );
        drop(guard);
    }

    #[tokio::test]
    async fn metadata_requires_success_payload_and_exact_set_acknowledgement() {
        let (mut backend, session, mut events) = setup();
        let (answer, guard) = session
            .submit(RdpdrServerMessage::QueryInformation {
                device_id: 7,
                file_id: 11,
                info_class: FileInformationClassLevel::FILE_BASIC_INFORMATION,
            })
            .unwrap();
        register(&mut events, 1);
        backend
            .on_query_information_complete(&ClientDriveQueryInformationResponse {
                device_io_response: header(1, NtStatus::SUCCESS),
                buffer: None,
            })
            .unwrap();
        assert_eq!(
            answer.await.unwrap().unwrap_err(),
            RequestError::InvalidResponse
        );
        drop(guard);
        let (answer, guard) = session
            .submit(RdpdrServerMessage::SetInformation {
                device_id: 7,
                file_id: 11,
                set_buffer: FileInformationClass::EndOfFile(FileEndOfFileInformation {
                    end_of_file: 123,
                }),
            })
            .unwrap();
        register(&mut events, 2);
        let response = ClientDriveSetInformationResponse::decode(
            header(2, NtStatus::SUCCESS),
            &mut ironrdp_core::ReadCursor::new(&7u32.to_le_bytes()),
        )
        .unwrap();
        backend.on_set_information_complete(&response).unwrap();
        assert_eq!(
            answer.await.unwrap().unwrap_err(),
            RequestError::InvalidResponse
        );
        drop(guard);
    }

    #[tokio::test]
    async fn real_flush_failure_is_not_silently_successful() {
        let (mut backend, session, mut events) = setup();
        let (answer, guard) = session
            .submit(RdpdrServerMessage::FlushBuffers {
                device_id: 7,
                file_id: 11,
            })
            .unwrap();
        register(&mut events, 1);
        backend
            .on_flush_buffers_complete(&DeviceFlushBuffersResponse {
                device_io_response: header(1, NtStatus::NOT_SUPPORTED),
            })
            .unwrap();
        assert!(
            matches!(answer.await.unwrap().unwrap(), Reply::Flush(response) if response.device_io_response.io_status == NtStatus::NOT_SUPPORTED)
        );
        drop(guard);
    }

    #[tokio::test]
    async fn missing_registration_and_closed_event_channel_wake_waiters() {
        let (_backend, session, mut events) = setup();
        let (answer, guard) = session.submit(read(1)).unwrap();
        drop(events.try_recv().unwrap());
        assert_eq!(
            answer.await.unwrap().unwrap_err(),
            RequestError::Disconnected
        );
        drop(guard);
        assert!(session.state().pending.is_empty());
        drop(events);
        assert!(matches!(
            session.submit(write(vec![1])),
            Err(RequestError::Disconnected)
        ));
        assert_eq!(session.state().reserved, 0);
    }

    #[tokio::test]
    async fn canceled_requests_remain_bounded_until_events_are_rejected() {
        let (_backend, session, mut events) = setup();
        for _ in 0..NORMAL_PENDING {
            let (answer, guard) = session.submit(write(vec![1; MAX_CHUNK as usize])).unwrap();
            drop((answer, guard));
        }
        assert_eq!(
            session.state().reserved,
            NORMAL_PENDING * MAX_CHUNK as usize
        );
        assert!(matches!(session.submit(read(1)), Err(RequestError::Busy)));
        for _ in 0..NORMAL_PENDING {
            let ServerEvent::RdpdrWithCompletionId {
                is_current,
                registered,
                ..
            } = events.try_recv().unwrap()
            else {
                panic!("drive event");
            };
            assert!(!is_current());
            drop(registered);
        }
        assert!(session.state().pending.is_empty());
        assert_eq!(session.state().reserved, 0);
        let (answer, guard) = session.submit(read(1)).unwrap();
        drop((answer, guard));
    }

    #[tokio::test]
    async fn registered_abandoned_callers_do_not_release_wire_slots_early() {
        let (mut backend, session, mut events) = setup();
        for completion in 0..NORMAL_PENDING as u32 {
            let (answer, guard) = session.submit(read(1)).unwrap();
            register(&mut events, completion);
            drop((answer, guard));
        }
        assert!(matches!(session.submit(read(1)), Err(RequestError::Busy)));
        backend.on_requests_abandoned(&(0..NORMAL_PENDING as u32).collect::<Vec<_>>());
        assert!(session.state().pending.is_empty());
        assert_eq!(session.state().reserved, 0);
    }

    #[tokio::test]
    async fn finite_timeout_keeps_uncertain_mutations_from_being_retried() {
        let (sender, mut events) = mpsc::unbounded_channel();
        let unscoped = Session::with_timeout(Some(sender), Duration::from_millis(10));
        assert!(unscoped.activate(7));
        let session = unscoped.for_device(7);
        let operation = {
            let session = session.clone();
            tokio::spawn(async move { session.request(write(vec![1])).await })
        };
        let event = events.recv().await.unwrap();
        assert_eq!(operation.await.unwrap().unwrap_err(), RequestError::Timeout);
        assert!(
            events.try_recv().is_err(),
            "transport must not retry a mutation"
        );
        assert_eq!(session.state().pending.len(), 1);
        let ServerEvent::RdpdrWithCompletionId {
            is_current,
            registered,
            ..
        } = event
        else {
            panic!("drive event");
        };
        assert!(!is_current());
        drop(registered);
        assert!(session.state().pending.is_empty());
    }

    #[tokio::test]
    async fn device_removal_fences_queued_events_and_old_handles_after_id_reuse() {
        let (mut backend, old, mut events) = setup();
        let (answer, guard) = old.submit(write(vec![9])).unwrap();
        let queued = events.try_recv().unwrap();
        backend.on_device_remove(&[7]);
        assert_eq!(
            answer.await.unwrap().unwrap_err(),
            RequestError::Disconnected
        );
        assert!(old.is_closed());
        assert!(backend.session.activate(7));
        let new = backend.session.for_device(7);
        assert!(new.is_device_active(7));
        assert!(!old.is_device_active(7));
        assert!(!old.for_device(7).is_device_active(7));
        assert!(matches!(
            old.submit(read(1)),
            Err(RequestError::Disconnected)
        ));
        let ServerEvent::RdpdrWithCompletionId {
            is_current,
            registered,
            ..
        } = queued
        else {
            panic!("drive event");
        };
        assert!(
            !is_current(),
            "a queued old write must never reach the reused device"
        );
        drop((registered, guard));
        let (answer, guard) = new.submit(read(1)).unwrap();
        register(&mut events, 1);
        backend
            .on_read_complete(&DeviceReadResponse {
                device_io_reply: header(1, NtStatus::SUCCESS),
                read_data: vec![4],
            })
            .unwrap();
        assert!(
            matches!(answer.await.unwrap().unwrap(), Reply::Read(response) if response.read_data == [4])
        );
        drop(guard);
    }

    #[tokio::test]
    async fn reinitialization_invalidates_all_devices_not_only_listed_pending_ids() {
        let (backend, old, mut events) = setup();
        assert!(backend.session.activate(8));
        let other = backend.session.for_device(8);
        let (answer, guard) = old.submit(read(1)).unwrap();
        register(&mut events, 17);
        backend.session.reinitialize();
        assert_eq!(
            answer.await.unwrap().unwrap_err(),
            RequestError::Disconnected
        );
        drop(guard);
        assert!(old.is_closed());
        assert!(other.is_closed());
        assert!(backend.session.activate(7));
        assert!(!old.is_device_active(7));
    }

    #[tokio::test]
    async fn close_is_idempotent_and_blocks_every_late_clone_send() {
        let (mut backend, session, mut events) = setup();
        let (answer, guard) = session.submit(read(1)).unwrap();
        let event = events.try_recv().unwrap();
        backend.close();
        backend.close();
        assert_eq!(
            answer.await.unwrap().unwrap_err(),
            RequestError::Disconnected
        );
        drop(guard);
        assert!(session.is_closed());
        for _ in 0..100 {
            assert_eq!(
                session.clone().request(write(vec![1])).await.unwrap_err(),
                RequestError::Disconnected
            );
        }
        assert!(events.try_recv().is_err());
        let ServerEvent::RdpdrWithCompletionId {
            is_current,
            registered,
            ..
        } = event
        else {
            panic!("drive event");
        };
        assert!(!is_current());
        drop(registered);
        assert!(session.state().pending.is_empty());
    }

    #[tokio::test]
    async fn bounds_reject_oversized_inputs_and_unscoped_or_wrong_device_requests() {
        let (backend, session, mut events) = setup();
        for message in [
            read(MAX_CHUNK + 1),
            write(vec![0; MAX_CHUNK as usize + 1]),
            RdpdrServerMessage::Read {
                device_id: 7,
                file_id: 1,
                length: 1,
                offset: u64::MAX,
            },
            RdpdrServerMessage::Create {
                device_id: 7,
                path: "bad\0path".to_owned(),
                desired_access: DesiredAccess::empty(),
                create_disposition: CreateDisposition::FILE_OPEN,
                create_options: CreateOptions::empty(),
            },
            RdpdrServerMessage::NotifyChangeDirectory {
                device_id: 7,
                file_id: 1,
                watch_tree: false,
                completion_filter: 0,
            },
        ] {
            assert_eq!(
                session.request(message).await.unwrap_err(),
                RequestError::InvalidResponse
            );
        }
        assert_eq!(
            backend.session.request(read(1)).await.unwrap_err(),
            RequestError::Disconnected
        );
        assert_eq!(
            session.for_device(8).request(read(1)).await.unwrap_err(),
            RequestError::Disconnected
        );
        assert!(events.try_recv().is_err());
        for id in 8..8 + MAX_DEVICES as u32 - 1 {
            assert!(backend.session.activate(id));
        }
        assert!(!backend.session.activate(1000));
    }

    #[tokio::test]
    async fn malformed_wire_abandonment_wakes_the_right_request_only() {
        let (mut backend, session, mut events) = setup();
        let (first, first_guard) = session.submit(read(1)).unwrap();
        register(&mut events, 3);
        let (mut second, second_guard) = session.submit(read(1)).unwrap();
        register(&mut events, 4);
        backend.on_requests_abandoned(&[999, 3]);
        assert_eq!(
            first.await.unwrap().unwrap_err(),
            RequestError::InvalidResponse
        );
        assert!(matches!(
            second.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        backend
            .on_read_complete(&DeviceReadResponse {
                device_io_reply: header(4, NtStatus::SUCCESS),
                read_data: Vec::new(),
            })
            .unwrap();
        assert!(
            matches!(second.await.unwrap().unwrap(), Reply::Read(response) if response.read_data.is_empty())
        );
        drop((first_guard, second_guard));
    }

    #[tokio::test]
    async fn parallel_retiring_workers_cannot_enqueue_after_the_close_barrier() {
        let (mut backend, session, mut events) = setup();
        let start = Arc::new(std::sync::Barrier::new(9));
        let workers: Vec<_> = (0..8)
            .map(|_| {
                let session = session.clone();
                let start = Arc::clone(&start);
                std::thread::spawn(move || {
                    start.wait();
                    for _ in 0..100 {
                        assert!(matches!(
                            session.submit(write(vec![1])),
                            Err(RequestError::Disconnected)
                        ));
                    }
                })
            })
            .collect();
        backend.close();
        start.wait();
        for worker in workers {
            worker.join().unwrap();
        }
        assert!(events.try_recv().is_err());
        assert_eq!(session.state().reserved, 0);
    }

    #[tokio::test]
    async fn unavailable_mount_service_rejects_all_devices_including_printers_and_smartcards() {
        let (mut backend, _session, _events) = setup();
        let devices = [
            DeviceAnnounceHeader::new_smartcard(20),
            DeviceAnnounceHeader::new_printer(21, "printer".to_owned()),
        ];
        assert_eq!(
            backend.on_device_announce(&devices),
            [(20, false), (21, false)]
        );
        assert!(!backend.session.is_device_active(20));
        assert!(!backend.session.is_device_active(21));
    }

    #[tokio::test]
    async fn orphan_create_cleanup_uses_reserved_admission_with_all_normal_irps_full() {
        let (mut backend, session, mut events) = setup();
        let (answer, guard) = session.submit_open(create()).unwrap();
        register(&mut events, 1);
        drop((answer, guard));
        backend
            .on_create_complete(&DeviceCreateResponse {
                device_io_reply: header(1, NtStatus::SUCCESS),
                file_id: 900,
                information: Information::empty(),
            })
            .unwrap();
        for completion in 10..10 + NORMAL_PENDING as u32 {
            let (answer, guard) = session.submit(read(MAX_CHUNK)).unwrap();
            register(&mut events, completion);
            drop((answer, guard));
        }
        assert!(matches!(session.submit(read(1)), Err(RequestError::Busy)));
        assert_eq!(next_close(&mut events, 1000).await, 900);
        assert_eq!(session.state().pending.len(), MAX_PENDING);
        assert!(session.state().reserved <= MAX_BUFFERED);
        assert_eq!(session.state().handles.len(), 1);
        backend
            .on_close_complete(&DeviceCloseResponse {
                device_io_response: header(1000, NtStatus::SUCCESS),
            })
            .unwrap();
        assert!(session.state().handles.is_empty());
        assert_eq!(session.state().pending_creates, 0);
        assert_eq!(session.state().normal_pending, NORMAL_PENDING);
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn delivered_but_unconsumed_create_reply_retains_cleanup_ownership() {
        let (mut backend, session, mut events) = setup();
        let (answer, guard) = session.submit_open(create()).unwrap();
        register(&mut events, 1);
        backend
            .on_create_complete(&DeviceCreateResponse {
                device_io_reply: header(1, NtStatus::SUCCESS),
                file_id: 44,
                information: Information::empty(),
            })
            .unwrap();
        assert_eq!(session.state().handles.len(), 1);
        drop((answer, guard));
        assert_eq!(next_close(&mut events, 2).await, 44);
        backend
            .on_close_complete(&DeviceCloseResponse {
                device_io_response: header(2, NtStatus::SUCCESS),
            })
            .unwrap();
        assert!(session.state().handles.is_empty());
        assert_eq!(session.state().reserved, 0);
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn create_reply_send_failure_drops_owner_outside_the_state_mutex() {
        let (mut backend, session, mut events) = setup();
        let (answer, guard) = session.submit_open(create()).unwrap();
        register(&mut events, 1);
        drop(answer);
        backend
            .on_create_complete(&DeviceCreateResponse {
                device_io_reply: header(1, NtStatus::SUCCESS),
                file_id: 45,
                information: Information::empty(),
            })
            .unwrap();
        drop(guard);
        assert_eq!(next_close(&mut events, 2).await, 45);
        backend
            .on_close_complete(&DeviceCloseResponse {
                device_io_response: header(2, NtStatus::SUCCESS),
            })
            .unwrap();
        assert!(session.state().handles.is_empty());
    }

    #[tokio::test]
    async fn canceling_an_unpolled_explicit_close_still_queues_one_close() {
        let (mut backend, session, mut events) = setup();
        let handle = owned_handle(&mut backend, &session, &mut events, 1, 50).await;
        assert_eq!(handle.id(), 50);
        drop(handle.close());
        assert_eq!(next_close(&mut events, 2).await, 50);
        backend
            .on_close_complete(&DeviceCloseResponse {
                device_io_response: header(2, NtStatus::SUCCESS),
            })
            .unwrap();
        tokio::task::yield_now().await;
        assert!(events.try_recv().is_err());
        assert!(session.state().handles.is_empty());
    }

    #[tokio::test]
    async fn canceled_close_waiter_does_not_cancel_or_duplicate_canonical_cleanup() {
        let (mut backend, session, mut events) = setup();
        let handle = owned_handle(&mut backend, &session, &mut events, 1, 51).await;
        let key = handle.key;
        let mut close = Box::pin(handle.close());
        poll_close_once(close.as_mut()).await;
        drop(close);
        session.queue_close(key, None).unwrap();
        session.queue_close(key, None).unwrap();
        assert_eq!(next_close(&mut events, 2).await, 51);
        assert_eq!(session.state().handles.len(), 1);
        assert!(events.try_recv().is_err());
        backend
            .on_close_complete(&DeviceCloseResponse {
                device_io_response: header(2, NtStatus::SUCCESS),
            })
            .unwrap();
        tokio::task::yield_now().await;
        assert!(events.try_recv().is_err());
        assert!(session.state().handles.is_empty());
    }

    #[tokio::test]
    async fn rejected_close_preserves_status_and_charge_then_disconnects_once() {
        let (mut backend, session, mut events) = setup();
        let handle = owned_handle(&mut backend, &session, &mut events, 1, 52).await;
        let other = owned_handle(&mut backend, &session, &mut events, 2, 53).await;
        let mut close = Box::pin(handle.close());
        poll_close_once(close.as_mut()).await;
        assert_eq!(next_close(&mut events, 3).await, 52);
        backend
            .on_close_complete(&DeviceCloseResponse {
                device_io_response: header(3, NtStatus::ACCESS_DENIED),
            })
            .unwrap();
        assert_eq!(
            close.await.unwrap().device_io_response.io_status,
            NtStatus::ACCESS_DENIED
        );
        assert!(session.is_closed());
        assert_eq!(
            session.state().handles.len(),
            2,
            "uncertain FileIds stay charged until teardown"
        );
        disconnected(&mut events).await;
        backend.close();
        drop(other);
        tokio::task::yield_now().await;
        assert!(
            events.try_recv().is_err(),
            "late cleanup must not disconnect a replacement"
        );
        assert!(session.state().handles.is_empty());
        assert!(!session.state().backend_alive);
    }

    #[tokio::test]
    async fn undeliverable_cleanup_revokes_instead_of_forgetting_the_handle() {
        let (mut backend, session, mut events) = setup();
        drop(owned_handle(&mut backend, &session, &mut events, 1, 54).await);
        let event = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            &event,
            ServerEvent::RdpdrWithCompletionId {
                message: RdpdrServerMessage::Close { file_id: 54, .. },
                ..
            }
        ));
        drop(event);
        disconnected(&mut events).await;
        assert!(session.is_closed());
        assert_eq!(session.state().handles.len(), 1);
        assert!(events.try_recv().is_err());
        backend.close();
        assert!(session.state().handles.is_empty());
    }

    #[tokio::test]
    async fn cleanup_timeout_revokes_without_replaying_close() {
        let (sender, mut events) = mpsc::unbounded_channel();
        let unscoped = Session::with_timeout(Some(sender), Duration::from_millis(10));
        assert!(unscoped.activate(7));
        let session = unscoped.for_device(7);
        let mut backend = HyprRdpdrBackend {
            session: unscoped,
            mounts: None,
            root: PathBuf::from("/unused-unit-test-drive-root"),
            mode: DriveMode::ReadWrite,
        };
        drop(owned_handle(&mut backend, &session, &mut events, 1, 55).await);
        assert_eq!(next_close(&mut events, 2).await, 55);
        disconnected(&mut events).await;
        assert!(session.is_closed());
        assert_eq!(session.state().handles.len(), 1);
        assert!(events.try_recv().is_err());
        backend.close();
    }

    #[tokio::test]
    async fn canceled_sent_create_with_unknown_file_id_eventually_revokes() {
        let (sender, mut events) = mpsc::unbounded_channel();
        let unscoped = Session::with_timeout(Some(sender), Duration::from_millis(10));
        assert!(unscoped.activate(7));
        let session = unscoped.for_device(7);
        let mut backend = HyprRdpdrBackend {
            session: unscoped,
            mounts: None,
            root: PathBuf::from("/unused-unit-test-drive-root"),
            mode: DriveMode::ReadWrite,
        };
        let (answer, guard) = session.submit_open(create()).unwrap();
        register(&mut events, 1);
        drop((answer, guard));
        disconnected(&mut events).await;
        assert!(session.is_closed());
        assert_eq!(session.state().pending_creates, 1);
        assert!(
            events.try_recv().is_err(),
            "uncertain Create must never be replayed"
        );
        backend.close();
        assert_eq!(session.state().pending_creates, 0);
    }

    #[tokio::test]
    async fn open_budget_includes_pending_creates_and_releases_only_after_close_ack() {
        let (mut backend, session, mut events) = setup();
        let mut handles = Vec::new();
        for file in 0..MAX_OPEN_HANDLES as u32 - 1 {
            handles.push(owned_handle(&mut backend, &session, &mut events, file, file).await);
        }
        let (answer, guard) = session.submit_open(create()).unwrap();
        assert_eq!(session.state().pending_creates, 1);
        assert!(matches!(
            session.submit_open(create()),
            Err(RequestError::Busy)
        ));
        register(&mut events, 1000);
        backend
            .on_create_complete(&DeviceCreateResponse {
                device_io_reply: header(1000, NtStatus::SUCCESS),
                file_id: 1000,
                information: Information::empty(),
            })
            .unwrap();
        handles.push(answer.await.unwrap().unwrap().handle.unwrap());
        drop(guard);
        assert!(matches!(
            session.submit_open(create()),
            Err(RequestError::Busy)
        ));
        drop(handles.pop().unwrap());
        assert_eq!(next_close(&mut events, 1001).await, 1000);
        assert!(matches!(
            session.submit_open(create()),
            Err(RequestError::Busy)
        ));
        backend
            .on_close_complete(&DeviceCloseResponse {
                device_io_response: header(1001, NtStatus::SUCCESS),
            })
            .unwrap();
        let (answer, guard) = session.submit_open(create()).unwrap();
        {
            let state = session.state();
            assert_eq!(
                state.handles.len() + state.pending_creates,
                MAX_OPEN_HANDLES
            );
        }
        drop((answer, guard));
        backend.close();
        drop(handles);
    }

    #[tokio::test]
    async fn failed_create_preserves_remote_status_without_allocating_a_live_handle() {
        let (mut backend, session, mut events) = setup();
        let (answer, guard) = session.submit_open(create()).unwrap();
        register(&mut events, 1);
        backend
            .on_create_complete(&DeviceCreateResponse {
                device_io_reply: header(1, NtStatus::ACCESS_DENIED),
                file_id: 0,
                information: Information::empty(),
            })
            .unwrap();
        let reply = answer.await.unwrap().unwrap();
        assert_eq!(
            reply.response.device_io_reply.io_status,
            NtStatus::ACCESS_DENIED
        );
        assert!(reply.handle.is_none());
        drop(guard);
        assert!(!session.is_closed());
        assert_eq!(session.state().pending_creates, 0);
        assert!(session.state().handles.is_empty());
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn removed_device_owners_cannot_close_a_reused_device_file_id() {
        let (mut backend, old, mut events) = setup();
        let old_handle = owned_handle(&mut backend, &old, &mut events, 1, 60).await;
        backend.on_device_remove(&[7]);
        assert!(backend.session.activate(7));
        let new = backend.session.for_device(7);
        drop(old_handle);
        assert!(events.try_recv().is_err());
        let new_handle = owned_handle(&mut backend, &new, &mut events, 2, 60).await;
        assert_eq!(new.state().handles.len(), 1);
        backend.close();
        drop(new_handle);
        tokio::task::yield_now().await;
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn duplicate_close_waiter_busy_does_not_replace_canonical_cleanup_ownership() {
        let (mut backend, session, mut events) = setup();
        let handle = owned_handle(&mut backend, &session, &mut events, 1, 61).await;
        let key = handle.key;
        let mut close = Box::pin(handle.close());
        poll_close_once(close.as_mut()).await;
        let (duplicate, _receiver) = oneshot::channel();
        assert_eq!(
            session.queue_close(key, Some(duplicate)).unwrap_err(),
            RequestError::Busy
        );
        assert_eq!(next_close(&mut events, 2).await, 61);
        backend
            .on_close_complete(&DeviceCloseResponse {
                device_io_response: header(2, NtStatus::SUCCESS),
            })
            .unwrap();
        assert_eq!(
            close.await.unwrap().device_io_response.io_status,
            NtStatus::SUCCESS
        );
        assert!(session.state().handles.is_empty());
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn stale_cleanup_callback_dropped_after_backend_close_cannot_disconnect_replacement() {
        let (mut backend, session, mut events) = setup();
        drop(owned_handle(&mut backend, &session, &mut events, 1, 62).await);
        let event = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .unwrap()
            .unwrap();
        let ServerEvent::RdpdrWithCompletionId {
            registered,
            is_current,
            ..
        } = event
        else {
            panic!("cleanup close");
        };
        backend.close();
        assert!(!is_current());
        drop(registered);
        tokio::task::yield_now().await;
        assert!(events.try_recv().is_err());
        assert!(!session.state().backend_alive);
    }

    #[tokio::test]
    async fn raw_lifecycle_requests_cannot_bypass_raii_ownership() {
        let (mut backend, session, mut events) = setup();
        assert_eq!(
            session.request(create()).await.unwrap_err(),
            RequestError::InvalidResponse
        );
        assert_eq!(
            session.open(read(1)).await.unwrap_err(),
            RequestError::InvalidResponse
        );
        assert!(events.try_recv().is_err());
        let handle = owned_handle(&mut backend, &session, &mut events, 1, 63).await;
        assert_eq!(
            session
                .request(RdpdrServerMessage::Close {
                    device_id: 7,
                    file_id: 63
                })
                .await
                .unwrap_err(),
            RequestError::InvalidResponse
        );
        assert_eq!(session.state().handles.len(), 1);
        assert!(events.try_recv().is_err());
        drop(handle);
        assert_eq!(next_close(&mut events, 2).await, 63);
        backend
            .on_close_complete(&DeviceCloseResponse {
                device_io_response: header(2, NtStatus::SUCCESS),
            })
            .unwrap();
        assert!(session.state().handles.is_empty());
    }

    #[tokio::test]
    async fn canceled_unsent_create_keeps_admission_until_its_event_is_discarded() {
        let (_backend, session, mut events) = setup();
        let (answer, guard) = session.submit_open(create()).unwrap();
        drop((answer, guard));
        assert_eq!(session.state().pending_creates, 1);
        let ServerEvent::RdpdrWithCompletionId {
            registered,
            is_current,
            ..
        } = events.try_recv().unwrap()
        else {
            panic!("create");
        };
        assert!(!is_current());
        drop(registered);
        assert_eq!(session.state().pending_creates, 0);
        assert!(session.state().pending.is_empty());
        assert!(!session.is_closed());
        assert!(events.try_recv().is_err());
    }
}
