//! Optional client-to-server audio via MS-RDPEAI.
mod source;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;

use ironrdp_dvc::DrdynvcServer;
use ironrdp_pdu::rdp::client_info::ClientInfoFlags;
use ironrdp_rdpeai::server::RdpeaiServer;
use ironrdp_rdpsnd::pdu::{AudioFormat, WaveFormat};
use ironrdp_server::{
    DynamicChannelFactory, RdpeaiServerBackend, RdpeaiServerMessage, ServerEvent,
};
use tokio::sync::mpsc::UnboundedSender;

type EventSender = UnboundedSender<ServerEvent>;

#[derive(Clone, Default)]
pub(crate) struct ClientConsent(Arc<ConsentState>);

#[derive(Default)]
struct ConsentState {
    sender: OnceLock<EventSender>,
    session: Mutex<Option<Arc<Session>>>,
}

impl ClientConsent {
    pub(crate) fn factory(&self) -> Box<dyn DynamicChannelFactory> {
        Box::new(Factory(self.clone()))
    }

    pub(crate) fn set_sender(&self, sender: EventSender) {
        let _ = self.0.sender.set(sender);
    }

    pub(crate) fn update(&self, flags: ClientInfoFlags) {
        self.reset();
        if flags.contains(ClientInfoFlags::AUDIO_CAPTURE) {
            if let Some(sender) = self.0.sender.get() {
                *self.0.session.lock().unwrap() = Some(Session::new(sender.clone()));
            }
        }
    }

    pub(crate) fn reset(&self) {
        let session = self.0.session.lock().unwrap().take();
        if let Some(session) = session {
            session.end();
        }
    }

    fn session(&self) -> Option<Arc<Session>> {
        self.0.session.lock().unwrap().clone()
    }
}

struct Factory(ClientConsent);

impl DynamicChannelFactory for Factory {
    fn attach(&self, channels: DrdynvcServer) -> DrdynvcServer {
        let id = Arc::new(OnceLock::new());
        let backend = Input::new(id.clone(), Some(self.0.clone()), None);
        let channels = channels.with_dynamic_channel(RdpeaiServer::new(Box::new(backend)));
        if let Some(channel_id) = channels.get_channel_id_by_type::<RdpeaiServer>() {
            let _ = id.set(channel_id);
        }
        channels
    }
}

struct Input {
    id: Arc<OnceLock<u32>>,
    consent: Option<ClientConsent>,
    session: Option<Arc<Session>>,
    formats: Vec<AudioFormat>,
}

impl Input {
    fn new(
        id: Arc<OnceLock<u32>>,
        consent: Option<ClientConsent>,
        session: Option<Arc<Session>>,
    ) -> Self {
        Self {
            id,
            consent,
            session,
            formats: [48000, 44100, 24000, 22050, 16000, 8000]
                .into_iter()
                .flat_map(|rate| [pcm(rate, 1), pcm(rate, 2)])
                .collect(),
        }
    }
}

impl RdpeaiServerBackend for Input {
    fn supported_formats(&self) -> &[AudioFormat] {
        &self.formats
    }

    fn on_formats_negotiated(&mut self, formats: &[AudioFormat]) {
        let Some(&id) = self.id.get() else { return };
        // Initial channels are attached before authentication. Resolve consent
        // after activation, when the authenticated client's flags are known.
        if let Some(consent) = self.consent.take() {
            self.session = consent.session();
        }
        if let Some(session) = &self.session {
            session.negotiated(id, formats, &self.formats);
        }
    }

    fn on_open_reply(&mut self, result: i32) {
        if let (Some(session), Some(&id)) = (&self.session, self.id.get()) {
            session.open_reply(id, result);
        }
    }

    fn on_audio_data(&mut self, format: &AudioFormat, data: &[u8]) {
        if let (Some(session), Some(&id)) = (&self.session, self.id.get()) {
            session.push_audio(id, format, data);
        }
    }

    fn on_close(&mut self) {
        if let (Some(session), Some(&id)) = (self.session.take(), self.id.get()) {
            session.channel_closed(id);
        }
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        self.on_close();
    }
}

fn pcm(rate: u32, channels: u16) -> AudioFormat {
    AudioFormat {
        format: WaveFormat::PCM,
        n_channels: channels,
        n_samples_per_sec: rate,
        n_avg_bytes_per_sec: rate * u32::from(channels) * 2,
        n_block_align: channels * 2,
        bits_per_sample: 16,
        data: None,
    }
}

enum ChannelPhase {
    Negotiating,
    Ready(u32),
    Opening { _validity: EventValidity },
    Recording,
    Failed,
    Closing { _validity: EventValidity },
}

struct EventValidity(Arc<AtomicBool>);

impl EventValidity {
    fn new() -> (Self, Box<dyn Fn() -> bool + Send>) {
        let valid = Arc::new(AtomicBool::new(true));
        let check = valid.clone();
        (Self(valid), Box::new(move || check.load(Ordering::Acquire)))
    }
}

impl Drop for EventValidity {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct Channel {
    id: u32,
    phase: ChannelPhase,
}

struct Session {
    sender: EventSender,
    state: Mutex<State>,
}

struct State {
    live: bool,
    demand: bool,
    channel: Option<Channel>,
    creating: bool,
    audio: Option<AudioQueue>,
    source_worker: Option<JoinHandle<()>>,
}

impl Session {
    fn new(sender: EventSender) -> Arc<Self> {
        Arc::new(Self {
            sender,
            state: Mutex::new(State {
                live: true,
                demand: false,
                channel: None,
                creating: false,
                audio: None,
                source_worker: None,
            }),
        })
    }

    fn negotiated(self: &Arc<Self>, id: u32, formats: &[AudioFormat], offered: &[AudioFormat]) {
        let mut state = self.state.lock().unwrap();
        if !state.live {
            return;
        }
        if state.channel.as_ref().is_some_and(|channel| {
            channel.id != id || !matches!(channel.phase, ChannelPhase::Negotiating)
        }) {
            return;
        }

        let preferred = state.audio.as_ref().map(|audio| &audio.format);
        let Some((index, chosen)) = formats.iter().enumerate().find(|(_, format)| {
            preferred.map_or_else(
                || {
                    offered
                        .iter()
                        .any(|offer| offer.matches_for_negotiation(format))
                },
                |preferred| preferred.matches_for_negotiation(format),
            )
        }) else {
            return;
        };
        let Ok(index) = u32::try_from(index) else {
            return;
        };
        let format = pcm(chosen.n_samples_per_sec, chosen.n_channels);
        state.channel = Some(Channel {
            id,
            phase: ChannelPhase::Ready(index),
        });

        if state.audio.is_some() {
            self.start_capture(&mut state);
            return;
        }
        state.audio = Some(AudioQueue::new(format.clone()));
        let session = self.clone();
        let spawned = std::thread::Builder::new()
            .name("rdp-microphone".into())
            .spawn(move || {
                if let Err(error) = source::run(&session, &format) {
                    tracing::warn!(%error, "RDP microphone source stopped");
                }
                session.set_demand(false);
            });
        match spawned {
            Ok(worker) => state.source_worker = Some(worker),
            Err(error) => {
                state.audio = None;
                tracing::warn!(%error, "Could not start RDP microphone source");
            }
        }
    }

    fn is_live(&self) -> bool {
        self.state.lock().unwrap().live
    }

    fn end(&self) {
        let worker = {
            let mut state = self.state.lock().unwrap();
            state.live = false;
            state.channel = None;
            state.demand = false;
            state.audio = None;
            state.source_worker.take()
        };
        // Finish dropping this session's PipeWire stream before a reconnect
        // can publish another source with the same name.
        if let Some(worker) = worker {
            let _ = worker.join();
        }
    }

    fn set_demand(self: &Arc<Self>, demand: bool) {
        let mut state = self.state.lock().unwrap();
        if !state.live || state.demand == demand {
            return;
        }
        state.demand = demand;
        if demand {
            self.start_capture(&mut state);
        } else {
            self.close_channel(&mut state);
            if let Some(audio) = &mut state.audio {
                audio.bytes.clear();
            }
        }
    }

    fn start_capture(self: &Arc<Self>, state: &mut State) {
        if !state.live || !state.demand {
            return;
        }
        let Some(channel) = &mut state.channel else {
            self.create_channel(state);
            return;
        };
        let ChannelPhase::Ready(initial_format) = channel.phase else {
            return;
        };
        let Some(audio) = &state.audio else { return };
        let (validity, is_current) = EventValidity::new();
        channel.phase = ChannelPhase::Opening {
            _validity: validity,
        };
        if self
            .sender
            .send(ServerEvent::RdpeaiWithValidity {
                message: RdpeaiServerMessage::OpenOnChannel {
                    channel_id: channel.id,
                    frames_per_packet: audio.format.n_samples_per_sec / 50,
                    initial_format,
                    capture_format: audio.format.clone(),
                },
                is_current,
            })
            .is_err()
        {
            channel.phase = ChannelPhase::Failed;
        }
    }

    fn create_channel(self: &Arc<Self>, state: &mut State) {
        if state.creating {
            return;
        }
        let session = self.clone();
        state.creating = self
            .sender
            .send(ServerEvent::CreateDynamicChannel(Box::new(move |id| {
                let mut state = session.state.lock().unwrap();
                state.creating = false;
                if !state.live {
                    // A stale event has no authority to open a microphone.
                    return Box::new(RdpeaiServer::new(Box::new(
                        ironrdp_server::NoopRdpeaiServerBackend,
                    )));
                }
                state.channel = Some(Channel {
                    id,
                    phase: ChannelPhase::Negotiating,
                });
                if !state.demand {
                    session.close_channel(&mut state);
                }
                Box::new(RdpeaiServer::new(Box::new(Input::new(
                    Arc::new(OnceLock::from(id)),
                    None,
                    Some(session.clone()),
                ))))
            })))
            .is_ok();
    }

    fn close_channel(&self, state: &mut State) {
        let Some(channel) = &mut state.channel else {
            return;
        };
        if matches!(channel.phase, ChannelPhase::Closing { .. }) {
            return;
        }
        // MS-RDPEAI has no Stop PDU. Tear down the DVC to release the
        // client capture device, and negotiate a new one on the next demand.
        let (validity, is_current) = EventValidity::new();
        channel.phase = ChannelPhase::Closing {
            _validity: validity,
        };
        if self
            .sender
            .send(ServerEvent::CloseDynamicChannel {
                channel_id: channel.id,
                is_current,
            })
            .is_err()
        {
            state.channel = None;
        }
    }

    fn channel_closed(self: &Arc<Self>, id: u32) {
        let mut state = self.state.lock().unwrap();
        let Some(channel) = state.channel.take_if(|channel| channel.id == id) else {
            return;
        };
        if let Some(audio) = &mut state.audio {
            audio.bytes.clear();
        }
        // A new reader may have appeared while our Close was being sent.
        if matches!(channel.phase, ChannelPhase::Closing { .. }) {
            self.start_capture(&mut state);
        }
    }

    fn open_reply(&self, id: u32, result: i32) {
        let mut state = self.state.lock().unwrap();
        if !state.live || !state.demand {
            return;
        }
        let Some(channel) = &mut state.channel else {
            return;
        };
        if channel.id == id && matches!(channel.phase, ChannelPhase::Opening { .. }) {
            channel.phase = if result >= 0 {
                ChannelPhase::Recording
            } else {
                ChannelPhase::Failed
            };
        }
    }

    fn push_audio(&self, id: u32, format: &AudioFormat, data: &[u8]) {
        let Ok(mut state) = self.state.try_lock() else {
            return;
        };
        if !state.live
            || !state.demand
            || !state.channel.as_ref().is_some_and(|channel| {
                channel.id == id && matches!(channel.phase, ChannelPhase::Recording)
            })
        {
            return;
        }
        if let Some(audio) = &mut state.audio {
            if audio.format.matches_for_negotiation(format) {
                audio.push(data);
            }
        }
    }

    fn fill_audio(&self, out: &mut [u8]) {
        if let Ok(mut state) = self.state.try_lock() {
            if state.live && state.demand {
                if let Some(audio) = &mut state.audio {
                    audio.fill(out);
                    return;
                }
            }
        }
        out.fill(0);
    }
}

struct AudioQueue {
    format: AudioFormat,
    bytes: VecDeque<u8>,
    limit: usize,
}

impl AudioQueue {
    fn new(format: AudioFormat) -> Self {
        let limit = (format.n_avg_bytes_per_sec / 10) as usize;
        Self {
            format,
            bytes: VecDeque::with_capacity(limit),
            limit,
        }
    }

    fn push(&mut self, data: &[u8]) {
        if !data
            .len()
            .is_multiple_of(self.format.n_block_align as usize)
        {
            return;
        }
        let data = &data[data.len().saturating_sub(self.limit)..];
        let discard = (self.bytes.len() + data.len()).saturating_sub(self.limit);
        self.bytes.drain(..discard);
        self.bytes.extend(data);
    }

    fn fill(&mut self, out: &mut [u8]) {
        let count = self.bytes.len().min(out.len());
        for (slot, byte) in out[..count].iter_mut().zip(self.bytes.drain(..count)) {
            *slot = byte;
        }
        out[count..].fill(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    fn session_with_source() -> (Arc<Session>, mpsc::UnboundedReceiver<ServerEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let session = Session::new(tx);
        session.state.lock().unwrap().audio = Some(AudioQueue::new(pcm(48000, 1)));
        (session, rx)
    }

    #[test]
    fn consent_is_scoped_to_the_authenticated_connection() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let consent = ClientConsent::default();
        consent.set_sender(tx);
        consent.update(ClientInfoFlags::empty());
        assert!(consent.session().is_none());

        consent.update(ClientInfoFlags::AUDIO_CAPTURE);
        let first = consent.session().unwrap();
        consent.update(ClientInfoFlags::AUDIO_CAPTURE);
        let second = consent.session().unwrap();
        assert!(!first.is_live());
        assert!(second.is_live());
        consent.reset();
        assert!(!second.is_live());
        assert!(consent.session().is_none());
    }

    #[test]
    fn reader_demand_opens_the_negotiated_channel_and_can_reopen_it() {
        let (session, mut rx) = session_with_source();
        let mono = pcm(48000, 1);
        let stereo = pcm(44100, 2);

        session.negotiated(
            4,
            std::slice::from_ref(&stereo),
            &[mono.clone(), stereo.clone()],
        );
        assert!(session.state.lock().unwrap().channel.is_none());
        session.negotiated(4, &[stereo, mono.clone()], std::slice::from_ref(&mono));

        assert!(rx.try_recv().is_err());
        session.set_demand(true);
        session.set_demand(true);
        let ServerEvent::RdpeaiWithValidity {
            message:
                RdpeaiServerMessage::OpenOnChannel {
                    channel_id: 4,
                    frames_per_packet: 960,
                    initial_format: 1,
                    capture_format,
                },
            is_current: open_is_current,
        } = rx.try_recv().unwrap()
        else {
            panic!("expected Open on the negotiated PCM index")
        };
        assert_eq!(capture_format, mono);
        assert!(open_is_current());
        assert!(rx.try_recv().is_err());

        session.set_demand(false);
        assert!(!open_is_current());
        let ServerEvent::CloseDynamicChannel {
            channel_id: 4,
            is_current: close_is_current,
        } = rx.try_recv().unwrap()
        else {
            panic!("expected Close on the first channel")
        };
        assert!(close_is_current());

        // A reader returning before Close dispatch must wait for the new channel.
        session.set_demand(true);
        session.open_reply(4, 0);
        session.push_audio(4, &mono, &[1, 2]);
        let mut samples = [255; 2];
        session.fill_audio(&mut samples);
        assert_eq!(samples, [0; 2]);
        assert!(rx.try_recv().is_err());
        session.channel_closed(4);
        assert!(!close_is_current());
        let ServerEvent::CreateDynamicChannel(create) = rx.try_recv().unwrap() else {
            panic!("expected the fresh channel");
        };
        let replacement = create(5);
        assert!(rx.try_recv().is_err());

        session.negotiated(5, std::slice::from_ref(&mono), std::slice::from_ref(&mono));
        let ServerEvent::RdpeaiWithValidity {
            message:
                RdpeaiServerMessage::OpenOnChannel {
                    channel_id: 5,
                    initial_format: 0,
                    ..
                },
            is_current,
        } = rx.try_recv().unwrap()
        else {
            panic!("expected Open on the replacement channel")
        };
        assert!(is_current());
        session.channel_closed(4);
        session.open_reply(5, 0);
        assert!(!is_current());
        session.push_audio(4, &mono, &[9, 9]);
        session.push_audio(5, &mono, &[3, 4]);
        session.fill_audio(&mut samples);
        assert_eq!(samples, [3, 4]);
        drop(replacement);
        assert!(session.state.lock().unwrap().channel.is_none());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn dropping_demand_while_a_channel_is_being_created_cancels_the_channel() {
        let (session, mut rx) = session_with_source();
        session.set_demand(true);
        let ServerEvent::CreateDynamicChannel(create) = rx.try_recv().unwrap() else {
            panic!("expected channel creation");
        };
        session.set_demand(false);
        let pending = create(3);
        let ServerEvent::CloseDynamicChannel {
            channel_id: 3,
            is_current,
        } = rx.try_recv().unwrap()
        else {
            panic!("expected Close on the pending channel")
        };
        assert!(is_current());
        let formats = [pcm(48000, 1)];
        session.negotiated(3, &formats, &formats);
        assert!(rx.try_recv().is_err());
        drop(pending);
        assert!(!is_current());
        assert!(session.state.lock().unwrap().channel.is_none());
    }

    #[test]
    fn disconnect_invalidates_queued_control_events_and_clears_audio() {
        let (session, mut rx) = session_with_source();
        let format = pcm(48000, 1);
        let formats = [format];
        session.negotiated(4, &formats, &formats);
        session.set_demand(true);
        let ServerEvent::RdpeaiWithValidity {
            is_current: open_is_current,
            ..
        } = rx.try_recv().unwrap()
        else {
            panic!("expected Open")
        };
        session.open_reply(4, 0);
        session.push_audio(4, &formats[0], &[1, 2]);
        session.set_demand(false);
        let ServerEvent::CloseDynamicChannel {
            is_current: close_is_current,
            ..
        } = rx.try_recv().unwrap()
        else {
            panic!("expected Close")
        };
        session.end();
        assert!(!open_is_current());
        assert!(!close_is_current());
        let mut output = [255; 2];
        session.fill_audio(&mut output);
        assert_eq!(output, [0; 2]);
    }

    #[test]
    fn audio_queue_bounds_latency_and_fills_underruns_with_silence() {
        let mut queue = AudioQueue::new(pcm(8000, 2));
        let limit = queue.limit;
        queue.push(&vec![1; limit]);
        queue.push(&[2; 4]);
        queue.push(&[3; 3]);
        assert_eq!(queue.bytes.len(), limit);
        let mut out = vec![255; limit + 4];
        queue.fill(&mut out);
        assert!(out[..limit - 4].iter().all(|&b| b == 1));
        assert_eq!(out[limit - 4..], [2, 2, 2, 2, 0, 0, 0, 0]);
        queue.push(&[vec![1; 4], vec![4; limit]].concat());
        queue.fill(&mut out);
        assert!(out[..limit].iter().all(|&b| b == 4));
    }
}
