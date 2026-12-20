use std::sync::{Arc, Mutex};

use hive_protocol::sink::{SinkKind, SinkSelection, SinkStatus};

use crate::{ApplyOutcome, InputSink, SinkError};

pub trait SinkControl: Send + Sync {
    fn switch(&self, selection: SinkSelection) -> Result<SinkStatus, SinkError>;
    fn status(&self) -> SinkStatus;
}

struct ManagedState {
    software: Arc<dyn InputSink>,
    hardware: Option<Arc<dyn InputSink>>,
    desired: SinkSelection,
    active: Option<SinkKind>,
    fallback_active: bool,
    faulted: bool,
    error_count: u64,
}

pub struct ManagedSink {
    state: Mutex<ManagedState>,
}

impl ManagedSink {
    pub fn new(software: Arc<dyn InputSink>, hardware: Option<Arc<dyn InputSink>>) -> Self {
        // Hardware is the safe default when the Agent detects a real KM04. The
        // host can still explicitly switch to software or opt into fallback.
        let (desired, active) = if hardware.is_some() {
            (SinkSelection::Km04, Some(SinkKind::Km04))
        } else {
            (SinkSelection::Software, Some(SinkKind::Software))
        };
        Self {
            state: Mutex::new(ManagedState {
                software,
                hardware,
                desired,
                active,
                fallback_active: false,
                faulted: false,
                error_count: 0,
            }),
        }
    }

    fn active_sink(state: &ManagedState) -> Option<Arc<dyn InputSink>> {
        match state.active {
            Some(SinkKind::Software) => Some(state.software.clone()),
            Some(SinkKind::Km04) => state.hardware.clone(),
            None => None,
        }
    }

    /// Pushes a new display geometry into both child sinks so normalized
    /// coordinates keep mapping to the same physical pixels after a
    /// resolution change (the previously inactive sink included: it may
    /// become active later).
    pub fn set_display_geometry(&self, origin_x: i32, origin_y: i32, width: u32, height: u32) {
        let state = self.state.lock().unwrap();
        state
            .software
            .set_display_geometry(origin_x, origin_y, width, height);
        if let Some(hardware) = &state.hardware {
            hardware.set_display_geometry(origin_x, origin_y, width, height);
        }
    }

    fn snapshot(state: &ManagedState) -> SinkStatus {
        SinkStatus {
            desired: state.desired,
            active: state.active,
            hardware_present: state.hardware.is_some(),
            fallback_active: state.fallback_active,
            faulted: state.faulted,
            error_count: state.error_count,
        }
    }
}

impl SinkControl for ManagedSink {
    fn switch(&self, selection: SinkSelection) -> Result<SinkStatus, SinkError> {
        let mut state = self.state.lock().unwrap();
        if state.desired == selection && state.active.is_some() && !state.faulted {
            return Ok(Self::snapshot(&state));
        }
        if let Some(current) = Self::active_sink(&state) {
            if let Err(error) = current.release_all() {
                state.faulted = true;
                state.error_count = state.error_count.saturating_add(1);
                return Err(error);
            }
        }

        state.desired = selection;
        state.faulted = false;
        state.fallback_active = false;
        state.active = match selection {
            SinkSelection::Software => Some(SinkKind::Software),
            SinkSelection::Km04 => state.hardware.as_ref().map(|_| SinkKind::Km04),
            SinkSelection::Km04WithSoftwareFallback => {
                if state.hardware.is_some() {
                    Some(SinkKind::Km04)
                } else {
                    state.fallback_active = true;
                    Some(SinkKind::Software)
                }
            }
        };
        Ok(Self::snapshot(&state))
    }

    fn status(&self) -> SinkStatus {
        let state = self.state.lock().unwrap();
        Self::snapshot(&state)
    }
}

impl InputSink for ManagedSink {
    fn kind(&self) -> SinkKind {
        let state = self.state.lock().unwrap();
        state.active.unwrap_or_else(|| state.desired.primary_kind())
    }

    fn apply(&self, event: &hive_protocol::input::InputEvent) -> Result<ApplyOutcome, SinkError> {
        let mut state = self.state.lock().unwrap();
        if state.faulted {
            return Err(SinkError::RouteFaulted);
        }
        let Some(active) = Self::active_sink(&state) else {
            return Err(SinkError::Unavailable);
        };
        match active.apply(event) {
            Ok(outcome) => Ok(outcome),
            // Unsupported is a deterministic capability boundary (for example
            // KM04 has no horizontal wheel), not a hardware fault. Dropping
            // the event keeps the selected route usable for all supported
            // input instead of locking the session in RouteFaulted.
            Err(SinkError::Unsupported(_)) => Ok(ApplyOutcome::DroppedUnsupported),
            Err(error) => {
                state.error_count = state.error_count.saturating_add(1);
                if active.release_all().is_err() {
                    state.faulted = true;
                    return Err(SinkError::ReleaseFailed);
                }
                if state.active == Some(SinkKind::Km04) && state.desired.allows_fallback() {
                    if state.software.release_all().is_ok() {
                        state.active = Some(SinkKind::Software);
                        state.fallback_active = true;
                        return Ok(ApplyOutcome::DroppedAfterFallback);
                    }
                    state.faulted = true;
                    return Err(SinkError::ReleaseFailed);
                }
                state.faulted = true;
                Err(error)
            }
        }
    }

    fn release_all(&self) -> Result<(), SinkError> {
        let mut state = self.state.lock().unwrap();
        let result = if let Some(active) = Self::active_sink(&state) {
            active.release_all()
        } else {
            Ok(())
        };
        match result {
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
