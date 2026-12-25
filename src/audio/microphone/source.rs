use std::sync::Arc;
use std::time::Duration;

use ironrdp_rdpsnd::pdu::AudioFormat;
use pipewire as pw;
use pw::spa;
use pw::spa::pod::Pod;

use super::Session;

pub(super) fn run(session: &Arc<Session>, format: &AudioFormat) -> anyhow::Result<()> {
    if !session.is_live() {
        return Ok(());
    }
    pw::init();
    let mainloop = pw::main_loop::MainLoopBox::new(None)?;
    let context = pw::context::ContextBox::new(mainloop.loop_(), None)?;
    let core = context.connect(None)?;

    let props = pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_CLASS => "Audio/Source",
        *pw::keys::NODE_NAME => "hypr_rdp_mic",
        *pw::keys::NODE_DESCRIPTION => "RDP Microphone",
        *pw::keys::NODE_VIRTUAL => "true",
        *pw::keys::NODE_PAUSE_ON_IDLE => "true",
        *pw::keys::APP_NAME => "hypr-rdp",
    };
    let stream = pw::stream::StreamBox::new(&core, "RDP Microphone", props)?;

    let stride = usize::from(format.n_block_align);
    let fallback_frames = (format.n_samples_per_sec / 50) as usize;
    let demand_session = session.clone();
    let audio_session = session.clone();
    let _listener = stream
        .add_local_listener_with_user_data(())
        .state_changed(move |_, _, old, new| {
            if old != new {
                tracing::trace!(?old, ?new, "RDP microphone PipeWire state");
            }
            demand_session.set_demand(new == pw::stream::StreamState::Streaming);
        })
        .process(move |stream, _| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let requested = usize::try_from(buffer.requested()).unwrap_or(usize::MAX);
            let frames = if requested == 0 {
                fallback_frames
            } else {
                requested
            };
            let Some(data) = buffer.datas_mut().first_mut() else {
                return;
            };
            let size = if let Some(slice) = data.data() {
                let size = frames.min(slice.len() / stride) * stride;
                audio_session.fill_audio(&mut slice[..size]);
                size
            } else {
                0
            };
            let chunk = data.chunk_mut();
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = stride as i32;
            *chunk.size_mut() = size as u32;
        })
        .register()?;

    let mut audio = spa::param::audio::AudioInfoRaw::new();
    audio.set_format(spa::param::audio::AudioFormat::S16LE);
    audio.set_rate(format.n_samples_per_sec);
    audio.set_channels(u32::from(format.n_channels));
    let mut positions = [0; spa::param::audio::MAX_CHANNELS];
    if format.n_channels == 1 {
        positions[0] = spa::sys::SPA_AUDIO_CHANNEL_MONO;
    } else {
        positions[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
        positions[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
    }
    audio.set_position(positions);

    let (serialized, _) = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(spa::pod::Object {
            type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
            id: spa::param::ParamType::EnumFormat.as_raw(),
            properties: audio.into(),
        }),
    )
    .map_err(|error| anyhow::anyhow!("could not serialize microphone audio format: {error:?}"))?;
    let bytes = serialized.into_inner();
    let pod = Pod::from_bytes(&bytes)
        .ok_or_else(|| anyhow::anyhow!("invalid microphone audio format"))?;
    if !session.is_live() {
        return Ok(());
    }
    stream.connect(
        spa::utils::Direction::Output,
        None,
        pw::stream::StreamFlags::MAP_BUFFERS,
        &mut [pod],
    )?;
    while session.is_live() {
        mainloop.loop_().iterate(Duration::from_millis(50));
        match stream.state() {
            pw::stream::StreamState::Error(error) => anyhow::bail!("{error}"),
            pw::stream::StreamState::Unconnected => break,
            _ => {}
        }
    }
    Ok(())
}
