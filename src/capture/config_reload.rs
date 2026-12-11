use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};

use crate::hyprland;

const CONFIG_RELOAD_POLL_INTERVAL: Duration = Duration::from_millis(200);
const RECONNECT_RETRY_STEPS: usize = 10;
const RECONNECT_RETRY_STEP: Duration = Duration::from_millis(100);
const MAX_COALESCED_EVENTS: usize = 64;

/// Watches Hyprland socket2 for `configreloaded` events and asks the managed
/// headless display owner to re-apply its monitor rule.
///
/// Hyprland clears runtime monitor rules (`hl.monitor(...)` / `keyword monitor`)
/// on every config reload, synchronously applies the config file's rules, and
/// then emits `configreloaded>>` on socket2.
pub(super) struct ManagedHeadlessReloadWatcher {
    shutdown: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl ManagedHeadlessReloadWatcher {
    pub(super) fn spawn(mut reapply: impl FnMut() -> bool + Send + 'static) -> Result<Self> {
        let shutdown = Arc::new(AtomicBool::new(false));
        let thread_shutdown = Arc::clone(&shutdown);

        let thread = thread::Builder::new()
            .name("hypr-rdp-reload".into())
            .spawn(move || {
                tracing::info!("Listening for Hyprland configreloaded events");
                let mut reconcile_on_start = false;
                while !thread_shutdown.load(Ordering::Acquire) {
                    match connect_event_stream() {
                        Ok(mut events) => {
                            match drive_config_reload_events(
                                &mut events,
                                &thread_shutdown,
                                reconcile_on_start,
                                &mut reapply,
                            ) {
                                ReloadDriveExit::Shutdown | ReloadDriveExit::TargetGone => return,
                                ReloadDriveExit::StreamFailed(err) => {
                                    tracing::debug!(
                                        "Hyprland config-reload event stream failed: {:#}",
                                        err
                                    );
                                    reconcile_on_start = true;
                                }
                            }
                        }
                        Err(err) => {
                            tracing::debug!(
                                "Hyprland event socket unavailable for config-reload watcher: {:#}",
                                err
                            );
                            reconcile_on_start = true;
                        }
                    }

                    for _ in 0..RECONNECT_RETRY_STEPS {
                        if thread_shutdown.load(Ordering::Acquire) {
                            return;
                        }
                        thread::sleep(RECONNECT_RETRY_STEP);
                    }
                }
            })
            .context("failed to spawn config-reload watcher thread")?;

        Ok(Self {
            shutdown,
            thread: Some(thread),
        })
    }

    pub(super) fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
    }

    pub(super) fn join(&mut self) {
        self.request_shutdown();
        if let Some(handle) = self.thread.take() {
            if handle.thread().id() != thread::current().id() {
                let _ = handle.join();
            }
        }
    }

    #[cfg(test)]
    pub(super) fn from_parts_for_test(
        shutdown: Arc<AtomicBool>,
        thread: thread::JoinHandle<()>,
    ) -> Self {
        Self {
            shutdown,
            thread: Some(thread),
        }
    }
}

impl Drop for ManagedHeadlessReloadWatcher {
    fn drop(&mut self) {
        self.join();
    }
}

fn connect_event_stream() -> Result<hyprland::EventStream> {
    let events = hyprland::EventStream::connect()?;
    events.ensure_registered()?;
    Ok(events)
}

#[derive(Debug)]
enum ReloadDriveExit {
    Shutdown,
    TargetGone,
    StreamFailed(anyhow::Error),
}

trait ConfigReloadEventSource {
    fn next_reload_event(&mut self, timeout: Duration) -> Result<Option<(String, String)>>;
}

impl ConfigReloadEventSource for hyprland::EventStream {
    fn next_reload_event(&mut self, timeout: Duration) -> Result<Option<(String, String)>> {
        self.next_event(timeout)
    }
}

/// Pump socket2 events and invoke `reapply` whenever Hyprland emits
/// `configreloaded`. Consecutive buffered events are coalesced into one
/// `reapply` call. When `reconcile_on_start` is true (after a stream
/// reconnect), `reapply` runs once up front so reloads missed while
/// disconnected are recovered. `reapply` returns `false` when the managed
/// display is gone or closed.
fn drive_config_reload_events(
    source: &mut impl ConfigReloadEventSource,
    shutdown: &AtomicBool,
    reconcile_on_start: bool,
    reapply: &mut impl FnMut() -> bool,
) -> ReloadDriveExit {
    if shutdown.load(Ordering::Acquire) {
        return ReloadDriveExit::Shutdown;
    }

    if reconcile_on_start && !reapply() {
        return ReloadDriveExit::TargetGone;
    }

    loop {
        if shutdown.load(Ordering::Acquire) {
            return ReloadDriveExit::Shutdown;
        }

        match source.next_reload_event(CONFIG_RELOAD_POLL_INTERVAL) {
            Ok(Some((event, _))) if event == "configreloaded" => {
                // Drain already-buffered lines with a zero-timeout poll so a
                // burst of reloads produces a single reapplication.
                let mut stream_err = None;
                for _ in 0..MAX_COALESCED_EVENTS {
                    if shutdown.load(Ordering::Acquire) {
                        return ReloadDriveExit::Shutdown;
                    }
                    match source.next_reload_event(Duration::ZERO) {
                        Ok(Some(_)) => {}
                        Ok(None) => break,
                        Err(err) => {
                            stream_err = Some(err);
                            break;
                        }
                    }
                }

                if shutdown.load(Ordering::Acquire) {
                    return ReloadDriveExit::Shutdown;
                }
                if !reapply() {
                    return ReloadDriveExit::TargetGone;
                }
                if let Some(err) = stream_err {
                    return ReloadDriveExit::StreamFailed(err);
                }
            }
            Ok(Some(_)) | Ok(None) => {}
            Err(err) => return ReloadDriveExit::StreamFailed(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    struct FakeReloadEventSource {
        events: VecDeque<Result<Option<(String, String)>>>,
        shutdown_after: Option<(usize, Arc<AtomicBool>)>,
        reads: usize,
    }

    impl FakeReloadEventSource {
        fn new(events: Vec<Result<Option<(String, String)>>>) -> Self {
            Self {
                events: events.into(),
                shutdown_after: None,
                reads: 0,
            }
        }

        fn shutdown_after(mut self, reads: usize, shutdown: Arc<AtomicBool>) -> Self {
            self.shutdown_after = Some((reads, shutdown));
            self
        }
    }

    impl ConfigReloadEventSource for FakeReloadEventSource {
        fn next_reload_event(&mut self, timeout: Duration) -> Result<Option<(String, String)>> {
            if let Some((limit, ref shutdown)) = self.shutdown_after {
                if self.reads >= limit {
                    shutdown.store(true, Ordering::Release);
                    return Ok(None);
                }
            }
            self.reads += 1;
            match self.events.pop_front() {
                Some(item) => item,
                None if timeout.is_zero() => Ok(None),
                None => Err(anyhow::anyhow!("stream ended")),
            }
        }
    }

    #[test]
    fn configreloaded_triggers_reapply_and_ignores_unrelated_events() {
        let shutdown = Arc::new(AtomicBool::new(false));
        let mut source = FakeReloadEventSource::new(vec![
            Ok(Some(("activewindow".into(), "foot,term".into()))),
            Ok(Some(("configreloaded".into(), String::new()))),
            Ok(None), // end of zero-timeout coalescing drain
            Ok(Some(("activelayout".into(), "kbd,English".into()))),
            Ok(None),
        ])
        .shutdown_after(5, Arc::clone(&shutdown));

        let mut calls = 0usize;
        let exit = drive_config_reload_events(&mut source, &shutdown, false, &mut || {
            calls += 1;
            true
        });

        assert!(matches!(exit, ReloadDriveExit::Shutdown));
        assert_eq!(calls, 1);
    }

    #[test]
    fn buffered_burst_of_configreloaded_events_coalesces_into_one_reapply() {
        let shutdown = Arc::new(AtomicBool::new(false));
        let mut source = FakeReloadEventSource::new(vec![
            Ok(Some(("configreloaded".into(), String::new()))),
            Ok(Some(("configreloaded".into(), String::new()))),
            Ok(Some(("monitoradded".into(), "DP-1".into()))),
            Ok(Some(("configreloaded".into(), String::new()))),
            Ok(None),
        ])
        .shutdown_after(5, Arc::clone(&shutdown));

        let mut calls = 0usize;
        let exit = drive_config_reload_events(&mut source, &shutdown, false, &mut || {
            calls += 1;
            true
        });

        assert!(matches!(exit, ReloadDriveExit::Shutdown));
        assert_eq!(calls, 1);
    }

    #[test]
    fn reconnect_reconciles_once_before_waiting_for_new_events() {
        let shutdown = Arc::new(AtomicBool::new(false));
        let mut source =
            FakeReloadEventSource::new(vec![Ok(None)]).shutdown_after(1, Arc::clone(&shutdown));

        let mut calls = 0usize;
        let exit = drive_config_reload_events(&mut source, &shutdown, true, &mut || {
            calls += 1;
            true
        });

        assert!(matches!(exit, ReloadDriveExit::Shutdown));
        assert_eq!(calls, 1);
    }

    #[test]
    fn drive_exits_when_target_is_gone() {
        let shutdown = AtomicBool::new(false);
        let mut source = FakeReloadEventSource::new(vec![
            Ok(Some(("configreloaded".into(), String::new()))),
            Ok(None),
        ]);

        let mut calls = 0usize;
        let exit = drive_config_reload_events(&mut source, &shutdown, false, &mut || {
            calls += 1;
            false
        });

        assert!(matches!(exit, ReloadDriveExit::TargetGone));
        assert_eq!(calls, 1);
    }

    #[test]
    fn drive_exits_when_target_is_gone_during_reconnect_reconcile() {
        let shutdown = AtomicBool::new(false);
        let mut source = FakeReloadEventSource::new(vec![]);

        let exit = drive_config_reload_events(&mut source, &shutdown, true, &mut || false);

        assert!(matches!(exit, ReloadDriveExit::TargetGone));
        assert_eq!(source.reads, 0);
    }

    #[test]
    fn drive_returns_stream_failed_after_reapplying_received_reload() {
        let shutdown = AtomicBool::new(false);
        let mut source = FakeReloadEventSource::new(vec![
            Ok(Some(("configreloaded".into(), String::new()))),
            Err(anyhow::anyhow!("Hyprland event socket closed")),
        ]);

        let mut calls = 0usize;
        let exit = drive_config_reload_events(&mut source, &shutdown, false, &mut || {
            calls += 1;
            true
        });

        assert!(matches!(exit, ReloadDriveExit::StreamFailed(_)));
        assert_eq!(calls, 1);
    }

    #[test]
    fn drive_exits_immediately_when_shutdown_is_already_requested() {
        let shutdown = AtomicBool::new(true);
        let mut source =
            FakeReloadEventSource::new(vec![Ok(Some(("configreloaded".into(), String::new())))]);

        let mut calls = 0usize;
        let exit = drive_config_reload_events(&mut source, &shutdown, true, &mut || {
            calls += 1;
            true
        });

        assert!(matches!(exit, ReloadDriveExit::Shutdown));
        assert_eq!(calls, 0);
        assert_eq!(source.reads, 0);
    }
}
