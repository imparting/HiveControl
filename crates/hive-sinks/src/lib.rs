//! Software, hardware, and simulated input sinks.

pub mod km04;
pub mod managed;
pub use managed::{ManagedSink, SinkControl};
#[cfg(windows)]
pub mod software;

use std::sync::{Arc, Mutex};

use hive_protocol::input::InputEvent;
use thiserror::Error;

pub use hive_protocol::sink::{SinkKind, SinkSelection, SinkStatus};

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SinkError {
    #[error("sink is unavailable")]
    Unavailable,
    #[error("sink backend failed: {0}")]
    Backend(String),
    #[error("unsupported input: {0}")]
    Unsupported(&'static str),
    #[error("sink router is faulted and requires a confirmed release")]
    RouteFaulted,
    #[error("failed to release all pressed inputs")]
    ReleaseFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyOutcome {
    Delivered,
    /// The sink does not implement this standard input on the current
    /// backend/firmware. The event was discarded without faulting the route.
    DroppedUnsupported,
    DroppedAfterFallback,
}

pub trait InputSink: Send + Sync {
    fn kind(&self) -> SinkKind;
    fn apply(&self, event: &InputEvent) -> Result<ApplyOutcome, SinkError>;
    fn release_all(&self) -> Result<(), SinkError>;
    /// The display mode changed; remap normalized input coordinates to the
    /// new geometry. Default no-op for sinks without absolute mapping.
    fn set_display_geometry(&self, _origin_x: i32, _origin_y: i32, _width: u32, _height: u32) {}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SinkSnapshot {
    pub kind: SinkKind,
    pub applied: Vec<InputEvent>,
    pub release_calls: usize,
    pub connected: bool,
}

struct RecordingState {
    applied: Vec<InputEvent>,
    release_calls: usize,
    connected: bool,
    fail_next_apply: Option<SinkError>,
    fail_next_release: Option<SinkError>,
}

pub struct RecordingSink {
    kind: SinkKind,
    state: Mutex<RecordingState>,
}

impl RecordingSink {
    pub fn new(kind: SinkKind) -> Self {
        Self {
            kind,
            state: Mutex::new(RecordingState {
                applied: Vec::new(),
                release_calls: 0,
                connected: true,
                fail_next_apply: None,
                fail_next_release: None,
            }),
        }
    }

    pub fn snapshot(&self) -> SinkSnapshot {
        let state = self.state.lock().unwrap();
        SinkSnapshot {
            kind: self.kind,
            applied: state.applied.clone(),
            release_calls: state.release_calls,
            connected: state.connected,
        }
    }

    pub fn fail_next_apply(&self, error: SinkError) {
        self.state.lock().unwrap().fail_next_apply = Some(error);
    }

    pub fn fail_next_release(&self, error: SinkError) {
        self.state.lock().unwrap().fail_next_release = Some(error);
    }

    pub fn set_connected(&self, connected: bool) {
        let mut state = self.state.lock().unwrap();
        state.connected = connected;
    }
}

impl InputSink for RecordingSink {
    fn kind(&self) -> SinkKind {
        self.kind
    }

    fn apply(&self, event: &InputEvent) -> Result<ApplyOutcome, SinkError> {
        let mut state = self.state.lock().unwrap();
        if let Some(error) = state.fail_next_apply.take() {
            return Err(error);
        }
        if !state.connected {
            return Err(SinkError::Unavailable);
        }
        state.applied.push(event.clone());
        Ok(ApplyOutcome::Delivered)
    }

    fn release_all(&self) -> Result<(), SinkError> {
        let mut state = self.state.lock().unwrap();
        if let Some(error) = state.fail_next_release.take() {
            return Err(error);
        }
        if !state.connected {
            return Err(SinkError::Unavailable);
        }
        state.release_calls += 1;
        Ok(())
    }
}

struct RouterState {
    primary: Arc<dyn InputSink>,
    fallback: Option<Arc<dyn InputSink>>,
    using_fallback: bool,
    allow_fallback: bool,
    faulted: bool,
    error_count: u64,
}

pub struct SinkRouter {
    state: Mutex<RouterState>,
}

impl SinkRouter {
    pub fn new(
        primary: Arc<dyn InputSink>,
        fallback: Option<Arc<dyn InputSink>>,
        allow_fallback: bool,
    ) -> Self {
        Self {
            state: Mutex::new(RouterState {
                primary,
                fallback,
                using_fallback: false,
                allow_fallback,
                faulted: false,
                error_count: 0,
            }),
        }
    }

    pub fn set_allow_fallback(&self, allow: bool) {
        self.state.lock().unwrap().allow_fallback = allow;
    }

    pub fn switch_primary(&self, new_primary: Arc<dyn InputSink>) -> Result<(), SinkError> {
        let mut state = self.state.lock().unwrap();
        let current = active_sink(&state);
        if let Err(error) = current.release_all() {
            state.faulted = true;
            state.error_count = state.error_count.saturating_add(1);
            return Err(error);
        }
        state.primary = new_primary;
        state.using_fallback = false;
        state.faulted = false;
        Ok(())
    }

    pub fn active_kind(&self) -> SinkKind {
        let state = self.state.lock().unwrap();
        active_sink(&state).kind()
    }

    pub fn error_count(&self) -> u64 {
        self.state.lock().unwrap().error_count
    }
}

fn active_sink(state: &RouterState) -> Arc<dyn InputSink> {
    if state.using_fallback {
        state
            .fallback
            .as_ref()
            .expect("using_fallback is only set when a fallback exists")
            .clone()
    } else {
        state.primary.clone()
    }
}

impl InputSink for SinkRouter {
    fn kind(&self) -> SinkKind {
        self.active_kind()
    }

    fn apply(&self, event: &InputEvent) -> Result<ApplyOutcome, SinkError> {
        let mut state = self.state.lock().unwrap();
        if state.faulted {
            return Err(SinkError::RouteFaulted);
        }
        let current = active_sink(&state);
        match current.apply(event) {
            Ok(outcome) => Ok(outcome),
            // A capability gap (for example KM04's missing horizontal wheel
            // or an unmapped scancode) is not a failed route. Keep the active
            // sink alive so later supported events continue to work.
            Err(SinkError::Unsupported(_)) => Ok(ApplyOutcome::DroppedUnsupported),
            Err(error) => {
                state.error_count = state.error_count.saturating_add(1);
                if current.release_all().is_err() {
                    state.faulted = true;
                    return Err(SinkError::ReleaseFailed);
                }

                if !state.using_fallback && state.allow_fallback {
                    let fallback = state.fallback.clone();
                    if let Some(fallback) = fallback {
                        if fallback.release_all().is_ok() {
                            state.using_fallback = true;
                            return Ok(ApplyOutcome::DroppedAfterFallback);
                        }
                        state.faulted = true;
                        return Err(SinkError::ReleaseFailed);
                    }
                }

                state.faulted = true;
                Err(error)
            }
        }
    }

    fn release_all(&self) -> Result<(), SinkError> {
        let mut state = self.state.lock().unwrap();
        let current = active_sink(&state);
        match current.release_all() {
            Ok(()) => {
                state.faulted = false;
                Ok(())
            }
            Err(error) => {
                state.faulted = true;
                Err(error)
            }
        }
    }
}
