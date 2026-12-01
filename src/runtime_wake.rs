//! Frontend adapter. Runtime workers only receive the shared wake handle.
use eframe::egui::{Context, ViewportId};
use jterm_core::runtime_wake::WakeSink;
use std::time::Duration;

pub fn egui_wake(context: Context) -> WakeSink {
    // PTY events are ready before the wake. A short nonzero delay requests
    // one egui paint. The root window owns the PTY across viewports.
    WakeSink::new(move || {
        context.request_repaint_after_for(Duration::from_millis(1), ViewportId::ROOT);
    })
}
