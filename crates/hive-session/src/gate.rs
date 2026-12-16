use std::collections::BTreeSet;

use hive_protocol::{
    input::{InputEvent, MouseButton},
    SessionId,
};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputMode {
    FocusSingle,
    FocusBroadcast,
    GlobalBroadcast,
    Targeted,
    Paused,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputPlan {
    pub mode: InputMode,
    pub focused: Option<SessionId>,
    pub targets: BTreeSet<SessionId>,
}

impl InputPlan {
    pub fn active(
        mode: InputMode,
        focused: Option<SessionId>,
        targets: BTreeSet<SessionId>,
    ) -> Self {
        Self {
            mode,
            focused,
            targets,
        }
    }

    pub fn paused() -> Self {
        Self {
            mode: InputMode::Paused,
            focused: None,
            targets: BTreeSet::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum GateError {
    #[error("input target is not connected: {0:?}")]
    UnavailableTarget(SessionId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropReason {
    Reconfiguring,
    WaitingForKeyRelease,
    NoTargets,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateAction {
    Release {
        session: SessionId,
        generation: u64,
    },
    Send {
        session: SessionId,
        event: InputEvent,
    },
    Drop {
        reason: DropReason,
    },
}

pub struct InputGate {
    plan: InputPlan,
    armed_targets: BTreeSet<SessionId>,
    waiting_safe: BTreeSet<SessionId>,
    generation: u64,
    held_keys: BTreeSet<u16>,
    held_buttons: BTreeSet<MouseButton>,
    disarmed_until_clear: bool,
}

impl InputGate {
    pub fn new() -> Self {
        Self {
            plan: InputPlan::paused(),
            armed_targets: BTreeSet::new(),
            waiting_safe: BTreeSet::new(),
            generation: 0,
            held_keys: BTreeSet::new(),
            held_buttons: BTreeSet::new(),
            disarmed_until_clear: false,
        }
    }

    pub fn set_plan(
        &mut self,
        plan: InputPlan,
        available: &BTreeSet<SessionId>,
    ) -> Result<Vec<GateAction>, GateError> {
        if let Some(unavailable) = plan
            .targets
            .iter()
            .find(|target| !available.contains(target))
        {
            return Err(GateError::UnavailableTarget(*unavailable));
        }

        let mut affected = self.plan.targets.clone();
        affected.extend(plan.targets.iter().copied());
        affected.retain(|session| available.contains(session));

        self.generation += 1;
        self.waiting_safe = affected.clone();
        self.armed_targets = plan.targets.clone();
        self.plan = plan;
        self.disarmed_until_clear = !self.have_no_held_inputs();

        Ok(self
            .waiting_safe
            .iter()
            .copied()
            .map(|session| GateAction::Release {
                session,
                generation: self.generation,
            })
            .collect())
    }

    pub fn input_safe(&mut self, session: SessionId) -> Vec<GateAction> {
        self.waiting_safe.remove(&session);
        Vec::new()
    }

    pub fn input(&mut self, event: InputEvent) -> Vec<GateAction> {
        let was_reconfiguring = !self.waiting_safe.is_empty();
        let was_disarmed = self.disarmed_until_clear;
        let unknown_repeat = self.update_pressed_state(&event);

        if was_reconfiguring {
            return vec![GateAction::Drop {
                reason: DropReason::Reconfiguring,
            }];
        }

        if unknown_repeat {
            self.disarmed_until_clear = true;
            return vec![GateAction::Drop {
                reason: DropReason::WaitingForKeyRelease,
            }];
        }

        if was_disarmed || self.disarmed_until_clear {
            if matches!(event, InputEvent::ReleaseAll) {
                self.disarmed_until_clear = false;
            } else {
                if self.have_no_held_inputs() {
                    self.disarmed_until_clear = false;
                }
                return vec![GateAction::Drop {
                    reason: DropReason::WaitingForKeyRelease,
                }];
            }
        }

        if self.armed_targets.is_empty() {
            return vec![GateAction::Drop {
                reason: DropReason::NoTargets,
            }];
        }

        self.armed_targets
            .iter()
            .copied()
            .map(|session| GateAction::Send {
                session,
                event: event.clone(),
            })
            .collect()
    }

    pub fn is_reconfiguring(&self) -> bool {
        !self.waiting_safe.is_empty()
    }

    pub fn is_waiting_for_release(&self) -> bool {
        !self.waiting_safe.is_empty() || self.disarmed_until_clear
    }

    pub fn is_ready(&self) -> bool {
        self.waiting_safe.is_empty() && !self.disarmed_until_clear
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn plan(&self) -> &InputPlan {
        &self.plan
    }

    fn have_no_held_inputs(&self) -> bool {
        self.held_keys.is_empty() && self.held_buttons.is_empty()
    }

    fn update_pressed_state(&mut self, event: &InputEvent) -> bool {
        match event {
            InputEvent::Key {
                scancode,
                down: true,
                repeat,
            } => {
                if *repeat && !self.held_keys.contains(scancode) {
                    self.held_keys.insert(*scancode);
                    return true;
                }
                self.held_keys.insert(*scancode);
            }
            InputEvent::Key {
                scancode,
                down: false,
                ..
            } => {
                self.held_keys.remove(scancode);
            }
            InputEvent::MouseButton {
                button, down: true, ..
            } => {
                self.held_buttons.insert(*button);
            }
            InputEvent::MouseButton {
                button,
                down: false,
                ..
            } => {
                self.held_buttons.remove(button);
            }
            InputEvent::ReleaseAll => {
                self.held_keys.clear();
                self.held_buttons.clear();
            }
            InputEvent::Scroll { .. }
            | InputEvent::MouseAbsolute { .. }
            | InputEvent::MouseRelative { .. } => {}
        }
        false
    }
}

impl Default for InputGate {
    fn default() -> Self {
        Self::new()
    }
}
