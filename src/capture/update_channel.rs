use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use ironrdp_server::{BitmapUpdate, DisplayUpdate};
use tokio::sync::Notify;

#[derive(Debug, PartialEq, Eq)]
#[cfg(test)]
pub(super) enum TryRecvError {
    Empty,
    Disconnected,
}

struct DisplayUpdateQueue {
    /// Non-bitmap control updates (e.g. `Resize`, pointer updates), delivered
    /// strictly in FIFO order ahead of any queued bitmap frame.
    control: VecDeque<DisplayUpdate>,
    /// Single latest-wins slot for legacy full-frame `DisplayUpdate::Bitmap`
    /// updates. Overwriting an unconsumed frame bounds memory to one frame and
    /// prevents multi-second latency accumulation under load (Issue #132).
    latest_bitmap: Option<BitmapUpdate>,
    sender_count: usize,
    closed: bool,
}

impl DisplayUpdateQueue {
    fn pop_next(&mut self) -> Option<DisplayUpdate> {
        if let Some(control) = self.control.pop_front() {
            return Some(control);
        }
        self.latest_bitmap.take().map(DisplayUpdate::Bitmap)
    }
}

struct SharedDisplayUpdates {
    state: Mutex<DisplayUpdateQueue>,
    notify: Notify,
}

/// Bounded producer half for `DisplayUpdate` messages.
///
/// Control updates are queued losslessly in FIFO order; `DisplayUpdate::Bitmap`
/// updates coalesce into a single latest-wins slot so stale frames are dropped
/// immediately instead of accumulating in memory.
pub(crate) struct DisplayUpdateSender {
    shared: Arc<SharedDisplayUpdates>,
}

impl Clone for DisplayUpdateSender {
    fn clone(&self) -> Self {
        {
            let mut state = self
                .shared
                .state
                .lock()
                .expect("display update queue mutex poisoned");
            state.sender_count += 1;
        }
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl Drop for DisplayUpdateSender {
    fn drop(&mut self) {
        let notify = {
            let mut state = self
                .shared
                .state
                .lock()
                .expect("display update queue mutex poisoned");
            state.sender_count = state.sender_count.saturating_sub(1);
            state.sender_count == 0
        };
        if notify {
            self.shared.notify.notify_one();
        }
    }
}

impl DisplayUpdateSender {
    /// Enqueue `update` without blocking. Returns `false` if the receiver has
    /// already been dropped.
    pub(crate) fn send(&self, update: DisplayUpdate) -> bool {
        {
            let mut state = self
                .shared
                .state
                .lock()
                .expect("display update queue mutex poisoned");
            if state.closed {
                return false;
            }
            match update {
                DisplayUpdate::Bitmap(bitmap) => {
                    state.latest_bitmap = Some(bitmap);
                }
                update @ (DisplayUpdate::Resize(_) | DisplayUpdate::GraphicsResize(_)) => {
                    // Any unconsumed pre-resize bitmap carries the old desktop
                    // dimensions and must not be delivered after a Resize.
                    state.latest_bitmap = None;
                    state.control.push_back(update);
                }
                other => {
                    state.control.push_back(other);
                }
            }
        }
        self.shared.notify.notify_one();
        true
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.shared
            .state
            .lock()
            .expect("display update queue mutex poisoned")
            .closed
    }
}

/// Consumer half for `DisplayUpdate` messages, polled by `HyprDisplayUpdates`.
pub(crate) struct DisplayUpdateReceiver {
    shared: Arc<SharedDisplayUpdates>,
}

impl Drop for DisplayUpdateReceiver {
    fn drop(&mut self) {
        let mut state = self
            .shared
            .state
            .lock()
            .expect("display update queue mutex poisoned");
        state.closed = true;
        state.control.clear();
        state.latest_bitmap = None;
    }
}

impl DisplayUpdateReceiver {
    pub(crate) async fn recv(&mut self) -> Option<DisplayUpdate> {
        loop {
            let notified = self.shared.notify.notified();
            {
                let mut state = self
                    .shared
                    .state
                    .lock()
                    .expect("display update queue mutex poisoned");
                if let Some(update) = state.pop_next() {
                    return Some(update);
                }
                if state.sender_count == 0 {
                    return None;
                }
            }
            notified.await;
        }
    }

    #[cfg(all(test, feature = "vaapi"))]
    pub(crate) fn close(&mut self) {
        self.shared
            .state
            .lock()
            .expect("display update queue mutex poisoned")
            .closed = true;
    }

    #[cfg(test)]
    pub(crate) fn try_recv(&mut self) -> Result<DisplayUpdate, TryRecvError> {
        let mut state = self
            .shared
            .state
            .lock()
            .expect("display update queue mutex poisoned");
        if let Some(update) = state.pop_next() {
            return Ok(update);
        }
        if state.sender_count == 0 {
            Err(TryRecvError::Disconnected)
        } else {
            Err(TryRecvError::Empty)
        }
    }

    #[cfg(test)]
    fn queued_bitmap_count(&self) -> usize {
        usize::from(
            self.shared
                .state
                .lock()
                .expect("display update queue mutex poisoned")
                .latest_bitmap
                .is_some(),
        )
    }
}

pub(crate) fn display_update_channel() -> (DisplayUpdateSender, DisplayUpdateReceiver) {
    let shared = Arc::new(SharedDisplayUpdates {
        state: Mutex::new(DisplayUpdateQueue {
            control: VecDeque::new(),
            latest_bitmap: None,
            sender_count: 1,
            closed: false,
        }),
        notify: Notify::new(),
    });
    (
        DisplayUpdateSender {
            shared: Arc::clone(&shared),
        },
        DisplayUpdateReceiver { shared },
    )
}

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU16, NonZeroUsize};

    use bytes::Bytes;
    use ironrdp_server::{DesktopSize, PixelFormat};

    use super::*;

    fn test_bitmap(tag: u8) -> DisplayUpdate {
        DisplayUpdate::Bitmap(BitmapUpdate {
            x: 0,
            y: 0,
            width: NonZeroU16::new(4).unwrap(),
            height: NonZeroU16::new(4).unwrap(),
            format: PixelFormat::BgrA32,
            data: Bytes::from(vec![tag; 4 * 4 * 4]),
            stride: NonZeroUsize::new(16).unwrap(),
        })
    }

    #[tokio::test]
    async fn flooding_bitmaps_retains_only_latest_frame() {
        let (tx, mut rx) = display_update_channel();

        for frame in 1u8..=200 {
            assert!(tx.send(test_bitmap(frame)));
            assert_eq!(
                rx.queued_bitmap_count(),
                1,
                "at most one bitmap frame may be queued at any time"
            );
        }

        let Some(DisplayUpdate::Bitmap(bitmap)) = rx.recv().await else {
            panic!("expected latest bitmap update");
        };
        assert_eq!(bitmap.data[0], 200);
        assert_eq!(rx.try_recv().unwrap_err(), TryRecvError::Empty);
    }

    #[tokio::test]
    async fn control_updates_keep_fifo_order_and_resize_clears_stale_bitmap() {
        let (tx, mut rx) = display_update_channel();

        assert!(tx.send(test_bitmap(1)));
        assert!(tx.send(DisplayUpdate::DefaultPointer));
        assert!(tx.send(DisplayUpdate::Resize(DesktopSize {
            width: 1920,
            height: 1080,
        })));
        // Pre-resize bitmap must have been cleared by Resize.
        assert_eq!(rx.queued_bitmap_count(), 0);
        // Post-resize bitmap arrives after Resize.
        assert!(tx.send(test_bitmap(2)));
        assert!(tx.send(test_bitmap(3)));

        assert!(matches!(
            rx.recv().await,
            Some(DisplayUpdate::DefaultPointer)
        ));
        assert!(matches!(
            rx.recv().await,
            Some(DisplayUpdate::Resize(DesktopSize {
                width: 1920,
                height: 1080,
            }))
        ));
        let Some(DisplayUpdate::Bitmap(bitmap)) = rx.recv().await else {
            panic!("expected post-resize latest bitmap");
        };
        assert_eq!(bitmap.data[0], 3);
        assert_eq!(rx.try_recv().unwrap_err(), TryRecvError::Empty);

        // GraphicsResize must also clear stale pre-resize bitmaps.
        assert!(tx.send(test_bitmap(4)));
        assert!(tx.send(DisplayUpdate::GraphicsResize(DesktopSize {
            width: 1280,
            height: 720,
        })));
        assert_eq!(rx.queued_bitmap_count(), 0);
        assert!(matches!(
            rx.recv().await,
            Some(DisplayUpdate::GraphicsResize(DesktopSize {
                width: 1280,
                height: 720,
            }))
        ));
    }

    #[tokio::test]
    async fn dropping_receiver_marks_closed_and_dropping_senders_ends_stream() {
        let (tx, rx) = display_update_channel();
        assert!(!tx.is_closed());
        assert!(tx.send(test_bitmap(7)));
        drop(rx);
        assert!(tx.is_closed());
        assert!(!tx.send(test_bitmap(8)));

        let (tx2, mut rx2) = display_update_channel();
        let tx2_clone = tx2.clone();
        assert!(tx2.send(test_bitmap(9)));
        drop(tx2);
        drop(tx2_clone);
        let Some(DisplayUpdate::Bitmap(bitmap)) = rx2.recv().await else {
            panic!("queued frame must still drain before EOF");
        };
        assert_eq!(bitmap.data[0], 9);
        assert!(rx2.recv().await.is_none());
    }
}
