mod client_display;
mod config_reload;
mod damage;
#[cfg(feature = "vaapi")]
pub mod dmabuf;
mod frame;
mod scale;
mod session_memory;
mod update_channel;
mod wayland;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use ironrdp_displaycontrol::pdu::{DisplayControlMonitorLayout, MonitorOrientation};
use ironrdp_server::{
    DesktopSize, DisplayContext, DisplayUpdate, RdpServerDisplay, RdpServerDisplayUpdates,
    ServerError, ServerErrorExt as _, ServerResult,
};
use tokio::sync::Mutex;

use crate::egfx::{EgfxShared, H264BackendPolicy, H264RateControl};
use crate::input::{PreparedOutputLayout, SharedOutputLayout};
use update_channel::{display_update_channel, DisplayUpdateReceiver, DisplayUpdateSender};

pub(crate) use wayland::HeadlessOutputGuard;

const H264_SOFTWARE_MAX_LONG_DIMENSION: u32 = 3840;
const H264_SOFTWARE_MAX_SHORT_DIMENSION: u32 = 2160;
const DISPLAYCONTROL_MAX_PRESENTATION_AREA: u64 = 3840 * 2400;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureMode {
    /// ext-image-copy-capture-v1
    Ext,
    /// wlr-screencopy-v1
    Wlr,
}

/// Inner state for display capture. Held behind Arc<Mutex<>> so that
/// server::run() can call shutdown() independently of RdpServer's drop.
struct HyprDisplayInner {
    width: u16,
    height: u16,
    resolution: (u32, u32),
    capture_mode: CaptureMode,
    output_name: String,
    egfx_shared: Option<Arc<EgfxShared>>,
    output_layout: Arc<SharedOutputLayout>,
    update_tx: DisplayUpdateSender,
    update_rx: Option<DisplayUpdateReceiver>,
    bitrate: u32,
    quality: u8,
    rate_control: H264RateControl,
    h264_backend: H264BackendPolicy,
    fps: u32,
    output: Option<String>,
    headless_scale: f64,
    follow_client_display: bool,
    resolution_fixed: bool,
    stop_flag: Arc<AtomicBool>,
    capture_handle: Option<std::thread::JoinHandle<()>>,
    headless_guard: Option<HeadlessOutputGuard>,
    pending_initial_resize: Option<DesktopSize>,
    resize_gate: Arc<Mutex<()>>,
    closed: bool,
    output_size_unconfirmed: bool,
    /// Startup geometry a managed headless output returns to once its session
    /// ends. `None` for a physical output, which hypr-rdp never resizes.
    idle_resolution: Option<(u32, u32)>,
    idle_scale: Option<f64>,
    /// Re-applies the managed headless monitor rule after Hyprland config
    /// reloads. `None` for physical outputs and unit-test fixtures.
    reload_watcher: Option<config_reload::ManagedHeadlessReloadWatcher>,
}

impl HyprDisplayInner {
    /// Explicit shutdown: stop watcher and capture thread → join → remove headless output.
    fn shutdown(&mut self) {
        self.closed = true;
        if let Some(mut watcher) = self.reload_watcher.take() {
            watcher.join();
        }
        self.stop_flag.store(true, Ordering::Release);
        if let Some(handle) = self.capture_handle.take() {
            let _ = handle.join();
        }
        // Thread exited, Wayland connection closed. Safe to remove output.
        drop(self.headless_guard.take());
    }
}

impl Drop for HyprDisplayInner {
    fn drop(&mut self) {
        // Safety net: if shutdown() was not called (e.g. early error in setup()),
        // ensure capture thread is joined before headless_guard drops.
        self.shutdown();
    }
}

/// Shared handle to HyprDisplayInner for explicit shutdown from server::run().
#[derive(Clone)]
pub struct HyprDisplayHandle {
    inner: Arc<Mutex<HyprDisplayInner>>,
    /// Bumped when an authenticated session starts. A restore scheduled at a
    /// session end applies only while no newer session has started.
    session_epoch: Arc<AtomicU64>,
}

/// Receives IronRDP session boundaries for the managed-output lifecycle.
///
/// IronRDP calls `on_connection_info` once per connection (not on
/// reactivation) and `on_disconnected` before it serves any successor, so a
/// start/end pair brackets exactly one client session.
pub struct HyprDisplaySessionSink {
    handle: HyprDisplayHandle,
    active: bool,
}

impl HyprDisplaySessionSink {
    pub fn session_started(&mut self) {
        self.handle.session_epoch.fetch_add(1, Ordering::AcqRel);
        self.active = true;
    }

    /// Schedules restoring the managed output for the session that just ended.
    pub fn session_ended(&mut self) {
        let Some(epoch) = self.end_session() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::warn!("No async runtime at session end; managed output not restored");
            return;
        };
        let handle = self.handle.clone();
        runtime.spawn(async move { handle.restore_after_session(epoch).await });
    }

    /// The epoch to restore for, or `None` when no session had started (a
    /// connection that failed before setup cannot have resized anything).
    fn end_session(&mut self) -> Option<u64> {
        std::mem::take(&mut self.active).then(|| self.handle.session_epoch.load(Ordering::Acquire))
    }
}

impl HyprDisplayHandle {
    pub fn session_sink(&self) -> HyprDisplaySessionSink {
        HyprDisplaySessionSink {
            handle: self.clone(),
            active: false,
        }
    }

    async fn restore_after_session(&self, epoch: u64) {
        let resize_output = {
            let inner = self.inner.lock().await;
            output_resizer(inner.output.is_some(), inner.follow_client_display)
        };
        self.restore_after_session_with(
            epoch,
            resize_output,
            SharedOutputLayout::update_from_output_with_presentation,
        )
        .await;
    }

    /// Returns a managed headless output to its startup geometry after the
    /// session identified by `epoch` ended, unless a newer session started or
    /// the display closed meanwhile. Serialized with every other resize.
    async fn restore_after_session_with(
        &self,
        epoch: u64,
        resize_headless: impl FnMut(&str, u32, u32, f64) -> Result<()> + Send + 'static,
        refresh_layout: impl FnMut(&SharedOutputLayout, &str, (u32, u32)) -> Result<()> + Send + 'static,
    ) {
        let gate = Arc::clone(&self.inner.lock().await.resize_gate);
        let permit = gate.lock_owned().await;
        let lease = Arc::clone(&self.inner);
        let session_epoch = Arc::clone(&self.session_epoch);
        // The IPC resize blocks; the permit keeps it ordered against a
        // reconnect's initial resize, which waits on the same gate.
        let worker = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut inner = lease.blocking_lock();
            if inner.closed || session_epoch.load(Ordering::Acquire) != epoch {
                return;
            }
            let Some((width, height)) = inner.idle_resolution else {
                return;
            };
            let scale = inner.idle_scale.unwrap_or(inner.headless_scale);
            if inner.resolution == (width, height)
                && inner.headless_scale == scale
                && !inner.output_size_unconfirmed
            {
                return;
            }
            let decision = ResizeDecision {
                target: ResizeTarget::ManagedHeadlessOutput,
                width,
                height,
            };
            let mut resize_headless = resize_headless;
            let mut refresh_layout = refresh_layout;
            if apply_resize_decision_at_scale_with(
                &mut inner,
                decision,
                scale,
                &mut resize_headless,
                &mut refresh_layout,
            )
            .is_some()
            {
                inner.pending_initial_resize = None;
                tracing::info!(
                    width,
                    height,
                    scale = inner.headless_scale,
                    "Restored managed headless output after the session ended"
                );
            } else {
                tracing::warn!(
                    width,
                    height,
                    "Could not restore managed headless output after the session ended"
                );
            }
        });
        if let Err(error) = worker.await {
            tracing::warn!(%error, "Managed output restore worker failed");
        }
    }

    pub async fn shutdown(&self) {
        let (gate, watcher) = {
            let mut inner = self.inner.lock().await;
            inner.closed = true;
            inner.stop_flag.store(true, Ordering::Release);
            let watcher = inner.reload_watcher.take();
            if let Some(watcher) = &watcher {
                watcher.request_shutdown();
            }
            (Arc::clone(&inner.resize_gate), watcher)
        };
        // Join the reload watcher before acquiring `resize_gate` so an
        // in-flight reapplication finishes without deadlocking shutdown.
        if let Some(mut watcher) = watcher {
            let _ = tokio::task::spawn_blocking(move || watcher.join()).await;
        }
        let permit = gate.lock_owned().await;
        let lease = Arc::clone(&self.inner);
        let _ = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            lease.blocking_lock().shutdown();
        })
        .await;
    }
}

/// Re-apply a managed or opted-in headless output's current monitor rule after a
/// Hyprland config reload, without emitting a client resize or resetting EGFX.
///
/// Serializes on `resize_gate`, releases the `inner` lock across blocking IPC,
/// marks `output_size_unconfirmed` before mutating Hyprland, and refreshes the
/// 1:1 input layout only after both IPC and layout preparation succeed.
/// Returns `false` once the display is closed, dropped, or physical so the
/// watcher can exit.
fn reapply_managed_headless_after_reload_with(
    inner_weak: &Weak<Mutex<HyprDisplayInner>>,
    mut resize_headless: impl FnMut(&str, u32, u32, f64) -> Result<()>,
    mut prepare_layout: impl FnMut(&str, (u32, u32)) -> Result<PreparedOutputLayout>,
) -> bool {
    let Some(inner_arc) = inner_weak.upgrade() else {
        return false;
    };
    let gate = {
        let inner = inner_arc.blocking_lock();
        if inner.closed || (inner.output.is_some() && !inner.follow_client_display) {
            return false;
        }
        Arc::clone(&inner.resize_gate)
    };
    let _permit = gate.blocking_lock();
    let (output_name, width, height, scale) = {
        let mut inner = inner_arc.blocking_lock();
        if inner.closed || (inner.output.is_some() && !inner.follow_client_display) {
            return false;
        }
        inner.output_size_unconfirmed = true;
        (
            inner.output_name.clone(),
            inner.resolution.0,
            inner.resolution.1,
            inner.headless_scale,
        )
    };
    if let Err(error) = resize_headless(&output_name, width, height, scale) {
        tracing::warn!(
            output = %output_name,
            width,
            height,
            scale,
            %error,
            "Failed to re-apply managed headless output after Hyprland config reload"
        );
        return true;
    }
    let prepared = match prepare_layout(&output_name, (width, height)) {
        Ok(prepared) => prepared,
        Err(error) => {
            tracing::warn!(
                output = %output_name,
                width,
                height,
                %error,
                "Failed to refresh input layout after Hyprland config reload"
            );
            return true;
        }
    };
    let mut inner = inner_arc.blocking_lock();
    if inner.closed {
        return false;
    }
    inner.output_layout.apply_prepared(prepared);
    inner.output_size_unconfirmed = false;
    tracing::info!(
        output = %output_name,
        width,
        height,
        scale,
        "Re-applied managed headless output after Hyprland config reload"
    );
    true
}

fn output_resizer(
    external_output: bool,
    follow_client_display: bool,
) -> fn(&str, u32, u32, f64) -> Result<()> {
    match (external_output, follow_client_display) {
        (true, true) => client_display::resize_output,
        (false, true) => client_display::resize_managed_output,
        (_, false) => resize_headless_output,
    }
}

fn resize_headless_output(output_name: &str, width: u32, height: u32, scale: f64) -> Result<()> {
    let mode = format!("{}x{}@60", width, height);
    let rule = wayland::headless_monitor_rule(output_name, &mode, scale);
    crate::hyprland::keyword_monitor(&rule).context("failed to resize headless output")?;
    wayland::wait_for_output_size(output_name, width, height, Duration::from_secs(5))
        .context("headless output did not reach requested size after resize")?;
    Ok(())
}

fn clamp_to_h264_software_limits(width: u32, height: u32) -> (u32, u32) {
    let width = width & !1;
    let height = height & !1;
    if width == 0 || height == 0 {
        return (width, height);
    }

    let long = width.max(height);
    let short = width.min(height);
    if long <= H264_SOFTWARE_MAX_LONG_DIMENSION && short <= H264_SOFTWARE_MAX_SHORT_DIMENSION {
        return (width, height);
    }

    let scale_by_long = H264_SOFTWARE_MAX_LONG_DIMENSION as f64 / long as f64;
    let scale_by_short = H264_SOFTWARE_MAX_SHORT_DIMENSION as f64 / short as f64;
    let scale = scale_by_long.min(scale_by_short).min(1.0);

    let scaled_width = ((width as f64 * scale).floor() as u32).max(2) & !1;
    let scaled_height = ((height as f64 * scale).floor() as u32).max(2) & !1;
    (scaled_width, scaled_height)
}

/// Fit automatic presentation requests to the source without changing their
/// aspect ratio. Repeated normalization must be idempotent.
fn normalize_presentation_size(requested_size: (u32, u32), source_size: (u32, u32)) -> (u32, u32) {
    let (source_w, source_h) = source_size;
    let (width, height) = (requested_size.0 & !1, requested_size.1 & !1);
    if width == 0 || height == 0 || source_w == 0 || source_h == 0 {
        return (0, 0);
    }

    // H.264 dimensions are even and at least two pixels.
    let (fit_w, fit_h) = (source_w.max(2) & !1, source_h.max(2) & !1);
    let (fitted_width, fitted_height) = if width <= fit_w || height <= fit_h {
        (u64::from(width), u64::from(height))
    } else {
        let (requested_w, requested_h) = (u64::from(width), u64::from(height));
        let (fit_w, fit_h) = (u64::from(fit_w), u64::from(fit_h));
        if requested_w * fit_h <= requested_h * fit_w {
            (fit_w, requested_h * fit_w / requested_w)
        } else {
            // AVC444 requires a width divisible by four where possible.
            let padded = requested_w * fit_h / requested_h;
            let padded = if padded >= 4 {
                padded & !3
            } else {
                padded & !1
            };
            (padded, fit_h)
        }
    };

    // Encoder limits last: the fit only shrinks, so clamping after it never
    // undoes the fit, while clamping first can land a pixel under the source
    // and lose the identity geometry.
    clamp_to_h264_software_limits(fitted_width as u32, fitted_height as u32)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ResizeTarget {
    ManagedHeadlessOutput,
    PhysicalPresentation,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ResizeDecision {
    target: ResizeTarget,
    width: u32,
    height: u32,
}

// Recover externally mutated output after canceled/failed preparation, even
// when policy would otherwise skip an unchanged presentation.
fn reconcile_resize_decision(
    inner: &HyprDisplayInner,
    decision: Option<ResizeDecision>,
) -> Option<ResizeDecision> {
    decision.or_else(|| {
        ((inner.output.is_none() || inner.follow_client_display) && inner.output_size_unconfirmed)
            .then_some(ResizeDecision {
                target: ResizeTarget::ManagedHeadlessOutput,
                width: inner.resolution.0,
                height: inner.resolution.1,
            })
    })
}

fn startup_presentation_size(
    physical_output: bool,
    resolution_fixed: bool,
    configured_resolution: (u32, u32),
    source_size: (u32, u32),
) -> (u32, u32) {
    let requested = if physical_output && !resolution_fixed {
        source_size
    } else {
        configured_resolution
    };
    if !physical_output {
        return requested;
    }
    if resolution_fixed {
        // A pinned resolution is the operator's call, upscale included; only
        // the encoder limits still apply.
        return clamp_to_h264_software_limits(requested.0, requested.1);
    }
    normalize_presentation_size(requested, source_size)
}

fn initial_size_resize_decision(
    physical_output: bool,
    resolution_fixed: bool,
    current_resolution: (u32, u32),
    requested_size: (u32, u32),
    source_size: Option<(u32, u32)>,
) -> Option<ResizeDecision> {
    if resolution_fixed {
        return None;
    }

    let (width, height) = if physical_output {
        normalize_presentation_size(requested_size, source_size?)
    } else {
        requested_size
    };
    if width == 0 || height == 0 || (width, height) == current_resolution {
        return None;
    }

    Some(ResizeDecision {
        target: if physical_output {
            ResizeTarget::PhysicalPresentation
        } else {
            ResizeTarget::ManagedHeadlessOutput
        },
        width,
        height,
    })
}

fn display_control_resize_decision(
    layout: &DisplayControlMonitorLayout,
    physical_output: bool,
    resolution_fixed: bool,
    current_resolution: (u32, u32),
    source_size: Option<(u32, u32)>,
) -> Option<ResizeDecision> {
    if resolution_fixed {
        return None;
    }

    let (requested_w, requested_h) = if physical_output {
        physical_display_control_size(layout)?
    } else {
        headless_display_control_size(layout)?
    };
    let (width, height) = if physical_output {
        normalize_presentation_size((requested_w, requested_h), source_size?)
    } else {
        clamp_to_h264_software_limits(requested_w, requested_h)
    };
    if width == 0 || height == 0 || (width, height) == current_resolution {
        return None;
    }

    Some(ResizeDecision {
        target: if physical_output {
            ResizeTarget::PhysicalPresentation
        } else {
            ResizeTarget::ManagedHeadlessOutput
        },
        width,
        height,
    })
}

fn headless_display_control_size(layout: &DisplayControlMonitorLayout) -> Option<(u32, u32)> {
    let monitor = layout
        .monitors()
        .iter()
        .find(|m| m.is_primary())
        .or_else(|| layout.monitors().first())?;
    Some(monitor.dimensions())
}

fn physical_display_control_size(layout: &DisplayControlMonitorLayout) -> Option<(u32, u32)> {
    let [monitor] = layout.monitors() else {
        return None;
    };
    if !monitor.is_primary() || monitor.position() != Some((0, 0)) {
        return None;
    }
    if matches!(
        monitor.orientation(),
        Some(
            MonitorOrientation::Portrait
                | MonitorOrientation::LandscapeFlipped
                | MonitorOrientation::PortraitFlipped
        )
    ) {
        return None;
    }

    let (width, height) = monitor.dimensions();
    if u64::from(width).saturating_mul(u64::from(height)) > DISPLAYCONTROL_MAX_PRESENTATION_AREA {
        return None;
    }

    Some((width, height))
}

fn apply_presentation_state_with(
    inner: &mut HyprDisplayInner,
    width: u32,
    height: u32,
    refresh_layout: impl FnOnce(&SharedOutputLayout, &str, (u32, u32)) -> Result<()>,
) -> Option<DesktopSize> {
    if let Err(e) = refresh_layout(&inner.output_layout, &inner.output_name, (width, height)) {
        tracing::warn!(
            "Failed to refresh input layout after presentation resize: {}",
            e
        );
        return None;
    }

    inner.output_size_unconfirmed = false;
    inner.resolution = (width, height);
    inner.width = width as u16;
    inner.height = height as u16;
    let desktop_size = DesktopSize {
        width: inner.width,
        height: inner.height,
    };

    if let Some(shared) = &inner.egfx_shared {
        shared.set_surface_size(inner.width, inner.height);
        shared.prepare_for_resize(inner.width, inner.height);
    }

    Some(desktop_size)
}

fn apply_resize_decision_with(
    inner: &mut HyprDisplayInner,
    decision: ResizeDecision,
    mut resize_headless: impl FnMut(&str, u32, u32, f64) -> Result<()>,
    mut refresh_layout: impl FnMut(&SharedOutputLayout, &str, (u32, u32)) -> Result<()>,
) -> Option<DesktopSize> {
    let scale = inner.headless_scale;
    apply_resize_decision_at_scale_with(
        inner,
        decision,
        scale,
        &mut resize_headless,
        &mut refresh_layout,
    )
}

fn apply_resize_decision_at_scale_with(
    inner: &mut HyprDisplayInner,
    decision: ResizeDecision,
    scale: f64,
    mut resize_headless: impl FnMut(&str, u32, u32, f64) -> Result<()>,
    mut refresh_layout: impl FnMut(&SharedOutputLayout, &str, (u32, u32)) -> Result<()>,
) -> Option<DesktopSize> {
    let scale =
        if inner.follow_client_display && decision.target == ResizeTarget::ManagedHeadlessOutput {
            match client_display::normalize_scale(decision.width, decision.height, scale) {
                Ok(scale) => scale,
                Err(error) => {
                    tracing::warn!(%error, "Client geometry has no valid compositor scale");
                    return None;
                }
            }
        } else {
            scale
        };
    match decision.target {
        ResizeTarget::ManagedHeadlessOutput => {
            inner.output_size_unconfirmed = true;
            if let Err(e) =
                resize_headless(&inner.output_name, decision.width, decision.height, scale)
            {
                tracing::warn!("Failed to resize headless output: {}", e);
                None
            } else {
                let result = apply_presentation_state_with(
                    inner,
                    decision.width,
                    decision.height,
                    |layout, name, presentation| refresh_layout(layout, name, presentation),
                );
                if result.is_some() {
                    inner.headless_scale = scale;
                }
                result
            }
        }
        ResizeTarget::PhysicalPresentation => apply_presentation_state_with(
            inner,
            decision.width,
            decision.height,
            |layout, name, presentation| refresh_layout(layout, name, presentation),
        ),
    }
}

/// RdpServerDisplay implementation that delegates to HyprDisplayInner.
pub struct HyprDisplay {
    inner: Arc<Mutex<HyprDisplayInner>>,
    resize_output: fn(&str, u32, u32, f64) -> Result<()>,
}

impl HyprDisplay {
    #[allow(clippy::too_many_arguments)]
    pub async fn new(
        resolution: (u32, u32),
        headless_scale: f64,
        follow_client_display: bool,
        capture_mode: CaptureMode,
        egfx_shared: Arc<EgfxShared>,
        output_layout: Arc<SharedOutputLayout>,
        bitrate: u32,
        quality: u8,
        rate_control: H264RateControl,
        fps: u32,
        h264_backend: H264BackendPolicy,
        resolution_fixed: bool,
        output: Option<String>,
    ) -> Result<(Self, HyprDisplayHandle, (u16, u16))> {
        let (tx, rx) = display_update_channel();
        let requested_resolution = resolution;
        let configured_resolution = clamp_to_h264_software_limits(resolution.0, resolution.1);
        if configured_resolution != requested_resolution {
            tracing::warn!(
                requested_w = requested_resolution.0,
                requested_h = requested_resolution.1,
                applied_w = configured_resolution.0,
                applied_h = configured_resolution.1,
                "Configured resolution exceeds H.264 software encoder policy limit; clamping"
            );
        }

        // Create or verify output up front, but defer Wayland capture until a
        // client subscribes to display updates. This keeps idle memory bounded.
        let (output_name, headless_guard) = if let Some(ref name) = output {
            (name.clone(), None)
        } else {
            let stale = wayland::list_stale_headless_outputs().unwrap_or_default();
            if let Some(existing) = stale.into_iter().next() {
                tracing::info!(name = %existing, "Reusing headless output from previous session");
                let mode = format!("{}x{}@60", configured_resolution.0, configured_resolution.1);
                let rule = wayland::headless_monitor_rule(&existing, &mode, headless_scale);
                crate::hyprland::keyword_monitor(&rule)
                    .context("failed to resize reused headless output")?;
                wayland::wait_for_output_size(
                    &existing,
                    configured_resolution.0,
                    configured_resolution.1,
                    Duration::from_secs(5),
                )?;
                (
                    existing.clone(),
                    Some(wayland::HeadlessOutputGuard::adopt(existing)),
                )
            } else {
                let (name, guard) = wayland::create_headless_output(
                    configured_resolution.0,
                    configured_resolution.1,
                    headless_scale,
                )?;
                wayland::wait_for_output_size(
                    &name,
                    configured_resolution.0,
                    configured_resolution.1,
                    Duration::from_secs(5),
                )?;
                (name, Some(guard))
            }
        };

        let capture_info = wayland::output_info(&output_name)
            .context("failed to get initial output dimensions")?;
        // Validate the backend, not its name, before enabling any mutation.
        // Explicit outputs remain externally owned: no guard, idle restoration
        // or position changes; opt-in geometry is reapplied after config reload.
        let headless_scale = if follow_client_display {
            let monitors = crate::hyprland::monitors()?;
            let monitor = client_display::selected_monitor(&monitors, &output_name)?;
            client_display::require_headless(monitor)?;
            client_display::monitor_scale(monitor)?
        } else {
            headless_scale
        };
        let requested_presentation_resolution = if output.is_some() && !resolution_fixed {
            (capture_info.width, capture_info.height)
        } else {
            configured_resolution
        };
        let presentation_resolution = startup_presentation_size(
            output.is_some(),
            resolution_fixed,
            configured_resolution,
            (capture_info.width, capture_info.height),
        );
        if output.is_some() && presentation_resolution != requested_presentation_resolution {
            tracing::info!(
                requested_w = requested_presentation_resolution.0,
                requested_h = requested_presentation_resolution.1,
                source_w = capture_info.width,
                source_h = capture_info.height,
                applied_w = presentation_resolution.0,
                applied_h = presentation_resolution.1,
                "Physical output presentation fitted to encoder limits and captured source"
            );
        }
        output_layout
            .update_from_output_with_presentation(&output_name, presentation_resolution)
            .context("failed to initialize input layout for output")?;

        let stop_flag = Arc::new(AtomicBool::new(false));

        let protocol_name = match capture_mode {
            CaptureMode::Ext => "ext-image-copy-capture-v1",
            CaptureMode::Wlr => "wlr-screencopy-v1",
        };
        tracing::info!(
            width = capture_info.width,
            height = capture_info.height,
            presentation_w = presentation_resolution.0,
            presentation_h = presentation_resolution.1,
            "Display prepared via {}; capture will start on client connection",
            protocol_name
        );

        // A managed headless output starts at the configured presentation; a
        // physical output is never resized by hypr-rdp.
        let is_managed_headless = output.is_none();
        let idle_resolution = is_managed_headless.then_some(presentation_resolution);
        let inner = Arc::new(Mutex::new(HyprDisplayInner {
            width: presentation_resolution.0 as u16,
            height: presentation_resolution.1 as u16,
            resolution: presentation_resolution,
            capture_mode,
            output_name: capture_info.output_name,
            egfx_shared: Some(egfx_shared),
            output_layout,
            update_tx: tx,
            update_rx: Some(rx),
            bitrate,
            quality,
            rate_control,
            h264_backend,
            fps,
            output,
            headless_scale,
            follow_client_display,
            resolution_fixed,
            stop_flag,
            capture_handle: None,
            headless_guard,
            pending_initial_resize: None,
            resize_gate: Arc::new(Mutex::new(())),
            closed: false,
            output_size_unconfirmed: false,
            idle_resolution,
            idle_scale: is_managed_headless.then_some(headless_scale),
            reload_watcher: None,
        }));

        let resize_output = output_resizer(!is_managed_headless, follow_client_display);
        if is_managed_headless || follow_client_display {
            let inner_weak = Arc::downgrade(&inner);
            let watcher = config_reload::ManagedHeadlessReloadWatcher::spawn(move || {
                reapply_managed_headless_after_reload_with(
                    &inner_weak,
                    resize_output,
                    SharedOutputLayout::prepare_from_output_with_presentation,
                )
            })?;
            inner.lock().await.reload_watcher = Some(watcher);
        }

        let dims = (
            presentation_resolution.0 as u16,
            presentation_resolution.1 as u16,
        );
        let handle = HyprDisplayHandle {
            inner: Arc::clone(&inner),
            session_epoch: Arc::new(AtomicU64::new(0)),
        };
        Ok((
            Self {
                inner,
                resize_output,
            },
            handle,
            dims,
        ))
    }

    async fn request_initial_size_with(
        &mut self,
        client_size: DesktopSize,
        resize_headless: impl FnOnce(String, u32, u32, f64) -> Result<()> + Send + 'static,
        prepare_layout: impl FnOnce(&str, (u32, u32)) -> Result<PreparedOutputLayout> + Send + 'static,
    ) -> DesktopSize {
        // Acquire before even a no-op decision: canceled work may have changed
        // the compositor without publishing a new presentation.
        let gate = Arc::clone(&self.inner.lock().await.resize_gate);
        let permit = gate.lock_owned().await;
        let work = {
            let mut inner = self.inner.lock().await;
            let source = inner
                .output_layout
                .snapshot()
                .map(|s| (s.output_w, s.output_h));
            let requested =
                clamp_to_h264_software_limits(client_size.width.into(), client_size.height.into());
            if requested
                != (
                    u32::from(client_size.width) & !1,
                    u32::from(client_size.height) & !1,
                )
            {
                tracing::warn!(
                    requested_w = client_size.width,
                    requested_h = client_size.height,
                    applied_w = requested.0,
                    applied_h = requested.1,
                    "Client requested size exceeds H.264 software encoder policy limit; clamping"
                );
            }
            let decision = initial_size_resize_decision(
                inner.output.is_some() && !inner.follow_client_display,
                inner.resolution_fixed,
                inner.resolution,
                requested,
                source,
            );
            let decision = reconcile_resize_decision(&inner, decision);
            if inner.closed || decision.is_none() {
                tracing::debug!(
                    client_w = client_size.width,
                    client_h = client_size.height,
                    applied_w = inner.width,
                    applied_h = inner.height,
                    resolution_fixed = inner.resolution_fixed,
                    closed = inner.closed,
                    "Client requested initial size; keeping the current presentation"
                );
                return DesktopSize {
                    width: inner.width,
                    height: inner.height,
                };
            }
            let decision = decision.unwrap();
            tracing::info!(client_w = client_size.width, client_h = client_size.height,
                applied_w = decision.width, applied_h = decision.height,
                server_w = inner.width, server_h = inner.height, target = ?decision.target,
                "Client requested initial size; applying presentation resize");
            let scale = if inner.follow_client_display
                && decision.target == ResizeTarget::ManagedHeadlessOutput
            {
                match client_display::normalize_scale(
                    decision.width,
                    decision.height,
                    inner.headless_scale,
                ) {
                    Ok(scale) => scale,
                    Err(error) => {
                        tracing::warn!(%error, "Initial geometry has no valid compositor scale");
                        return DesktopSize {
                            width: inner.width,
                            height: inner.height,
                        };
                    }
                }
            } else {
                inner.headless_scale
            };
            if decision.target == ResizeTarget::ManagedHeadlessOutput {
                inner.output_size_unconfirmed = true;
            }
            (decision, inner.output_name.clone(), scale)
        };
        let lease = Arc::clone(&self.inner);
        let (decision, name, scale) = work;
        let result = tokio::task::spawn_blocking(move || {
            // The lease and permit survive cancellation of the awaiting request.
            if lease.blocking_lock().closed {
                anyhow::bail!("display is closed");
            }
            if decision.target == ResizeTarget::ManagedHeadlessOutput {
                resize_headless(name.clone(), decision.width, decision.height, scale)?;
            }
            let prepared = prepare_layout(&name, (decision.width, decision.height))?;
            Ok::<_, anyhow::Error>((prepared, permit, lease))
        })
        .await;
        let mut inner = self.inner.lock().await;
        match result {
            Ok(Ok((prepared, _permit, _lease))) if !inner.closed => {
                let layout = Arc::clone(&inner.output_layout);
                let size = apply_presentation_state_with(
                    &mut inner,
                    decision.width,
                    decision.height,
                    |_, _, _| {
                        layout.apply_prepared(prepared);
                        Ok(())
                    },
                );
                inner.pending_initial_resize = size;
                if size.is_some() && decision.target == ResizeTarget::ManagedHeadlessOutput {
                    inner.headless_scale = scale;
                }
            }
            Ok(Ok(_)) => {}
            Ok(Err(error)) => tracing::warn!(%error, "Initial resize did not commit"),
            Err(error) => tracing::warn!(%error, "Initial resize worker failed"),
        }
        DesktopSize {
            width: inner.width,
            height: inner.height,
        }
    }

    fn request_layout_dispatch(
        &mut self,
        layout: DisplayControlMonitorLayout,
        resize_headless: impl FnMut(&str, u32, u32, f64) -> Result<()> + Send + 'static,
        refresh_layout: impl FnMut(&SharedOutputLayout, &str, (u32, u32)) -> Result<()> + Send + 'static,
    ) {
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            // IronRDP dispatches `ConnectionOutput::DisplayLayout` directly on
            // the Tokio async task without `spawn_blocking`. Offload locking
            // and blocking compositor IPC so calling `request_layout` from a
            // Tokio worker never panics or stalls the runtime.
            let inner = Arc::clone(&self.inner);
            runtime.spawn(async move {
                let gate = Arc::clone(&inner.lock().await.resize_gate);
                let permit = gate.lock_owned().await;
                let worker = tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    apply_display_control_layout_with(
                        &inner,
                        layout,
                        resize_headless,
                        refresh_layout,
                    );
                });
                if let Err(error) = worker.await {
                    tracing::warn!(%error, "DisplayControl layout worker failed");
                }
            });
            return;
        }

        self.request_layout_with(layout, resize_headless, refresh_layout);
    }

    fn request_layout_with(
        &mut self,
        layout: DisplayControlMonitorLayout,
        resize_headless: impl FnMut(&str, u32, u32, f64) -> Result<()>,
        refresh_layout: impl FnMut(&SharedOutputLayout, &str, (u32, u32)) -> Result<()>,
    ) {
        let gate = Arc::clone(&self.inner.blocking_lock().resize_gate);
        let _permit = gate.blocking_lock();
        apply_display_control_layout_with(&self.inner, layout, resize_headless, refresh_layout);
    }
}

fn apply_display_control_layout_with(
    inner: &Mutex<HyprDisplayInner>,
    layout: DisplayControlMonitorLayout,
    mut resize_headless: impl FnMut(&str, u32, u32, f64) -> Result<()>,
    mut refresh_layout: impl FnMut(&SharedOutputLayout, &str, (u32, u32)) -> Result<()>,
) {
    let monitor = match layout.monitors().iter().find(|m| m.is_primary()) {
        Some(m) => m,
        None => match layout.monitors().first() {
            Some(m) => m,
            None => return,
        },
    };

    let (requested_w, requested_h) = monitor.dimensions();
    let desktop_scale = monitor.desktop_scale_factor();
    let device_scale = monitor.device_scale_factor();
    let physical = monitor.physical_dimensions();

    tracing::info!(
        w = requested_w,
        h = requested_h,
        ?desktop_scale,
        ?device_scale,
        ?physical,
        monitors = layout.monitors().len(),
        "Client requested DisplayControl layout"
    );

    let mut inner = inner.blocking_lock();
    if inner.closed {
        return;
    }
    let source_size = inner
        .output_layout
        .snapshot()
        .map(|snapshot| (snapshot.output_w, snapshot.output_h));
    let decision = display_control_resize_decision(
        &layout,
        inner.output.is_some() && !inner.follow_client_display,
        inner.resolution_fixed,
        inner.resolution,
        source_size,
    );
    let scale = if inner.follow_client_display {
        let (width, height) = if inner.resolution_fixed {
            inner.resolution
        } else {
            clamp_to_h264_software_limits(requested_w, requested_h)
        };
        let requested_scale = desktop_scale
            .map(|percent| f64::from(percent) / 100.0)
            .unwrap_or(inner.headless_scale);
        match client_display::normalize_scale(width, height, requested_scale) {
            Ok(scale) => {
                if (requested_scale - scale).abs() >= 0.00001 {
                    tracing::info!(
                        requested_scale,
                        applied_scale = scale,
                        width,
                        height,
                        "Normalized client DPI to nearest valid Hyprland fractional scale"
                    );
                }
                scale
            }
            Err(error) => {
                tracing::warn!(%error, "Ignoring unsupported client DPI");
                return;
            }
        }
    } else {
        inner.headless_scale
    };
    // A DPI-only layout still mutates the compositor and refreshes input.
    let decision = decision.or_else(|| {
        (inner.follow_client_display && (scale - inner.headless_scale).abs() >= 0.00001).then_some(
            ResizeDecision {
                target: ResizeTarget::ManagedHeadlessOutput,
                width: inner.resolution.0,
                height: inner.resolution.1,
            },
        )
    });
    let Some(decision) = reconcile_resize_decision(&inner, decision) else {
        tracing::trace!(
            resolution_fixed = inner.resolution_fixed,
            physical_output = inner.output.is_some(),
            "Ignoring DisplayControl layout for current output policy"
        );
        return;
    };

    if decision.width != (requested_w & !1) || decision.height != (requested_h & !1) {
        match decision.target {
            ResizeTarget::PhysicalPresentation => {
                tracing::info!(
                    requested_w,
                    requested_h,
                    applied_w = decision.width,
                    applied_h = decision.height,
                    source_w = source_size.map(|(w, _)| w).unwrap_or_default(),
                    source_h = source_size.map(|(_, h)| h).unwrap_or_default(),
                    "DisplayControl presentation fitted to encoder limits and captured source"
                );
            }
            ResizeTarget::ManagedHeadlessOutput => {
                tracing::warn!(
                    requested_w,
                    requested_h,
                    applied_w = decision.width,
                    applied_h = decision.height,
                    "DisplayControl size exceeds H.264 software encoder policy limit; clamping"
                );
            }
        }
    }

    match decision.target {
        ResizeTarget::ManagedHeadlessOutput => {
            tracing::info!(
                w = decision.width,
                h = decision.height,
                "Client requested resize via DisplayControl"
            );

            if let Some(desktop_size) = apply_resize_decision_at_scale_with(
                &mut inner,
                decision,
                scale,
                &mut resize_headless,
                &mut refresh_layout,
            ) {
                let _ = inner.update_tx.send(DisplayUpdate::Resize(desktop_size));
            }
        }
        ResizeTarget::PhysicalPresentation => {
            tracing::info!(
                w = decision.width,
                h = decision.height,
                "Client requested physical-output presentation resize via DisplayControl"
            );
            if let Some(desktop_size) = apply_resize_decision_with(
                &mut inner,
                decision,
                &mut resize_headless,
                &mut refresh_layout,
            ) {
                let _ = inner.update_tx.send(DisplayUpdate::Resize(desktop_size));
            }
        }
    }
}

impl HyprDisplay {
    async fn start_capture_updates(&mut self) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        // A client may skip initial-size negotiation altogether. Capture must
        // still wait for a canceled previous session's external mutation.
        let gate = Arc::clone(&self.inner.lock().await.resize_gate);
        let _permit = gate.lock_owned().await;
        // Extract stop_flag and handle before joining, to avoid holding
        // the Mutex during a blocking join() call.
        let (stop_flag, handle) = {
            let mut inner = self.inner.lock().await;
            if inner.closed {
                return Err(ServerError::reason(
                    "display closed",
                    "capture restart rejected",
                ));
            }
            drop(inner.update_rx.take());
            (Arc::clone(&inner.stop_flag), inner.capture_handle.take())
        };
        stop_flag.store(true, Ordering::Release);
        if let Some(handle) = handle {
            let _ = tokio::task::spawn_blocking(move || {
                session_memory::join_previous_capture(handle);
            })
            .await;
        }

        let mut inner = self.inner.lock().await;
        if inner.closed {
            return Err(ServerError::reason(
                "display closed",
                "capture restart rejected",
            ));
        }

        let (tx, rx) = display_update_channel();
        inner.update_tx = tx.clone();

        let pending_initial_resize = inner.pending_initial_resize.take();
        let capture_dead = Arc::new(tokio::sync::Notify::new());

        inner.stop_flag = Arc::new(AtomicBool::new(false));
        let (capture_info, capture_handle) = wayland::start_capture(
            tx,
            Arc::clone(&capture_dead),
            inner.capture_mode,
            inner.egfx_shared.clone(),
            Arc::clone(&inner.output_layout),
            inner.bitrate,
            inner.quality,
            inner.rate_control,
            inner.fps,
            inner.h264_backend,
            inner.output_name.clone(),
            pending_initial_resize,
            Arc::clone(&inner.stop_flag),
        )
        .await
        .map_err(capture_start_error)?;
        inner.capture_handle = Some(capture_handle);
        inner.output_name = capture_info.output_name;
        if let Some(snapshot) = inner.output_layout.snapshot() {
            let presentation = snapshot.presentation_geometry.presentation();
            inner.width = presentation.width as u16;
            inner.height = presentation.height as u16;
            inner.resolution = (presentation.width, presentation.height);
        } else {
            inner.width = capture_info.width as u16;
            inner.height = capture_info.height as u16;
            inner.resolution = (capture_info.width, capture_info.height);
        }

        Ok(Box::new(HyprDisplayUpdates { rx, capture_dead }))
    }
}

#[async_trait]
impl RdpServerDisplay for HyprDisplay {
    async fn size(&mut self) -> DesktopSize {
        let inner = self.inner.lock().await;
        DesktopSize {
            width: inner.width,
            height: inner.height,
        }
    }

    async fn request_initial_size(&mut self, client_size: DesktopSize) -> DesktopSize {
        let resize_output = self.resize_output;
        self.request_initial_size_with(
            client_size,
            move |name, width, height, scale| resize_output(&name, width, height, scale),
            SharedOutputLayout::prepare_from_output_with_presentation,
        )
        .await
    }

    fn request_layout(&mut self, layout: DisplayControlMonitorLayout) {
        self.request_layout_dispatch(
            layout,
            self.resize_output,
            SharedOutputLayout::update_from_output_with_presentation,
        );
    }

    async fn updates(
        &mut self,
        _ctx: DisplayContext,
    ) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        // Capture keeps its existing policy; connection-specific suppression and
        // auto-detect handles are not used by this backend.
        self.start_capture_updates().await
    }
}

fn capture_start_error(error: anyhow::Error) -> ServerError {
    ServerError::reason("failed to start capture", format!("{error:#}"))
}

struct HyprDisplayUpdates {
    rx: DisplayUpdateReceiver,
    /// Signaled when the capture thread exits without a stop request. The
    /// display half keeps a live sender for resize delivery, so the update
    /// channel cannot close by itself; without this signal a dead capture
    /// freezes the session instead of disconnecting it.
    capture_dead: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl RdpServerDisplayUpdates for HyprDisplayUpdates {
    async fn next_update(&mut self) -> ServerResult<Option<DisplayUpdate>> {
        tokio::select! {
            biased;
            update = self.rx.recv() => Ok(update),
            _ = self.capture_dead.notified() => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_start_error_carries_the_whole_anyhow_chain() {
        let error =
            anyhow::anyhow!("no dmabuf feedback").context("binding zwlr_screencopy_manager_v1");

        let converted = capture_start_error(error);
        let rendered = format!("{converted:#}");

        assert!(
            rendered.contains("failed to start capture"),
            "context lost: {rendered}"
        );
        assert!(
            rendered.contains("binding zwlr_screencopy_manager_v1"),
            "outer context dropped: {rendered}"
        );
        assert!(
            rendered.contains("no dmabuf feedback"),
            "root cause dropped: {rendered}"
        );
    }

    #[tokio::test]
    async fn next_update_delivers_buffered_updates_before_the_death_signal() {
        let (tx, rx) = display_update_channel();
        let capture_dead = Arc::new(tokio::sync::Notify::new());
        let mut updates = HyprDisplayUpdates {
            rx,
            capture_dead: Arc::clone(&capture_dead),
        };

        assert!(tx.send(DisplayUpdate::Resize(DesktopSize {
            width: 800,
            height: 600,
        })));
        capture_dead.notify_one();

        assert!(matches!(
            updates.next_update().await.unwrap(),
            Some(DisplayUpdate::Resize(_))
        ));
        // With the queue drained, the stored death permit disconnects.
        assert!(updates.next_update().await.unwrap().is_none());
        drop(tx);
    }

    #[tokio::test]
    async fn next_update_disconnects_when_capture_dies_with_a_live_sender() {
        // The display half keeps a sender clone for resizes, so the channel
        // alone can never close; the death signal must end the session.
        let (tx, rx) = display_update_channel();
        let capture_dead = Arc::new(tokio::sync::Notify::new());
        let mut updates = HyprDisplayUpdates {
            rx,
            capture_dead: Arc::clone(&capture_dead),
        };

        capture_dead.notify_one();

        assert!(updates.next_update().await.unwrap().is_none());
        drop(tx);
    }

    #[tokio::test]
    async fn next_update_bounds_flooded_bitmaps_and_preserves_control_order() {
        use bytes::Bytes;
        use ironrdp_server::{BitmapUpdate, PixelFormat};
        use std::num::{NonZeroU16, NonZeroUsize};

        let (tx, rx) = display_update_channel();
        let capture_dead = Arc::new(tokio::sync::Notify::new());
        let mut updates = HyprDisplayUpdates { rx, capture_dead };

        let make_bitmap = |tag: u8| {
            DisplayUpdate::Bitmap(BitmapUpdate {
                x: 0,
                y: 0,
                width: NonZeroU16::new(8).unwrap(),
                height: NonZeroU16::new(8).unwrap(),
                format: PixelFormat::BgrA32,
                data: Bytes::from(vec![tag; 8 * 8 * 4]),
                stride: NonZeroUsize::new(32).unwrap(),
            })
        };

        // Flood bitmaps before Resize, then send pointer + Resize + more bitmaps
        // without polling `next_update`.
        for frame in 1u8..=32 {
            assert!(tx.send(make_bitmap(frame)));
        }
        assert!(tx.send(DisplayUpdate::DefaultPointer));
        assert!(tx.send(DisplayUpdate::Resize(DesktopSize {
            width: 1920,
            height: 1080,
        })));
        for frame in 33u8..=64 {
            assert!(tx.send(make_bitmap(frame)));
        }

        assert!(matches!(
            updates.next_update().await.unwrap(),
            Some(DisplayUpdate::DefaultPointer)
        ));
        assert!(matches!(
            updates.next_update().await.unwrap(),
            Some(DisplayUpdate::Resize(DesktopSize {
                width: 1920,
                height: 1080,
            }))
        ));
        let Some(DisplayUpdate::Bitmap(bitmap)) = updates.next_update().await.unwrap() else {
            panic!("expected latest bitmap update");
        };
        assert_eq!(bitmap.data[0], 64);

        drop(tx);
        assert!(updates.next_update().await.unwrap().is_none());
    }

    #[test]
    fn h264_software_limit_keeps_supported_landscape_size() {
        assert_eq!(clamp_to_h264_software_limits(1920, 1200), (1920, 1200));
        assert_eq!(clamp_to_h264_software_limits(3840, 2160), (3840, 2160));
    }

    #[test]
    fn h264_software_limit_scales_ultrawide_client_size() {
        assert_eq!(clamp_to_h264_software_limits(5120, 1440), (3840, 1080));
    }

    #[test]
    fn h264_software_limit_scales_portrait_size() {
        assert_eq!(clamp_to_h264_software_limits(1440, 5120), (1080, 3840));
    }

    #[test]
    fn h264_software_limit_rounds_to_even_dimensions() {
        assert_eq!(clamp_to_h264_software_limits(5121, 1441), (3840, 1080));
    }
}

#[cfg(test)]
mod output_downscaling {
    use super::*;
    use crate::egfx::{EgfxCodecPolicy, DEFAULT_MAX_FRAMES_IN_FLIGHT};
    use ironrdp_displaycontrol::pdu::{
        DeviceScaleFactor, DisplayControlMonitorLayout, MonitorLayoutEntry, MonitorOrientation,
    };

    fn single_primary(width: u32, height: u32) -> DisplayControlMonitorLayout {
        DisplayControlMonitorLayout::new(&[MonitorLayoutEntry::new_primary(width, height).unwrap()])
            .unwrap()
    }

    fn physical_display_for_callback_test(
        resolution: (u32, u32),
    ) -> (
        HyprDisplay,
        DisplayUpdateReceiver,
        Arc<EgfxShared>,
        Arc<SharedOutputLayout>,
    ) {
        physical_display_for_callback_test_with_source(resolution, resolution)
    }

    fn physical_display_for_callback_test_with_source(
        source: (u32, u32),
        resolution: (u32, u32),
    ) -> (
        HyprDisplay,
        DisplayUpdateReceiver,
        Arc<EgfxShared>,
        Arc<SharedOutputLayout>,
    ) {
        let (tx, rx) = display_update_channel();
        let shared = Arc::new(EgfxShared::with_codec_policy(
            DEFAULT_MAX_FRAMES_IN_FLIGHT,
            EgfxCodecPolicy::Auto,
        ));
        shared.set_surface_size(resolution.0 as u16, resolution.1 as u16);
        let output_layout = Arc::new(SharedOutputLayout::new());
        output_layout
            .update_snapshot_for_test(
                "DP-1", source.0, source.1, source.0, source.1, 0, 0, resolution,
            )
            .expect("initial physical layout");
        let inner = HyprDisplayInner {
            width: resolution.0 as u16,
            height: resolution.1 as u16,
            resolution,
            capture_mode: CaptureMode::Ext,
            output_name: "DP-1".into(),
            egfx_shared: Some(Arc::clone(&shared)),
            output_layout: Arc::clone(&output_layout),
            update_tx: tx,
            update_rx: None,
            bitrate: 1_000_000,
            quality: 23,
            rate_control: H264RateControl::Vbr,
            h264_backend: H264BackendPolicy::Auto,
            fps: 30,
            output: Some("DP-1".into()),
            headless_scale: 1.0,
            follow_client_display: false,
            resolution_fixed: false,
            stop_flag: Arc::new(AtomicBool::new(false)),
            capture_handle: None,
            headless_guard: None,
            pending_initial_resize: None,
            resize_gate: Arc::new(Mutex::new(())),
            closed: false,
            output_size_unconfirmed: false,
            idle_resolution: None,
            idle_scale: None,
            reload_watcher: None,
        };

        (
            HyprDisplay {
                inner: Arc::new(Mutex::new(inner)),
                resize_output: resize_headless_output,
            },
            rx,
            shared,
            output_layout,
        )
    }

    fn refresh_physical_layout_for_test(
        layout: &SharedOutputLayout,
        output_name: &str,
        presentation: (u32, u32),
    ) -> Result<()> {
        let snapshot = layout.snapshot().expect("existing physical layout");
        layout.update_snapshot_for_test(
            output_name,
            snapshot.output_w,
            snapshot.output_h,
            snapshot.layout_extent_w,
            snapshot.layout_extent_h,
            snapshot.output_offset_x,
            snapshot.output_offset_y,
            presentation,
        )
    }

    #[test]
    fn presentation_fits_a_hidpi_request_to_the_source_instead_of_upscaling() {
        assert_eq!(
            normalize_presentation_size((2560, 1440), (1920, 1080)),
            (1920, 1080)
        );
    }

    #[test]
    fn presentation_fit_lands_on_the_source_exactly() {
        for request in [(1984, 1116), (2944, 1656), (2560, 1440)] {
            assert_eq!(
                normalize_presentation_size(request, (1920, 1080)),
                (1920, 1080),
                "request {request:?}"
            );
        }
        assert_eq!(
            normalize_presentation_size((2656, 1494), (2560, 1440)),
            (2560, 1440)
        );
    }

    #[test]
    fn physical_output_startup_keeps_pinned_resolution_above_the_source() {
        assert_eq!(
            startup_presentation_size(true, true, (2560, 1440), (1920, 1080)),
            (2560, 1440)
        );
    }

    #[test]
    fn presentation_fit_keeps_the_requested_aspect_ratio() {
        assert_eq!(
            normalize_presentation_size((3000, 1200), (1920, 1080)),
            (2700, 1080)
        );
    }

    #[test]
    fn presentation_fit_lands_on_the_source_when_the_height_limits_it() {
        assert_eq!(
            normalize_presentation_size((3840, 1200), (1920, 1080)),
            (3456, 1080)
        );
    }

    #[test]
    fn presentation_fit_runs_before_the_encoder_limits() {
        // Clamping first would land two pixels under the source and lose the
        // identity geometry the zero-copy capture path needs.
        assert_eq!(
            normalize_presentation_size((3842, 2162), (3840, 2160)),
            (3840, 2160)
        );
    }

    #[test]
    fn presentation_fit_keeps_even_dimensions_for_the_encoder() {
        assert_eq!(
            normalize_presentation_size((2000, 1125), (1920, 1080)),
            (1920, 1080)
        );
    }

    #[test]
    fn presentation_fit_never_falls_below_the_encoder_minimum() {
        assert_eq!(normalize_presentation_size((1920, 1080), (1, 1)), (2, 2));
        assert_eq!(normalize_presentation_size((640, 480), (2, 1)), (2, 2));
    }

    #[test]
    fn an_odd_request_is_evened_before_it_is_fitted() {
        // DisplayControl layouts carry odd sizes; fitting the raw request
        // instead of the evened one lands two rows off the source.
        assert_eq!(
            normalize_presentation_size((1924, 1085), (1920, 1080)),
            (1920, 1080)
        );
    }

    #[test]
    fn an_unknown_source_size_is_rejected_instead_of_fitted() {
        assert_eq!(normalize_presentation_size((1920, 1080), (0, 0)), (0, 0));
        assert_eq!(normalize_presentation_size((1920, 1080), (1920, 0)), (0, 0));
        assert_eq!(
            initial_size_resize_decision(true, false, (1920, 1080), (1600, 900), Some((0, 0))),
            None
        );
    }

    #[test]
    fn presentation_at_or_below_the_source_is_left_alone() {
        assert_eq!(
            normalize_presentation_size((1920, 1080), (1920, 1080)),
            (1920, 1080)
        );
        assert_eq!(
            normalize_presentation_size((960, 540), (1920, 1080)),
            (960, 540)
        );
        assert_eq!(
            normalize_presentation_size((1920, 1200), (3840, 1080)),
            (1920, 1200)
        );
    }

    #[test]
    fn presentation_fit_converges_when_a_client_repeats_its_request() {
        let source = (1920, 1080);
        for request in [(2560, 1440), (4000, 1200), (3000, 3000)] {
            let fitted = normalize_presentation_size(request, source);
            assert_eq!(normalize_presentation_size(fitted, source), fitted);
        }
    }

    #[test]
    fn physical_output_displaycontrol_fits_a_hidpi_request_to_the_source() {
        let decision = display_control_resize_decision(
            &single_primary(2560, 1440),
            true,
            false,
            (1280, 720),
            Some((1920, 1080)),
        )
        .unwrap();

        assert_eq!(decision.target, ResizeTarget::PhysicalPresentation);
        assert_eq!((decision.width, decision.height), (1920, 1080));
    }

    #[test]
    fn physical_output_startup_keeps_explicit_resolution_for_letterboxing() {
        assert_eq!(
            startup_presentation_size(true, true, (1920, 1200), (3840, 1080)),
            (1920, 1200)
        );
        assert_eq!(
            startup_presentation_size(true, true, (1600, 900), (3840, 2160)),
            (1600, 900)
        );
    }

    #[test]
    fn physical_output_startup_uses_source_size_when_resolution_is_omitted() {
        assert_eq!(
            startup_presentation_size(true, false, (1920, 1080), (3840, 2160)),
            (3840, 2160)
        );
    }

    #[test]
    fn headless_startup_keeps_configured_session_resolution() {
        assert_eq!(
            startup_presentation_size(false, false, (1920, 1080), (3840, 2160)),
            (1920, 1080)
        );
    }

    #[test]
    fn physical_output_initial_size_updates_presentation_only() {
        let decision = initial_size_resize_decision(
            true,
            false,
            (3840, 2160),
            (1600, 900),
            Some((3840, 2160)),
        )
        .unwrap();

        assert_eq!(decision.target, ResizeTarget::PhysicalPresentation);
        assert_eq!((decision.width, decision.height), (1600, 900));
    }

    #[test]
    fn physical_output_initial_size_keeps_client_size_for_letterboxing() {
        let decision = initial_size_resize_decision(
            true,
            false,
            (3840, 1080),
            (1920, 1200),
            Some((3840, 1080)),
        )
        .unwrap();

        assert_eq!(decision.target, ResizeTarget::PhysicalPresentation);
        assert_eq!((decision.width, decision.height), (1920, 1200));
    }

    #[test]
    fn physical_output_size_negotiation_reaches_fixed_point_immediately() {
        // Regression: reshaping the requested size to the source aspect made
        // the client re-request every applied size, walking a shrinking
        // staircase (728x408 → 724x408 → 724x406 → … → 704x396) with a full
        // capture and encoder restart on every step.
        let source = Some((3840, 2160));
        let decision =
            initial_size_resize_decision(true, false, (3840, 2160), (728, 408), source).unwrap();
        assert_eq!((decision.width, decision.height), (728, 408));

        // The client echoes the applied size back; the negotiation must stop.
        let echo = initial_size_resize_decision(
            true,
            false,
            (decision.width, decision.height),
            (decision.width, decision.height),
            source,
        );
        assert_eq!(echo, None);
    }

    #[tokio::test]
    async fn physical_output_initial_size_callback_updates_presentation_state() {
        let (mut display, _rx, shared, _layout) =
            physical_display_for_callback_test_with_source((3840, 1080), (3840, 1080));

        let size = display
            .request_initial_size_with(
                DesktopSize {
                    width: 1920,
                    height: 1200,
                },
                |_name, _width, _height, _scale| {
                    panic!("physical output must not resize headless output")
                },
                |name, size| {
                    SharedOutputLayout::prepare_snapshot_for_test(
                        name, 3840, 1080, 3840, 1080, 0, 0, size,
                    )
                },
            )
            .await;

        assert_eq!(
            size,
            DesktopSize {
                width: 1920,
                height: 1200
            }
        );
        assert_eq!(shared.get_surface_size(), (1920, 1200));

        let inner = display.inner.lock().await;
        assert_eq!(inner.resolution, (1920, 1200));
        assert_eq!(
            inner.pending_initial_resize,
            Some(DesktopSize {
                width: 1920,
                height: 1200
            })
        );
    }

    #[tokio::test]
    async fn physical_output_initial_size_callback_layout_failure_preserves_state() {
        let (mut display, _rx, shared, _layout) = physical_display_for_callback_test((3840, 2160));

        let size = display
            .request_initial_size_with(
                DesktopSize {
                    width: 1600,
                    height: 900,
                },
                |_name, _width, _height, _scale| {
                    panic!("physical output must not resize headless output")
                },
                |_name, _presentation| anyhow::bail!("layout refresh failed"),
            )
            .await;

        assert_eq!(
            size,
            DesktopSize {
                width: 3840,
                height: 2160
            }
        );
        assert_eq!(shared.get_surface_size(), (3840, 2160));

        let inner = display.inner.lock().await;
        assert_eq!(inner.resolution, (3840, 2160));
        assert_eq!(inner.pending_initial_resize, None);
    }

    #[test]
    fn physical_output_initial_size_uses_desktop_size_policy_not_displaycontrol_layout_policy() {
        let decision =
            initial_size_resize_decision(true, false, (3840, 2160), (100, 100), Some((3840, 2160)))
                .unwrap();

        assert_eq!(decision.target, ResizeTarget::PhysicalPresentation);
        assert_eq!((decision.width, decision.height), (100, 100));
    }

    #[test]
    fn fixed_zero_and_unchanged_initial_size_requests_are_noops() {
        assert_eq!(
            initial_size_resize_decision(true, true, (1920, 1080), (1600, 900), Some((1920, 1080))),
            None
        );
        assert_eq!(
            initial_size_resize_decision(true, false, (1920, 1080), (0, 900), Some((1920, 1080))),
            None
        );
        assert_eq!(
            initial_size_resize_decision(
                true,
                false,
                (1920, 1200),
                (1920, 1200),
                Some((3840, 1080))
            ),
            None
        );
    }

    #[test]
    fn physical_output_displaycontrol_accepts_single_primary_at_origin() {
        let decision = display_control_resize_decision(
            &single_primary(1280, 720),
            true,
            false,
            (1920, 1080),
            Some((1920, 1080)),
        )
        .unwrap();

        assert_eq!(decision.target, ResizeTarget::PhysicalPresentation);
        assert_eq!((decision.width, decision.height), (1280, 720));
    }

    #[test]
    fn physical_output_displaycontrol_keeps_monitor_size_for_letterboxing() {
        let decision = display_control_resize_decision(
            &single_primary(1920, 1200),
            true,
            false,
            (3840, 1080),
            Some((3840, 1080)),
        )
        .unwrap();

        assert_eq!(decision.target, ResizeTarget::PhysicalPresentation);
        assert_eq!((decision.width, decision.height), (1920, 1200));
    }

    #[test]
    fn physical_output_displaycontrol_callback_emits_presentation_resize() {
        let (mut display, mut rx, shared, _layout) =
            physical_display_for_callback_test((1920, 1080));

        display.request_layout_with(
            single_primary(1280, 720),
            |_name, _width, _height, _scale| {
                panic!("physical output must not resize headless output")
            },
            refresh_physical_layout_for_test,
        );

        match rx.try_recv().expect("resize update") {
            DisplayUpdate::Resize(size) => {
                assert_eq!(
                    size,
                    DesktopSize {
                        width: 1280,
                        height: 720
                    }
                );
            }
            other => panic!("expected resize update, got {other:?}"),
        }
        assert_eq!(shared.get_surface_size(), (1280, 720));

        let inner = display.inner.blocking_lock();
        assert_eq!(inner.resolution, (1280, 720));
    }

    #[test]
    fn physical_output_displaycontrol_callback_layout_failure_emits_no_resize() {
        let (mut display, mut rx, shared, _layout) =
            physical_display_for_callback_test((1920, 1080));

        display.request_layout_with(
            single_primary(1280, 720),
            |_name, _width, _height, _scale| {
                panic!("physical output must not resize headless output")
            },
            |_layout, _name, _presentation| anyhow::bail!("layout refresh failed"),
        );

        assert!(rx.try_recv().is_err());
        assert_eq!(shared.get_surface_size(), (1920, 1080));

        let inner = display.inner.blocking_lock();
        assert_eq!(inner.resolution, (1920, 1080));
    }

    #[test]
    fn physical_output_displaycontrol_ignores_physical_size_and_scale_fields() {
        let monitor = MonitorLayoutEntry::new_primary(1280, 720)
            .unwrap()
            .with_physical_dimensions(1000, 500)
            .unwrap()
            .with_desktop_scale_factor(150)
            .unwrap()
            .with_device_scale_factor(DeviceScaleFactor::Scale140Percent);
        let layout = DisplayControlMonitorLayout::new(&[monitor]).unwrap();

        let decision =
            display_control_resize_decision(&layout, true, false, (1920, 1080), Some((1920, 1080)))
                .unwrap();

        assert_eq!(decision.target, ResizeTarget::PhysicalPresentation);
        assert_eq!((decision.width, decision.height), (1280, 720));
    }

    #[test]
    fn physical_output_displaycontrol_rejects_multi_monitor_layouts() {
        let monitors = [
            MonitorLayoutEntry::new_primary(1280, 720).unwrap(),
            MonitorLayoutEntry::new_secondary(1024, 768)
                .unwrap()
                .with_position(1280, 0)
                .unwrap(),
        ];
        let layout = DisplayControlMonitorLayout::new(&monitors).unwrap();

        assert_eq!(
            display_control_resize_decision(&layout, true, false, (1920, 1080), Some((1920, 1080))),
            None
        );
    }

    #[test]
    fn physical_output_displaycontrol_rejects_valid_rotated_orientation() {
        let monitor = MonitorLayoutEntry::new_primary(1280, 720)
            .unwrap()
            .with_orientation(MonitorOrientation::Portrait);
        let layout = DisplayControlMonitorLayout::new(&[monitor]).unwrap();

        assert_eq!(
            display_control_resize_decision(&layout, true, false, (1920, 1080), Some((1920, 1080))),
            None
        );
    }

    #[test]
    fn physical_output_displaycontrol_rejects_layouts_over_advertised_area_cap() {
        assert_eq!(
            display_control_resize_decision(
                &single_primary(8192, 2000),
                true,
                false,
                (1920, 1080),
                Some((1920, 1080))
            ),
            None
        );
    }

    #[test]
    fn physical_output_displaycontrol_normalizes_odd_height_for_h264() {
        let decision = display_control_resize_decision(
            &single_primary(1280, 721),
            true,
            false,
            (1920, 1080),
            Some((1920, 1080)),
        )
        .unwrap();

        assert_eq!(decision.target, ResizeTarget::PhysicalPresentation);
        assert_eq!((decision.width, decision.height), (1280, 720));
    }

    #[test]
    fn physical_output_displaycontrol_fixed_and_unchanged_requests_are_noops() {
        assert_eq!(
            display_control_resize_decision(
                &single_primary(1280, 720),
                true,
                true,
                (1920, 1080),
                Some((1920, 1080))
            ),
            None
        );
        assert_eq!(
            display_control_resize_decision(
                &single_primary(1920, 1080),
                true,
                false,
                (1920, 1080),
                Some((1920, 1080))
            ),
            None
        );
    }
}

#[cfg(test)]
mod managed_headless_resize {
    use super::*;
    use ironrdp_displaycontrol::pdu::{DisplayControlMonitorLayout, MonitorLayoutEntry};
    use std::future::Future;

    fn single_primary(width: u32, height: u32) -> DisplayControlMonitorLayout {
        DisplayControlMonitorLayout::new(&[MonitorLayoutEntry::new_primary(width, height).unwrap()])
            .unwrap()
    }

    fn primary_with_dpi(width: u32, height: u32, dpi: u32) -> DisplayControlMonitorLayout {
        use ironrdp_displaycontrol::pdu::DeviceScaleFactor;
        DisplayControlMonitorLayout::new(&[MonitorLayoutEntry::new_primary(width, height)
            .unwrap()
            .with_desktop_scale_factor(dpi)
            .unwrap()
            .with_device_scale_factor(DeviceScaleFactor::Scale140Percent)])
        .unwrap()
    }

    #[test]
    fn explicit_headless_opt_in_follows_client_pixels_and_desktop_dpi() {
        let (mut display, mut rx) = headless_display_for_callback_test((1920, 1080));
        {
            let mut inner = display.inner.blocking_lock();
            inner.output = Some("native-rdp".into());
            inner.output_name = "native-rdp".into();
            inner.follow_client_display = true;
            inner.idle_resolution = None;
        }
        let mut applied = None;
        display.request_layout_with(
            primary_with_dpi(2560, 1600, 175),
            |name, width, height, scale| {
                applied = Some((name.to_owned(), width, height, scale));
                Ok(())
            },
            refresh_headless_layout_for_test,
        );
        assert_eq!(applied, Some(("native-rdp".into(), 2560, 1600, 5.0 / 3.0)));
        assert!(matches!(
            rx.try_recv(),
            Ok(DisplayUpdate::Resize(DesktopSize {
                width: 2560,
                height: 1600
            }))
        ));
        let inner = display.inner.blocking_lock();
        assert_eq!(inner.resolution, (2560, 1600));
        assert_eq!(inner.headless_scale, 5.0 / 3.0);
        assert!(inner.headless_guard.is_none());
        assert!(inner.idle_resolution.is_none());
        assert!(inner.reload_watcher.is_none());
        let snapshot = inner.output_layout.snapshot().unwrap();
        assert_eq!((snapshot.output_w, snapshot.output_h), (2560, 1600));
    }

    #[test]
    fn explicit_output_without_opt_in_keeps_source_fixed_and_ignores_dpi() {
        let (mut display, mut rx) = headless_display_for_callback_test((2560, 1600));
        display.inner.blocking_lock().output = Some("native-rdp".into());
        display.request_layout_with(
            primary_with_dpi(2560, 1600, 175),
            |_, _, _, _| panic!("default explicit-output policy must not mutate the output"),
            |_, _, _| panic!("same presentation and ignored DPI must be a no-op"),
        );
        assert!(rx.try_recv().is_err());
        assert_eq!(display.inner.blocking_lock().headless_scale, 1.0);
    }

    #[test]
    fn dpi_only_event_refreshes_layout_and_deduplicates_effective_scale() {
        let (mut display, mut rx) = headless_display_for_callback_test((2560, 1600));
        display.inner.blocking_lock().follow_client_display = true;
        let mut refreshes = 0;
        display.request_layout_with(
            primary_with_dpi(2560, 1600, 175),
            |_, width, height, scale| {
                assert_eq!((width, height), (2560, 1600));
                assert_eq!(scale, 5.0 / 3.0);
                Ok(())
            },
            |layout, name, size| {
                refreshes += 1;
                refresh_headless_layout_for_test(layout, name, size)
            },
        );
        assert_eq!(refreshes, 1);
        assert!(matches!(rx.try_recv(), Ok(DisplayUpdate::Resize(_))));
        display.request_layout_with(
            primary_with_dpi(2560, 1600, 175),
            |_, _, _, _| panic!("normalized DPI echo must not resize again"),
            |_, _, _| panic!("normalized DPI echo must not refresh again"),
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn client_geometry_failure_does_not_publish_pixels_or_dpi() {
        for fail_resize in [true, false] {
            let (mut display, mut rx) = headless_display_for_callback_test((1920, 1080));
            display.inner.blocking_lock().follow_client_display = true;
            display.request_layout_with(
                primary_with_dpi(2560, 1600, 175),
                |_, _, _, _| {
                    if fail_resize {
                        anyhow::bail!("compositor geometry was not confirmed");
                    }
                    Ok(())
                },
                |_, _, _| {
                    assert!(!fail_resize, "unconfirmed geometry must not refresh input");
                    anyhow::bail!("input layout preparation failed")
                },
            );
            assert!(rx.try_recv().is_err());
            let inner = display.inner.blocking_lock();
            assert_eq!(inner.resolution, (1920, 1080));
            assert_eq!(inner.headless_scale, 1.0);
            assert!(inner.output_size_unconfirmed);
            let snapshot = inner.output_layout.snapshot().unwrap();
            assert_eq!((snapshot.output_w, snapshot.output_h), (1920, 1080));
            assert!(reconcile_resize_decision(&inner, None).is_some());
        }
    }

    #[tokio::test]
    async fn explicit_headless_initial_size_is_not_capped_to_old_source() {
        let (mut display, _rx) = headless_display_for_callback_test((1920, 1080));
        {
            let mut inner = display.inner.lock().await;
            inner.output = Some("native-rdp".into());
            inner.follow_client_display = true;
            inner.idle_resolution = None;
        }
        let size = display
            .request_initial_size_with(
                DesktopSize {
                    width: 2560,
                    height: 1600,
                },
                |_, width, height, scale| {
                    assert_eq!((width, height, scale), (2560, 1600, 1.0));
                    Ok(())
                },
                prepare_headless_layout_for_test,
            )
            .await;
        assert_eq!(
            size,
            DesktopSize {
                width: 2560,
                height: 1600
            }
        );
        let inner = display.inner.lock().await;
        assert_eq!(inner.resolution, (2560, 1600));
        assert!(!inner.output_size_unconfirmed);
    }

    fn headless_inner_for_resize_test_with_tx(
        resolution: (u32, u32),
        tx: DisplayUpdateSender,
    ) -> HyprDisplayInner {
        let output_layout = Arc::new(SharedOutputLayout::new());
        output_layout
            .update_snapshot_for_test(
                "HEADLESS-1",
                resolution.0,
                resolution.1,
                resolution.0,
                resolution.1,
                0,
                0,
                resolution,
            )
            .expect("initial headless layout");
        HyprDisplayInner {
            width: resolution.0 as u16,
            height: resolution.1 as u16,
            resolution,
            capture_mode: CaptureMode::Ext,
            output_name: "HEADLESS-1".into(),
            egfx_shared: None,
            output_layout,
            update_tx: tx,
            update_rx: None,
            bitrate: 1_000_000,
            quality: 23,
            rate_control: H264RateControl::Vbr,
            h264_backend: H264BackendPolicy::Auto,
            fps: 30,
            output: None,
            headless_scale: 1.0,
            follow_client_display: false,
            resolution_fixed: false,
            stop_flag: Arc::new(AtomicBool::new(false)),
            capture_handle: None,
            headless_guard: None,
            pending_initial_resize: None,
            resize_gate: Arc::new(Mutex::new(())),
            closed: false,
            output_size_unconfirmed: false,
            idle_resolution: Some(resolution),
            idle_scale: None,
            reload_watcher: None,
        }
    }

    fn headless_inner_for_resize_test(resolution: (u32, u32)) -> HyprDisplayInner {
        let (tx, _rx) = display_update_channel();
        headless_inner_for_resize_test_with_tx(resolution, tx)
    }

    fn headless_display_for_callback_test(
        resolution: (u32, u32),
    ) -> (HyprDisplay, DisplayUpdateReceiver) {
        headless_display_for_callback_test_with_scale(resolution, 1.0)
    }

    fn headless_display_for_callback_test_with_scale(
        resolution: (u32, u32),
        headless_scale: f64,
    ) -> (HyprDisplay, DisplayUpdateReceiver) {
        let (tx, rx) = display_update_channel();
        let mut inner = headless_inner_for_resize_test_with_tx(resolution, tx);
        inner.headless_scale = headless_scale;
        (
            HyprDisplay {
                inner: Arc::new(Mutex::new(inner)),
                resize_output: resize_headless_output,
            },
            rx,
        )
    }

    fn prepare_headless_layout_for_test(
        name: &str,
        size: (u32, u32),
    ) -> Result<PreparedOutputLayout> {
        SharedOutputLayout::prepare_snapshot_for_test(
            name, size.0, size.1, size.0, size.1, 0, 0, size,
        )
    }

    fn refresh_headless_layout_for_test(
        layout: &SharedOutputLayout,
        output_name: &str,
        presentation: (u32, u32),
    ) -> Result<()> {
        layout.update_snapshot_for_test(
            output_name,
            presentation.0,
            presentation.1,
            presentation.0,
            presentation.1,
            0,
            0,
            presentation,
        )
    }

    /// A managed headless display that a session moved from `baseline` to
    /// `current`, with the handle production uses for session-end restore.
    fn headless_handle_after_session(
        baseline: (u32, u32),
        current: (u32, u32),
        scale: f64,
    ) -> (HyprDisplayHandle, DisplayUpdateReceiver) {
        let (tx, rx) = display_update_channel();
        let mut inner = headless_inner_for_resize_test_with_tx(current, tx);
        inner.headless_scale = scale;
        inner.idle_resolution = Some(baseline);
        inner.pending_initial_resize = Some(DesktopSize {
            width: current.0 as u16,
            height: current.1 as u16,
        });
        (
            HyprDisplayHandle {
                inner: Arc::new(Mutex::new(inner)),
                session_epoch: Arc::new(AtomicU64::new(0)),
            },
            rx,
        )
    }

    type ResizeLog = Arc<std::sync::Mutex<Vec<(String, u32, u32, f64)>>>;

    fn recording_resize(
        log: &ResizeLog,
    ) -> impl FnMut(&str, u32, u32, f64) -> Result<()> + Send + 'static {
        let log = Arc::clone(log);
        move |name, width, height, scale| {
            log.lock()
                .unwrap()
                .push((name.to_owned(), width, height, scale));
            Ok(())
        }
    }

    /// Runs one start/end pair through the production sink.
    fn ended_session(handle: &HyprDisplayHandle) -> u64 {
        let mut sink = handle.session_sink();
        sink.session_started();
        sink.end_session()
            .expect("a started session ends with its epoch")
    }

    async fn presentation_of(handle: &HyprDisplayHandle) -> (u32, u32) {
        let inner = handle.inner.lock().await;
        let presentation = inner
            .output_layout
            .snapshot()
            .expect("layout snapshot")
            .presentation_geometry
            .presentation();
        (presentation.width, presentation.height)
    }

    #[tokio::test]
    async fn managed_dpi_only_session_restores_startup_scale() {
        let (handle, mut rx) = headless_handle_after_session((2560, 1600), (2560, 1600), 5.0 / 3.0);
        {
            let mut inner = handle.inner.lock().await;
            inner.follow_client_display = true;
            inner.idle_scale = Some(1.0);
        }
        let called = Arc::new(AtomicBool::new(false));
        let resized = Arc::clone(&called);
        handle
            .restore_after_session_with(
                ended_session(&handle),
                move |name, width, height, scale| {
                    assert_eq!(
                        (name, width, height, scale),
                        ("HEADLESS-1", 2560, 1600, 1.0)
                    );
                    resized.store(true, Ordering::Release);
                    Ok(())
                },
                refresh_headless_layout_for_test,
            )
            .await;
        assert!(called.load(Ordering::Acquire));
        assert_eq!(handle.inner.lock().await.headless_scale, 1.0);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn explicit_following_headless_is_not_restored_after_disconnect() {
        let (handle, _rx) = headless_handle_after_session((1920, 1080), (2560, 1600), 5.0 / 3.0);
        {
            let mut inner = handle.inner.lock().await;
            inner.output = Some("native-rdp".into());
            inner.follow_client_display = true;
            inner.idle_resolution = None;
        }
        handle
            .restore_after_session_with(
                ended_session(&handle),
                |_, _, _, _| panic!("externally owned output must not be restored"),
                |_, _, _| panic!("no external layout restoration"),
            )
            .await;
        let inner = handle.inner.lock().await;
        assert_eq!(inner.resolution, (2560, 1600));
        assert_eq!(inner.headless_scale, 5.0 / 3.0);
    }

    #[tokio::test]
    async fn managed_headless_restores_startup_geometry_and_scale_after_session_end() {
        let (handle, mut rx) = headless_handle_after_session((1920, 1080), (976, 1822), 2.0);
        let epoch = ended_session(&handle);
        let log = ResizeLog::default();

        handle
            .restore_after_session_with(
                epoch,
                recording_resize(&log),
                refresh_headless_layout_for_test,
            )
            .await;

        assert_eq!(
            *log.lock().unwrap(),
            vec![("HEADLESS-1".to_owned(), 1920, 1080, 2.0)]
        );
        {
            let inner = handle.inner.lock().await;
            assert_eq!(inner.resolution, (1920, 1080));
            assert_eq!((inner.width, inner.height), (1920, 1080));
            assert_eq!(inner.pending_initial_resize, None);
            assert!(!inner.output_size_unconfirmed);
        }
        assert_eq!(presentation_of(&handle).await, (1920, 1080));
        assert!(
            rx.try_recv().is_err(),
            "no session consumes a resize update after disconnect"
        );
    }

    #[tokio::test]
    async fn session_end_restore_is_a_noop_at_the_startup_geometry() {
        let (handle, _rx) = headless_handle_after_session((1920, 1080), (1920, 1080), 1.0);
        let epoch = ended_session(&handle);
        let log = ResizeLog::default();

        handle
            .restore_after_session_with(
                epoch,
                recording_resize(&log),
                refresh_headless_layout_for_test,
            )
            .await;

        assert!(log.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn physical_output_is_never_resized_at_session_end() {
        let (handle, _rx) = headless_handle_after_session((1920, 1080), (1280, 720), 1.0);
        {
            let mut inner = handle.inner.lock().await;
            inner.output = Some("DP-1".into());
            inner.idle_resolution = None;
        }
        let epoch = ended_session(&handle);
        let log = ResizeLog::default();

        handle
            .restore_after_session_with(
                epoch,
                recording_resize(&log),
                refresh_headless_layout_for_test,
            )
            .await;

        assert!(log.lock().unwrap().is_empty());
        assert_eq!(handle.inner.lock().await.resolution, (1280, 720));
    }

    #[tokio::test]
    async fn closed_display_is_not_restored_at_session_end() {
        let (handle, _rx) = headless_handle_after_session((1920, 1080), (976, 1822), 1.0);
        handle.inner.lock().await.closed = true;
        let epoch = ended_session(&handle);
        let log = ResizeLog::default();

        handle
            .restore_after_session_with(
                epoch,
                recording_resize(&log),
                refresh_headless_layout_for_test,
            )
            .await;

        assert!(log.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn stale_restore_does_not_overwrite_a_newer_session() {
        let (handle, _rx) = headless_handle_after_session((1920, 1080), (976, 1822), 1.0);
        let epoch = ended_session(&handle);
        // The next client connected before the restore ran.
        handle.session_sink().session_started();
        let log = ResizeLog::default();

        handle
            .restore_after_session_with(
                epoch,
                recording_resize(&log),
                refresh_headless_layout_for_test,
            )
            .await;

        assert!(log.lock().unwrap().is_empty());
        assert_eq!(handle.inner.lock().await.resolution, (976, 1822));
    }

    async fn restore_waiting_behind_resize_gate(
        new_session_meanwhile: bool,
    ) -> (HyprDisplayHandle, ResizeLog) {
        let (handle, _rx) = headless_handle_after_session((1920, 1080), (976, 1822), 1.0);
        let epoch = ended_session(&handle);
        let gate = Arc::clone(&handle.inner.lock().await.resize_gate);
        let permit = gate.lock_owned().await;
        let log = ResizeLog::default();
        let restoring = handle.clone();
        let resize = recording_resize(&log);
        let restore = tokio::spawn(async move {
            restoring
                .restore_after_session_with(epoch, resize, refresh_headless_layout_for_test)
                .await;
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            log.lock().unwrap().is_empty(),
            "restore must wait for the resize gate"
        );
        if new_session_meanwhile {
            handle.session_sink().session_started();
        }
        drop(permit);
        restore.await.expect("restore task");
        (handle, log)
    }

    #[tokio::test]
    async fn restore_waiting_behind_a_resize_yields_to_a_session_that_started_meanwhile() {
        let (handle, log) = restore_waiting_behind_resize_gate(true).await;

        assert!(log.lock().unwrap().is_empty());
        assert_eq!(handle.inner.lock().await.resolution, (976, 1822));
    }

    #[tokio::test]
    async fn restore_waiting_behind_a_resize_applies_when_no_session_started() {
        let (handle, log) = restore_waiting_behind_resize_gate(false).await;

        assert_eq!(
            *log.lock().unwrap(),
            vec![("HEADLESS-1".to_owned(), 1920, 1080, 1.0)]
        );
        assert_eq!(handle.inner.lock().await.resolution, (1920, 1080));
    }

    #[tokio::test]
    async fn failed_restore_keeps_state_and_a_later_session_end_recovers() {
        let (handle, _rx) = headless_handle_after_session((1920, 1080), (976, 1822), 1.0);
        let epoch = ended_session(&handle);

        handle
            .restore_after_session_with(
                epoch,
                |_name, _width, _height, _scale| anyhow::bail!("Hyprland IPC unavailable"),
                |_layout, _name, _presentation| {
                    panic!("layout must not refresh after a failed headless resize")
                },
            )
            .await;
        {
            let inner = handle.inner.lock().await;
            assert_eq!(inner.resolution, (976, 1822));
            assert!(inner.output_size_unconfirmed);
        }

        let epoch = ended_session(&handle);
        let log = ResizeLog::default();
        handle
            .restore_after_session_with(
                epoch,
                recording_resize(&log),
                refresh_headless_layout_for_test,
            )
            .await;

        assert_eq!(
            *log.lock().unwrap(),
            vec![("HEADLESS-1".to_owned(), 1920, 1080, 1.0)]
        );
        let inner = handle.inner.lock().await;
        assert_eq!(inner.resolution, (1920, 1080));
        assert!(!inner.output_size_unconfirmed);
    }

    #[test]
    fn session_end_without_a_started_session_restores_nothing() {
        let (handle, _rx) = headless_handle_after_session((1920, 1080), (976, 1822), 1.0);
        let mut sink = handle.session_sink();

        assert_eq!(sink.end_session(), None, "pre-setup failure");
        sink.session_started();
        assert!(sink.end_session().is_some());
        assert_eq!(sink.end_session(), None, "duplicate end");
    }

    #[test]
    fn managed_headless_initial_size_still_targets_headless_output_resize() {
        let decision =
            initial_size_resize_decision(false, false, (1920, 1080), (1600, 900), None).unwrap();

        assert_eq!(decision.target, ResizeTarget::ManagedHeadlessOutput);
        assert_eq!((decision.width, decision.height), (1600, 900));
    }

    #[tokio::test]
    async fn managed_headless_initial_size_callback_resizes_headless_and_updates_pending_resize() {
        let (mut display, _rx) = headless_display_for_callback_test_with_scale((1920, 1080), 1.5);
        let called = Arc::new(std::sync::Mutex::new(None));
        let record = Arc::clone(&called);

        let size = display
            .request_initial_size_with(
                DesktopSize {
                    width: 1600,
                    height: 900,
                },
                move |name, width, height, scale| {
                    *record.lock().unwrap() = Some((name, width, height, scale));
                    Ok(())
                },
                prepare_headless_layout_for_test,
            )
            .await;

        assert_eq!(
            *called.lock().unwrap(),
            Some(("HEADLESS-1".into(), 1600, 900, 1.5))
        );
        assert_eq!(
            size,
            DesktopSize {
                width: 1600,
                height: 900
            }
        );

        let inner = display.inner.lock().await;
        assert_eq!(inner.resolution, (1600, 900));
        assert_eq!(
            inner.pending_initial_resize,
            Some(DesktopSize {
                width: 1600,
                height: 900
            })
        );
    }

    #[tokio::test]
    async fn managed_headless_initial_resize_runs_without_holding_the_display_lock() {
        // Regression: request_initial_size held self.inner across the blocking
        // Hyprland resize (up to 5s), which stalled HyprDisplayHandle::shutdown()
        // — it takes this inner lock directly. The resize must now run with the
        // lock released. This injected callback runs on the same spawn_blocking
        // boundary as the production IPC operation.
        let (mut display, _rx) = headless_display_for_callback_test((1920, 1080));
        let probe = Arc::clone(&display.inner);

        let size = display
            .request_initial_size_with(
                DesktopSize {
                    width: 1600,
                    height: 900,
                },
                move |_name, _width, _height, _scale| {
                    assert!(probe.try_lock().is_ok());
                    Ok(())
                },
                prepare_headless_layout_for_test,
            )
            .await;

        assert_eq!(
            size,
            DesktopSize {
                width: 1600,
                height: 900
            }
        );
    }

    #[tokio::test]
    async fn managed_headless_initial_resize_failure_preserves_state() {
        // Phase 2 failure path on the initial-size route: a failing headless
        // resize must keep the current presentation and never commit Phase 3
        // (no layout refresh, no pending_initial_resize).
        let (mut display, _rx) = headless_display_for_callback_test((1920, 1080));

        let size = display
            .request_initial_size_with(
                DesktopSize {
                    width: 1600,
                    height: 900,
                },
                |_name, _width, _height, _scale| anyhow::bail!("resize failed"),
                |_output_name, _presentation| {
                    panic!("layout refresh must not run after a failed headless resize")
                },
            )
            .await;

        assert_eq!(
            size,
            DesktopSize {
                width: 1920,
                height: 1080
            }
        );
        let inner = display.inner.lock().await;
        assert_eq!(inner.resolution, (1920, 1080));
        assert_eq!(inner.pending_initial_resize, None);
    }

    #[tokio::test]
    async fn initial_resize_clean_noop_preserves_pending_state_without_ipc() {
        for (fixed, requested) in [
            (false, (1920, 1080)),
            (false, (0, 900)),
            (true, (1600, 900)),
        ] {
            let (mut display, _rx) = headless_display_for_callback_test((1920, 1080));
            let original = DesktopSize {
                width: 1920,
                height: 1080,
            };
            {
                let mut inner = display.inner.lock().await;
                inner.resolution_fixed = fixed;
                inner.pending_initial_resize = Some(original);
            }
            let actual = display
                .request_initial_size_with(
                    DesktopSize {
                        width: requested.0,
                        height: requested.1,
                    },
                    |_, _, _, _| panic!("a clean no-op must not resize the output"),
                    |_, _| panic!("a clean no-op must not query the layout"),
                )
                .await;
            assert_eq!(actual, original);
            let inner = display.inner.lock().await;
            assert_eq!(inner.pending_initial_resize, Some(original));
            assert!(!inner.output_size_unconfirmed);
            assert_eq!(
                inner.output_layout.snapshot().unwrap().geometry_generation,
                0
            );
        }
    }

    // The blocking callback has its own deadline so a scheduler regression
    // fails assertions instead of hanging the test process indefinitely.
    fn wait_for_release(rx: std::sync::mpsc::Receiver<()>) {
        rx.recv_timeout(Duration::from_secs(3))
            .expect("test must release worker");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn initial_resize_ipc_keeps_runtime_and_display_lock_available() {
        for physical in [false, true] {
            for block_preparation in [false, true] {
                if physical && !block_preparation {
                    continue;
                }
                let (mut display, _rx) = headless_display_for_callback_test((1920, 1080));
                if physical {
                    display.inner.lock().await.output = Some("HEADLESS-1".into());
                }
                let inner = Arc::clone(&display.inner);
                let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
                let (release_tx, release_rx) = std::sync::mpsc::channel();
                let barrier = Arc::new(std::sync::Mutex::new(Some((entered_tx, release_rx))));
                let resize_barrier = Arc::clone(&barrier);
                let task = tokio::spawn(async move {
                    display
                        .request_initial_size_with(
                            DesktopSize {
                                width: 1600,
                                height: 900,
                            },
                            move |_, _, _, _| {
                                assert!(!physical);
                                if !block_preparation {
                                    let (tx, rx) = resize_barrier.lock().unwrap().take().unwrap();
                                    tx.send(()).unwrap();
                                    wait_for_release(rx);
                                }
                                Ok(())
                            },
                            move |name, size| {
                                if block_preparation {
                                    let (tx, rx) = barrier.lock().unwrap().take().unwrap();
                                    tx.send(()).unwrap();
                                    wait_for_release(rx);
                                }
                                prepare_headless_layout_for_test(name, size)
                            },
                        )
                        .await
                });
                tokio::time::timeout(Duration::from_secs(1), entered_rx)
                    .await
                    .unwrap()
                    .unwrap();
                tokio::time::timeout(Duration::from_millis(500), async {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    let state = inner.lock().await;
                    assert_eq!(state.resolution, (1920, 1080));
                    assert_eq!(state.pending_initial_resize, None);
                })
                .await
                .expect("runtime and display lock must progress during IPC");
                release_tx.send(()).unwrap();
                assert_eq!(
                    task.await.unwrap(),
                    DesktopSize {
                        width: 1600,
                        height: 900
                    }
                );
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn initial_resize_cancelled_job_cannot_overtake_next_request() {
        use std::future::Future;
        for via_display_control in [false, true] {
            for target in [(1920, 1080), (1280, 720)] {
                let (mut display, _rx) = headless_display_for_callback_test((1920, 1080));
                let inner = Arc::clone(&display.inner);
                let shared = Arc::new(EgfxShared::with_codec_policy(
                    3,
                    crate::egfx::EgfxCodecPolicy::Auto,
                ));
                shared.set_surface_size(1920, 1080);
                inner.lock().await.egfx_shared = Some(Arc::clone(&shared));
                let generation = shared.generation();
                let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
                let (release_tx, release_rx) = std::sync::mpsc::channel();
                let external = Arc::new(std::sync::Mutex::new((1920, 1080)));
                let old_external = Arc::clone(&external);
                let old = tokio::spawn(async move {
                    display
                        .request_initial_size_with(
                            DesktopSize {
                                width: 1600,
                                height: 900,
                            },
                            move |_, w, h, _| {
                                entered_tx.send(()).unwrap();
                                wait_for_release(release_rx);
                                *old_external.lock().unwrap() = (w, h);
                                Ok(())
                            },
                            prepare_headless_layout_for_test,
                        )
                        .await
                });
                entered_rx.await.unwrap();
                old.abort();
                assert!(old.await.unwrap_err().is_cancelled());
                let gate = Arc::clone(&inner.lock().await.resize_gate);
                assert!(gate.try_lock().is_err(), "detached job must retain permit");
                assert_eq!(inner.lock().await.pending_initial_resize, None);
                assert_eq!(shared.generation(), generation);
                assert_eq!(shared.get_surface_size(), (1920, 1080));
                let mut replacement = HyprDisplay {
                    inner: Arc::clone(&inner),
                    resize_output: resize_headless_output,
                };
                let new_external = Arc::clone(&external);
                let called = Arc::new(AtomicBool::new(false));
                let new_called = Arc::clone(&called);
                let (started_tx, started_rx) = tokio::sync::oneshot::channel();
                let replacement = tokio::spawn(async move {
                    if via_display_control {
                        tokio::task::spawn_blocking(move || {
                            started_tx.send(()).unwrap();
                            replacement.request_layout_with(
                                single_primary(target.0, target.1),
                                move |_, w, h, _| {
                                    new_called.store(true, Ordering::Release);
                                    *new_external.lock().unwrap() = (w, h);
                                    Ok(())
                                },
                                refresh_headless_layout_for_test,
                            )
                        })
                        .await
                        .unwrap();
                    } else {
                        let future = replacement.request_initial_size_with(
                            DesktopSize {
                                width: target.0 as u16,
                                height: target.1 as u16,
                            },
                            move |_, w, h, _| {
                                new_called.store(true, Ordering::Release);
                                *new_external.lock().unwrap() = (w, h);
                                Ok(())
                            },
                            prepare_headless_layout_for_test,
                        );
                        tokio::pin!(future);
                        std::future::poll_fn(|cx| {
                            assert!(future.as_mut().poll(cx).is_pending());
                            std::task::Poll::Ready(())
                        })
                        .await;
                        started_tx.send(()).unwrap();
                        future.await;
                    }
                });
                started_rx.await.unwrap();
                assert!(gate.try_lock().is_err());
                assert!(!called.load(Ordering::Acquire));
                release_tx.send(()).unwrap();
                tokio::time::timeout(Duration::from_secs(1), replacement)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(called.load(Ordering::Acquire));
                assert_eq!(*external.lock().unwrap(), target);
                let state = inner.lock().await;
                assert_eq!(state.resolution, target);
                assert!(!state.output_size_unconfirmed);
                assert_eq!(state.output_layout.snapshot().unwrap().output_w, target.0);
                assert_eq!(
                    shared.get_surface_size(),
                    (target.0 as u16, target.1 as u16)
                );
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn initial_resize_shutdown_waits_without_locking_out_runtime() {
        let (mut display, _rx) = headless_display_for_callback_test((1920, 1080));
        let inner = Arc::clone(&display.inner);
        let handle = HyprDisplayHandle {
            inner: Arc::clone(&inner),
            session_epoch: Arc::new(AtomicU64::new(0)),
        };
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let task = tokio::spawn(async move {
            display
                .request_initial_size_with(
                    DesktopSize {
                        width: 1600,
                        height: 900,
                    },
                    move |_, _, _, _| {
                        entered_tx.send(()).unwrap();
                        wait_for_release(release_rx);
                        Ok(())
                    },
                    prepare_headless_layout_for_test,
                )
                .await
        });
        entered_rx.await.unwrap();
        task.abort();
        let _ = task.await;
        let shutdown = tokio::spawn(async move { handle.shutdown().await });
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if inner.lock().await.closed {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(!shutdown.is_finished());
        assert!(inner.lock().await.stop_flag.load(Ordering::Acquire));
        release_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(1), shutdown)
            .await
            .unwrap()
            .unwrap();
        let mut display = HyprDisplay {
            inner: Arc::clone(&inner),
            resize_output: resize_headless_output,
        };
        display
            .request_initial_size_with(
                DesktopSize {
                    width: 1600,
                    height: 900,
                },
                |_, _, _, _| panic!("closed display must not issue IPC"),
                |_, _| panic!("closed display must not prepare layout"),
            )
            .await;
        tokio::task::spawn_blocking(move || {
            display.request_layout_with(
                single_primary(1600, 900),
                |_, _, _, _| panic!("closed DisplayControl must not issue IPC"),
                |_, _, _| panic!("closed DisplayControl must not refresh layout"),
            )
        })
        .await
        .unwrap();
        assert_eq!(inner.lock().await.pending_initial_resize, None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn initial_resize_cancelled_job_retains_output_owner_until_completion() {
        let (mut display, _rx) = headless_display_for_callback_test((1920, 1080));
        let owner = Arc::downgrade(&display.inner);
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let task = tokio::spawn(async move {
            display
                .request_initial_size_with(
                    DesktopSize {
                        width: 1600,
                        height: 900,
                    },
                    move |_, _, _, _| {
                        entered_tx.send(()).unwrap();
                        wait_for_release(release_rx);
                        Ok(())
                    },
                    prepare_headless_layout_for_test,
                )
                .await
        });
        entered_rx.await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(
            owner.upgrade().is_some(),
            "detached IPC must retain output cleanup ownership"
        );
        release_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            while owner.upgrade().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("completed job must release its final display lease");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn capture_updates_waits_for_cancelled_resize_and_rejects_closed_display() {
        let (mut display, _rx) = headless_display_for_callback_test((1920, 1080));
        let inner = Arc::clone(&display.inner);
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let task = tokio::spawn(async move {
            display
                .request_initial_size_with(
                    DesktopSize {
                        width: 1600,
                        height: 900,
                    },
                    move |_, _, _, _| {
                        entered_tx.send(()).unwrap();
                        wait_for_release(release_rx);
                        Ok(())
                    },
                    prepare_headless_layout_for_test,
                )
                .await
        });
        entered_rx.await.unwrap();
        task.abort();
        let _ = task.await;
        let mut next = HyprDisplay {
            inner: Arc::clone(&inner),
            resize_output: resize_headless_output,
        };
        {
            let mut updates = Box::pin(next.start_capture_updates());
            std::future::poll_fn(|cx| {
                assert!(
                    updates.as_mut().poll(cx).is_pending(),
                    "updates must wait before touching Wayland"
                );
                std::task::Poll::Ready(())
            })
            .await;
            assert!(!inner.lock().await.stop_flag.load(Ordering::Acquire));
            // Drop the waiting callback before opening its gate: no compositor
            // exists in this deterministic boundary test.
        }
        inner.lock().await.closed = true;
        release_tx.send(()).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(1), next.start_capture_updates())
            .await
            .unwrap();
        assert!(result.is_err());
        assert!(result.err().unwrap().to_string().contains("display closed"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn capture_updates_rechecks_closed_after_capture_join() {
        let (mut display, _rx) = headless_display_for_callback_test((1920, 1080));
        let inner = Arc::clone(&display.inner);
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        inner.lock().await.capture_handle =
            Some(std::thread::spawn(move || wait_for_release(release_rx)));
        let mut updates = Box::pin(display.start_capture_updates());
        std::future::poll_fn(|cx| {
            assert!(updates.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        assert!(inner.lock().await.capture_handle.is_none());
        let shutdown = tokio::spawn({
            let inner = Arc::clone(&inner);
            async move {
                HyprDisplayHandle {
                    inner,
                    session_epoch: Arc::new(AtomicU64::new(0)),
                }
                .shutdown()
                .await;
            }
        });
        tokio::time::timeout(Duration::from_secs(1), async {
            while !inner.lock().await.closed {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        release_tx.send(()).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(1), updates)
            .await
            .unwrap();
        assert!(result.err().unwrap().to_string().contains("display closed"));
        tokio::time::timeout(Duration::from_secs(1), shutdown)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn initial_resize_preparation_panic_preserves_state() {
        for panic in [false, true] {
            let (mut display, _rx) = headless_display_for_callback_test((1920, 1080));
            let generation = display
                .inner
                .lock()
                .await
                .output_layout
                .snapshot()
                .unwrap()
                .geometry_generation;
            let size = display
                .request_initial_size_with(
                    DesktopSize {
                        width: 1600,
                        height: 900,
                    },
                    |_, _, _, _| Ok(()),
                    move |_, _| {
                        if panic {
                            panic!("injected preparation panic");
                        }
                        anyhow::bail!("injected preparation failure")
                    },
                )
                .await;
            assert_eq!(
                size,
                DesktopSize {
                    width: 1920,
                    height: 1080
                }
            );
            let state = display.inner.lock().await;
            assert_eq!(state.pending_initial_resize, None);
            assert!(state.output_size_unconfirmed);
            assert_eq!(
                state.output_layout.snapshot().unwrap().geometry_generation,
                generation
            );
        }
    }

    #[test]
    fn managed_headless_displaycontrol_still_targets_headless_output_resize() {
        let decision = display_control_resize_decision(
            &single_primary(1600, 900),
            false,
            false,
            (1920, 1080),
            None,
        )
        .unwrap();

        assert_eq!(decision.target, ResizeTarget::ManagedHeadlessOutput);
        assert_eq!((decision.width, decision.height), (1600, 900));
    }

    #[test]
    fn managed_headless_displaycontrol_callback_resizes_headless_and_emits_resize() {
        let (mut display, mut rx) =
            headless_display_for_callback_test_with_scale((1920, 1080), 2.0);
        let mut called = None;

        display.request_layout_with(
            single_primary(1600, 900),
            |name, width, height, scale| {
                called = Some((name.to_string(), width, height, scale));
                Ok(())
            },
            refresh_headless_layout_for_test,
        );

        assert_eq!(called, Some(("HEADLESS-1".into(), 1600, 900, 2.0)));
        match rx.try_recv().expect("resize update") {
            DisplayUpdate::Resize(size) => {
                assert_eq!(
                    size,
                    DesktopSize {
                        width: 1600,
                        height: 900
                    }
                );
            }
            other => panic!("expected resize update, got {other:?}"),
        }

        let inner = display.inner.blocking_lock();
        assert_eq!(inner.resolution, (1600, 900));
    }

    #[test]
    fn managed_headless_displaycontrol_callback_failure_preserves_state_and_emits_no_resize() {
        let (mut display, mut rx) = headless_display_for_callback_test((1920, 1080));

        display.request_layout_with(
            single_primary(1600, 900),
            |_name, _width, _height, _scale| anyhow::bail!("resize failed"),
            |_layout, _output_name, _presentation| {
                panic!("layout refresh must not run after headless resize failure")
            },
        );

        assert!(rx.try_recv().is_err());
        let inner = display.inner.blocking_lock();
        assert_eq!(inner.resolution, (1920, 1080));
        assert_eq!((inner.width, inner.height), (1920, 1080));
    }

    #[test]
    fn managed_headless_displaycontrol_callback_layout_failure_preserves_rdp_state() {
        let (mut display, mut rx) = headless_display_for_callback_test((1920, 1080));
        let mut called = None;

        display.request_layout_with(
            single_primary(1600, 900),
            |name, width, height, _scale| {
                called = Some((name.to_string(), width, height));
                Ok(())
            },
            |_layout, _output_name, _presentation| anyhow::bail!("layout refresh failed"),
        );

        assert_eq!(called, Some(("HEADLESS-1".into(), 1600, 900)));
        assert!(rx.try_recv().is_err());
        let inner = display.inner.blocking_lock();
        assert_eq!(inner.resolution, (1920, 1080));
        assert_eq!((inner.width, inner.height), (1920, 1080));
    }

    #[test]
    fn managed_headless_resize_side_effects_run_only_after_headless_resize_succeeds() {
        let mut inner = headless_inner_for_resize_test((1920, 1080));
        let mut called = None;
        let decision = ResizeDecision {
            target: ResizeTarget::ManagedHeadlessOutput,
            width: 1600,
            height: 900,
        };

        let desktop_size = apply_resize_decision_with(
            &mut inner,
            decision,
            |name, width, height, _scale| {
                called = Some((name.to_string(), width, height));
                Ok(())
            },
            refresh_headless_layout_for_test,
        )
        .expect("resize applies");

        assert_eq!(called, Some(("HEADLESS-1".into(), 1600, 900)));
        assert_eq!(
            desktop_size,
            DesktopSize {
                width: 1600,
                height: 900
            }
        );
        assert_eq!(inner.resolution, (1600, 900));
        assert_eq!((inner.width, inner.height), (1600, 900));
    }

    #[test]
    fn managed_headless_resize_failure_preserves_existing_presentation_state() {
        let mut inner = headless_inner_for_resize_test((1920, 1080));
        let decision = ResizeDecision {
            target: ResizeTarget::ManagedHeadlessOutput,
            width: 1600,
            height: 900,
        };

        assert!(apply_resize_decision_with(
            &mut inner,
            decision,
            |_name, _width, _height, _scale| anyhow::bail!("resize failed"),
            |_layout, _output_name, _presentation| {
                panic!("layout refresh must not run after headless resize failure")
            }
        )
        .is_none());

        assert_eq!(inner.resolution, (1920, 1080));
        assert_eq!((inner.width, inner.height), (1920, 1080));
    }

    #[test]
    fn managed_headless_fixed_and_unchanged_resize_requests_remain_noops() {
        assert_eq!(
            initial_size_resize_decision(false, true, (1920, 1080), (1600, 900), None),
            None
        );
        assert_eq!(
            display_control_resize_decision(
                &single_primary(1600, 900),
                false,
                true,
                (1920, 1080),
                None
            ),
            None
        );
        assert_eq!(
            display_control_resize_decision(
                &single_primary(1920, 1080),
                false,
                false,
                (1920, 1080),
                None
            ),
            None
        );
    }

    #[test]
    fn explicit_followed_headless_recovers_client_geometry_after_config_reload() {
        let (tx, mut rx) = display_update_channel();
        let mut inner = headless_inner_for_resize_test_with_tx((2560, 1600), tx);
        inner.output = Some(inner.output_name.clone());
        inner.follow_client_display = true;
        inner.headless_scale = 5.0 / 3.0;
        inner
            .output_layout
            .update_snapshot_for_test("HEADLESS-1", 1920, 1080, 1920, 1080, 0, 0, (2560, 1600))
            .unwrap();
        let inner = Arc::new(Mutex::new(inner));
        reapply_managed_headless_after_reload_with(
            &Arc::downgrade(&inner),
            |_name, _width, _height, _scale| Ok(()),
            prepare_headless_layout_for_test,
        );
        let locked = inner.blocking_lock();
        let snapshot = locked.output_layout.snapshot().unwrap();
        assert_eq!((snapshot.output_w, snapshot.output_h), (2560, 1600));
        assert!(snapshot.presentation_geometry.is_identity());
        assert!(!locked.output_size_unconfirmed);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn managed_headless_config_reload_reapplies_session_size_scale_and_identity_layout() {
        let (tx, mut rx) = display_update_channel();
        let mut inner = headless_inner_for_resize_test_with_tx((3774, 2138), tx);
        inner.headless_scale = 2.0;
        // Simulate Hyprland resetting the managed output to 1920x1080 and
        // capture refreshing source dimensions to 1920x1080 while keeping the
        // 3774x2138 client presentation.
        inner
            .output_layout
            .update_snapshot_for_test("HEADLESS-1", 1920, 1080, 1920, 1080, 0, 0, (3774, 2138))
            .expect("simulated reload drift snapshot");
        assert!(
            !inner
                .output_layout
                .snapshot()
                .expect("snapshot")
                .presentation_geometry
                .is_identity(),
            "precondition: reload left non-identity upscaled geometry"
        );

        let inner = Arc::new(Mutex::new(inner));
        let log: ResizeLog = Arc::new(std::sync::Mutex::new(Vec::new()));
        let keep_running = reapply_managed_headless_after_reload_with(
            &Arc::downgrade(&inner),
            recording_resize(&log),
            prepare_headless_layout_for_test,
        );

        assert!(keep_running);
        assert_eq!(
            *log.lock().unwrap(),
            vec![("HEADLESS-1".into(), 3774, 2138, 2.0)]
        );
        let locked = inner.blocking_lock();
        assert!(!locked.output_size_unconfirmed);
        let snapshot = locked.output_layout.snapshot().expect("refreshed snapshot");
        assert!(snapshot.presentation_geometry.is_identity());
        assert_eq!((snapshot.output_w, snapshot.output_h), (3774, 2138));
        assert!(
            rx.try_recv().is_err(),
            "re-applying unchanged presentation size must not emit DisplayUpdate::Resize"
        );
    }

    #[test]
    fn managed_headless_config_reload_also_reapplies_fixed_resolution_output() {
        let mut inner = headless_inner_for_resize_test((2560, 1440));
        inner.headless_scale = 1.5;
        inner.resolution_fixed = true;
        let inner = Arc::new(Mutex::new(inner));
        let log: ResizeLog = Arc::new(std::sync::Mutex::new(Vec::new()));

        let keep_running = reapply_managed_headless_after_reload_with(
            &Arc::downgrade(&inner),
            recording_resize(&log),
            prepare_headless_layout_for_test,
        );

        assert!(keep_running);
        assert_eq!(
            *log.lock().unwrap(),
            vec![("HEADLESS-1".into(), 2560, 1440, 1.5)]
        );
    }

    #[test]
    fn physical_output_ignores_config_reload_reapplication() {
        let mut inner = headless_inner_for_resize_test((2560, 1440));
        inner.output = Some("DP-1".into());
        inner.output_name = "DP-1".into();
        inner.idle_resolution = None;
        let inner = Arc::new(Mutex::new(inner));

        let keep_running = reapply_managed_headless_after_reload_with(
            &Arc::downgrade(&inner),
            |_name, _w, _h, _scale| panic!("physical output must never be resized on reload"),
            |_name, _size| panic!("physical output layout must not be refreshed by reload watcher"),
        );

        assert!(!keep_running);
    }

    #[test]
    fn config_reload_serializes_with_resize_gate_and_does_not_hold_display_lock_during_ipc() {
        let mut inner = headless_inner_for_resize_test((1920, 1080));
        inner.headless_scale = 2.0;
        let gate = Arc::clone(&inner.resize_gate);
        let inner = Arc::new(Mutex::new(inner));

        let permit = gate.blocking_lock();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let log: ResizeLog = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log_for_thread = Arc::clone(&log);
        let inner_weak = Arc::downgrade(&inner);
        let inner_for_probe = Arc::clone(&inner);

        let worker = std::thread::spawn(move || {
            reapply_managed_headless_after_reload_with(
                &inner_weak,
                move |name, width, height, scale| {
                    // Display lock must not be held across blocking IPC.
                    assert!(
                        inner_for_probe.try_lock().is_ok(),
                        "HyprDisplayInner lock must not be held during reload IPC"
                    );
                    log_for_thread
                        .lock()
                        .unwrap()
                        .push((name.to_owned(), width, height, scale));
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                    Ok(())
                },
                prepare_headless_layout_for_test,
            )
        });

        // While resize_gate is held, reload must wait rather than racing IPC.
        assert!(
            entered_rx.recv_timeout(Duration::from_millis(50)).is_err(),
            "reload IPC ran before resize_gate was released"
        );

        // Simulate the in-flight resize committing a new session resolution
        // before releasing the gate.
        {
            let mut locked = inner.blocking_lock();
            locked.resolution = (2560, 1440);
            locked.width = 2560;
            locked.height = 1440;
        }
        drop(permit);

        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reload entered IPC once resize_gate was released");
        release_tx.send(()).unwrap();
        assert!(worker.join().unwrap());
        assert_eq!(
            *log.lock().unwrap(),
            vec![("HEADLESS-1".into(), 2560, 1440, 2.0)]
        );
    }

    #[test]
    fn config_reload_failure_retains_unconfirmed_state_and_keeps_watcher_alive() {
        let inner = Arc::new(Mutex::new(headless_inner_for_resize_test((2560, 1440))));

        let keep_after_resize_err = reapply_managed_headless_after_reload_with(
            &Arc::downgrade(&inner),
            |_name, _w, _h, _scale| anyhow::bail!("hyprctl timeout"),
            |_name, _size| panic!("layout prep must not run after resize failure"),
        );
        assert!(keep_after_resize_err);
        assert!(inner.blocking_lock().output_size_unconfirmed);

        let keep_after_layout_err = reapply_managed_headless_after_reload_with(
            &Arc::downgrade(&inner),
            |_name, _w, _h, _scale| Ok(()),
            |_name, _size| anyhow::bail!("monitors json failed"),
        );
        assert!(keep_after_layout_err);
        assert!(inner.blocking_lock().output_size_unconfirmed);
    }

    #[test]
    fn config_reload_skips_closed_or_dropped_display() {
        let mut inner = headless_inner_for_resize_test((2560, 1440));
        inner.closed = true;
        let inner = Arc::new(Mutex::new(inner));

        assert!(!reapply_managed_headless_after_reload_with(
            &Arc::downgrade(&inner),
            |_name, _w, _h, _scale| panic!("closed display must not run reload IPC"),
            |_name, _size| panic!("closed display must not refresh layout"),
        ));

        let weak = Arc::downgrade(&inner);
        drop(inner);
        assert!(!reapply_managed_headless_after_reload_with(
            &weak,
            |_name, _w, _h, _scale| panic!("dropped display must not run reload IPC"),
            |_name, _size| panic!("dropped display must not refresh layout"),
        ));
    }

    #[tokio::test]
    async fn shutdown_joins_in_flight_config_reload_watcher_without_deadlocking() {
        let (handle, _rx) = headless_handle_after_session((1920, 1080), (2560, 1440), 2.0);
        // Simulate drifted layout so we can prove shutdown prevents stale
        // layout publication after `closed = true`.
        handle
            .inner
            .lock()
            .await
            .output_layout
            .update_snapshot_for_test("HEADLESS-1", 1920, 1080, 1920, 1080, 0, 0, (2560, 1440))
            .expect("drifted layout");

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let watcher_shutdown = Arc::new(AtomicBool::new(false));
        let inner_weak = Arc::downgrade(&handle.inner);

        let watcher_thread = std::thread::spawn(move || {
            let keep = reapply_managed_headless_after_reload_with(
                &inner_weak,
                move |_name, _w, _h, _scale| {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                    Ok(())
                },
                prepare_headless_layout_for_test,
            );
            assert!(
                !keep,
                "watcher must observe closed state once shutdown begins"
            );
        });

        handle.inner.lock().await.reload_watcher = Some(
            config_reload::ManagedHeadlessReloadWatcher::from_parts_for_test(
                watcher_shutdown,
                watcher_thread,
            ),
        );

        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("watcher entered in-flight reload IPC while holding resize_gate");

        let shutdown_task = {
            let handle = handle.clone();
            tokio::spawn(async move { handle.shutdown().await })
        };

        // Release the in-flight IPC slightly after shutdown begins; shutdown
        // must join the watcher cleanly without deadlocking on resize_gate.
        tokio::time::sleep(Duration::from_millis(30)).await;
        release_tx.send(()).unwrap();

        tokio::time::timeout(Duration::from_secs(3), shutdown_task)
            .await
            .expect("shutdown must not deadlock with in-flight reload watcher")
            .expect("shutdown task finished cleanly");

        let locked = handle.inner.lock().await;
        assert!(locked.closed);
        assert!(locked.reload_watcher.is_none());
        let snapshot = locked.output_layout.snapshot().expect("snapshot remains");
        assert_eq!(
            (snapshot.output_w, snapshot.output_h),
            (1920, 1080),
            "closed display must not publish a stale reload layout"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn request_layout_offloads_safely_from_tokio_runtime() {
        let (mut display, mut rx) =
            headless_display_for_callback_test_with_scale((1920, 1080), 1.25);
        let log: ResizeLog = Arc::new(std::sync::Mutex::new(Vec::new()));

        // Regression for Issue #146: ironrdp-server invokes `request_layout`
        // directly on the Tokio async task without `spawn_blocking`. Calling
        // `blocking_lock` inline would panic on a `current_thread` runtime.
        display.request_layout_dispatch(
            single_primary(2496, 1664),
            recording_resize(&log),
            refresh_headless_layout_for_test,
        );

        let update = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("DisplayControl resize must finish promptly")
            .expect("DisplayUpdate::Resize emitted");
        assert!(matches!(
            update,
            DisplayUpdate::Resize(DesktopSize {
                width: 2496,
                height: 1664,
            })
        ));
        assert_eq!(
            *log.lock().unwrap(),
            vec![("HEADLESS-1".into(), 2496, 1664, 1.25)]
        );
        assert_eq!(
            display.size().await,
            DesktopSize {
                width: 2496,
                height: 1664,
            }
        );
    }
}
