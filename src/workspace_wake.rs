//! Wake the Workspace poll on Linux catalog hints and typed replies.
use jterm_core::{
    agent_task::AgentRuntimeManager,
    agent_workspace::{watch_native_catalog_hint, NativeCatalogWatch},
    runtime_wake::WakeSink,
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

pub(crate) struct WorkspaceWake {
    pending_catalog: Arc<AtomicBool>,
    ready: Arc<AtomicBool>,
    wake_for_refresh: Arc<AtomicBool>,
    trace: bool,
    _watch: Option<NativeCatalogWatch>,
}

impl WorkspaceWake {
    pub(crate) fn attach(runtime: &AgentRuntimeManager, ui: WakeSink) -> Option<Self> {
        if !runtime.needs_host_poll() {
            return None;
        }
        let pending_catalog = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(AtomicBool::new(false));
        let pending = Arc::clone(&ready);
        let notify = WakeSink::new(move || {
            if !pending.swap(true, Ordering::AcqRel) {
                ui.wake();
            }
        });
        let trace = std::env::var_os("EVA_COMPANION_NATIVE_TRACE").as_deref() == Some("1".as_ref());
        // Wake the first real catalog query and explicitly invalidated
        // refreshes. Periodic unchanged replies keep existing cheap logic.
        let wake_for_refresh = Arc::new(AtomicBool::new(true));
        let reply_interest = wake_for_refresh.clone();
        let reply_ui = notify.clone();
        runtime.set_hosted_reply_wake(WakeSink::new(move || {
            if reply_interest.load(Ordering::Acquire) {
                if trace {
                    trace_stage("typed_reply_ready");
                }
                reply_ui.wake();
            }
        }));
        let dirty = pending_catalog.clone();
        let watch = watch_native_catalog_hint(WakeSink::new(move || {
            if !dirty.swap(true, Ordering::AcqRel) {
                if trace {
                    trace_stage("catalog_marker_ready");
                }
                notify.wake();
            }
        }));
        if let Err(error) = &watch {
            log::debug!("Workspace native catalog wake unavailable: {error}");
        }
        Some(Self {
            pending_catalog,
            ready,
            wake_for_refresh,
            trace,
            _watch: watch.ok(),
        })
    }

    pub(crate) fn ready_before_render(&self) -> bool {
        let ready = self.ready.load(Ordering::Acquire);
        if ready && self.trace {
            trace_stage("ready_at_render_boundary");
        }
        ready
    }

    pub(crate) fn begin_poll(&self) -> bool {
        if self.ready.swap(false, Ordering::AcqRel) && self.trace {
            trace_stage("ui_drain_begin");
        }
        let changed = self.pending_catalog.swap(false, Ordering::AcqRel);
        if changed {
            self.wake_for_refresh.store(true, Ordering::Release);
        }
        changed
    }

    pub(crate) fn finish_poll(&self, refresh_pending: bool) {
        if !refresh_pending {
            self.wake_for_refresh.store(false, Ordering::Release);
        }
    }
}

fn trace_stage(stage: &'static str) {
    if let Some(now) = monotonic_ns() {
        log::info!(target: "eva_workspace_latency", "workspace phase={stage} monotonic_ns={now}");
    }
}

fn monotonic_ns() -> Option<u64> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) } != 0 {
        return None;
    }
    u64::try_from(time.tv_sec)
        .ok()?
        .checked_mul(1_000_000_000)?
        .checked_add(u64::try_from(time.tv_nsec).ok()?)
}
