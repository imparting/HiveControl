use std::collections::BTreeSet;

use hive_protocol::{
    input::{InputEvent, MouseButton},
    SessionId,
};
use hive_session::gate::{DropReason, GateAction, InputGate, InputMode, InputPlan};
use uuid::Uuid;

fn sid(n: u128) -> SessionId {
    SessionId(Uuid::from_u128(n))
}

fn available(ids: &[SessionId]) -> BTreeSet<SessionId> {
    ids.iter().copied().collect()
}

fn key(scancode: u16, down: bool, repeat: bool) -> InputEvent {
    InputEvent::Key {
        scancode,
        down,
        repeat,
    }
}

#[test]
fn plan_change_releases_every_target_and_blocks_input_until_every_safe_ack() {
    let a = sid(1);
    let b = sid(2);
    let online = available(&[a, b]);
    let mut gate = InputGate::new();
    let plan = InputPlan::active(InputMode::FocusBroadcast, Some(a), available(&[a, b]));

    let actions = gate.set_plan(plan, &online).unwrap();
    assert_eq!(
        actions,
        vec![
            GateAction::Release {
                session: a,
                generation: 1
            },
            GateAction::Release {
                session: b,
                generation: 1
            },
        ]
    );
    assert!(gate.is_reconfiguring());
    assert_eq!(
        gate.input(InputEvent::MouseAbsolute { x: 1, y: 2 }),
        vec![GateAction::Drop {
            reason: DropReason::Reconfiguring
        }]
    );

    assert_eq!(gate.input_safe(a), vec![]);
    assert!(gate.is_reconfiguring());
    gate.input_safe(b);
    assert!(gate.is_ready());

    let event = InputEvent::MouseAbsolute {
        x: 0x8000,
        y: 0x4000,
    };
    assert_eq!(
        gate.input(event.clone()),
        vec![
            GateAction::Send {
                session: a,
                event: event.clone()
            },
            GateAction::Send { session: b, event },
        ]
    );
}

#[test]
fn held_keys_are_not_replayed_into_a_new_target_set() {
    let a = sid(1);
    let b = sid(2);
    let online = available(&[a, b]);
    let mut gate = InputGate::new();
    gate.set_plan(
        InputPlan::active(InputMode::FocusSingle, Some(a), available(&[a])),
        &online,
    )
    .unwrap();
    gate.input_safe(a);
    let down = key(0x1e, true, false);
    assert_eq!(
        gate.input(down.clone()),
        vec![GateAction::Send {
            session: a,
            event: down
        }]
    );

    gate.set_plan(
        InputPlan::active(InputMode::FocusSingle, Some(b), available(&[b])),
        &online,
    )
    .unwrap();
    let repeat = key(0x1e, true, true);
    assert_eq!(
        gate.input(repeat),
        vec![GateAction::Drop {
            reason: DropReason::Reconfiguring
        }]
    );
    gate.input_safe(a);
    gate.input_safe(b);
    assert!(
        gate.is_waiting_for_release(),
        "key from old target is still held"
    );

    let up = key(0x1e, false, false);
    assert_eq!(
        gate.input(up),
        vec![GateAction::Drop {
            reason: DropReason::WaitingForKeyRelease
        }]
    );
    assert!(gate.is_ready());
    let next = InputEvent::MouseAbsolute { x: 1, y: 1 };
    assert_eq!(
        gate.input(next.clone()),
        vec![GateAction::Send {
            session: b,
            event: next
        }]
    );
}

#[test]
fn untracked_autorepeat_is_consumed_until_its_release() {
    let a = sid(1);
    let online = available(&[a]);
    let mut gate = InputGate::new();
    gate.set_plan(
        InputPlan::active(InputMode::FocusSingle, Some(a), available(&[a])),
        &online,
    )
    .unwrap();
    gate.input_safe(a);

    let repeat = key(0x2a, true, true);
    assert_eq!(
        gate.input(repeat),
        vec![GateAction::Drop {
            reason: DropReason::WaitingForKeyRelease
        }]
    );
    assert!(!gate.is_ready());
    gate.input(key(0x2a, false, false));
    assert!(gate.is_ready());
}

#[test]
fn buttons_are_tracked_like_keys_and_release_all_clears_pressed_state() {
    let a = sid(1);
    let online = available(&[a]);
    let mut gate = InputGate::new();
    gate.set_plan(
        InputPlan::active(InputMode::FocusSingle, Some(a), available(&[a])),
        &online,
    )
    .unwrap();
    gate.input_safe(a);
    let button = InputEvent::MouseButton {
        button: MouseButton::Left,
        down: true,
        at_current: false,
        x: 10,
        y: 20,
    };
    gate.input(button);
    assert!(gate.is_ready());
    let release = InputEvent::ReleaseAll;
    assert_eq!(
        gate.input(release.clone()),
        vec![GateAction::Send {
            session: a,
            event: release
        }]
    );
    assert!(gate.is_ready());
}

#[test]
fn pause_releases_all_and_drops_input_until_a_new_safe_plan_is_armed() {
    let a = sid(1);
    let online = available(&[a]);
    let mut gate = InputGate::new();
    gate.set_plan(
        InputPlan::active(InputMode::FocusSingle, Some(a), available(&[a])),
        &online,
    )
    .unwrap();
    gate.input_safe(a);

    let actions = gate.set_plan(InputPlan::paused(), &online).unwrap();
    assert_eq!(
        actions,
        vec![GateAction::Release {
            session: a,
            generation: 2
        }]
    );
    gate.input_safe(a);
    assert!(gate.is_ready());
    assert_eq!(
        gate.input(key(0x1e, true, false)),
        vec![GateAction::Drop {
            reason: DropReason::NoTargets
        }]
    );
}

#[test]
fn unavailable_new_target_rejects_the_whole_plan_without_releasing_current_targets() {
    let a = sid(1);
    let b = sid(2);
    let online = available(&[a]);
    let mut gate = InputGate::new();
    gate.set_plan(
        InputPlan::active(InputMode::FocusSingle, Some(a), available(&[a])),
        &online,
    )
    .unwrap();
    gate.input_safe(a);

    let error = gate
        .set_plan(
            InputPlan::active(InputMode::FocusSingle, Some(b), available(&[b])),
            &online,
        )
        .unwrap_err();
    assert!(matches!(error, hive_session::gate::GateError::UnavailableTarget(id) if id == b));
    assert!(
        gate.is_ready(),
        "the previously armed target remains unchanged"
    );
}
