use std::sync::Arc;

use hive_protocol::input::{InputEvent, MouseButton};
use hive_sinks::km04::{
    DisplayGeometry, FakeKm04Backend, Km04Command, Km04Key, Km04MouseButton, Km04Sink,
    Km04Translator, MotionCoalescer,
};
use hive_sinks::{
    ApplyOutcome, InputSink, ManagedSink, RecordingSink, SinkControl, SinkError, SinkKind,
    SinkRouter, SinkSelection, SinkSnapshot,
};

fn mouse_move(x: u16, y: u16) -> InputEvent {
    InputEvent::MouseAbsolute { x, y }
}

#[test]
fn recording_sink_captures_events_and_release_calls() {
    let sink = RecordingSink::new(SinkKind::Software);
    sink.apply(&mouse_move(1, 2)).unwrap();
    sink.release_all().unwrap();
    assert_eq!(
        sink.snapshot(),
        SinkSnapshot {
            kind: SinkKind::Software,
            applied: vec![mouse_move(1, 2)],
            release_calls: 1,
            connected: true,
        }
    );
}

#[test]
fn router_switches_only_after_the_old_sink_releases_everything() {
    let software = Arc::new(RecordingSink::new(SinkKind::Software));
    let km04 = Arc::new(RecordingSink::new(SinkKind::Km04));
    let router = SinkRouter::new(software.clone(), None, false);

    router.switch_primary(km04.clone()).unwrap();
    assert_eq!(software.snapshot().release_calls, 1);
    router.apply(&mouse_move(3, 4)).unwrap();
    assert!(software.snapshot().applied.is_empty());
    assert_eq!(km04.snapshot().applied, vec![mouse_move(3, 4)]);
}

#[test]
fn failed_release_aborts_sink_switch_and_blocks_further_input() {
    let software = Arc::new(RecordingSink::new(SinkKind::Software));
    software.fail_next_release(SinkError::Backend("release failed".into()));
    let km04 = Arc::new(RecordingSink::new(SinkKind::Km04));
    let router = SinkRouter::new(software.clone(), None, false);

    assert!(router.switch_primary(km04).is_err());
    assert_eq!(router.active_kind(), SinkKind::Software);
    assert!(router.apply(&mouse_move(1, 1)).is_err());
    assert!(software.snapshot().applied.is_empty());
}

#[test]
fn hardware_failure_drops_the_failing_event_and_switches_only_when_fallback_is_allowed() {
    let hardware = Arc::new(RecordingSink::new(SinkKind::Km04));
    let software = Arc::new(RecordingSink::new(SinkKind::Software));
    hardware.fail_next_apply(SinkError::Backend("sdk failed".into()));
    let router = SinkRouter::new(hardware.clone(), Some(software.clone()), true);

    assert_eq!(
        router.apply(&mouse_move(9, 9)).unwrap(),
        ApplyOutcome::DroppedAfterFallback
    );
    assert!(hardware.snapshot().applied.is_empty());
    assert!(
        software.snapshot().applied.is_empty(),
        "failing event must not be replayed"
    );
    assert_eq!(router.active_kind(), SinkKind::Software);
    assert_eq!(router.error_count(), 1);

    assert_eq!(
        router.apply(&mouse_move(10, 10)).unwrap(),
        ApplyOutcome::Delivered
    );
    assert_eq!(software.snapshot().applied, vec![mouse_move(10, 10)]);
}

#[test]
fn hardware_failure_without_fallback_enters_faulted_state() {
    let hardware = Arc::new(RecordingSink::new(SinkKind::Km04));
    let software = Arc::new(RecordingSink::new(SinkKind::Software));
    hardware.fail_next_apply(SinkError::Backend("sdk failed".into()));
    let router = SinkRouter::new(hardware.clone(), Some(software), false);

    assert!(router.apply(&mouse_move(9, 9)).is_err());
    assert!(router.apply(&mouse_move(10, 10)).is_err());
    assert_eq!(hardware.snapshot().applied.len(), 0);
    assert_eq!(
        router.error_count(),
        1,
        "blocked input is not counted as another hardware call"
    );
}

#[test]
fn km04_translator_maps_keys_mouse_buttons_and_absolute_coordinates() {
    let mut translator = Km04Translator::new(DisplayGeometry {
        width: 1921,
        height: 1081,
    });

    assert_eq!(translator.key(0x1e).unwrap(), Km04Key::Name("a"));
    assert_eq!(translator.key(0x10).unwrap(), Km04Key::Name("q"));
    assert_eq!(translator.key(0x32).unwrap(), Km04Key::Name("m"));
    assert_eq!(translator.key(0xe04b).unwrap(), Km04Key::Name("Left"));
    assert_eq!(translator.key(0x36).unwrap(), Km04Key::Name("RShift"));
    assert_eq!(translator.key(0xe01d).unwrap(), Km04Key::Name("RCtrl"));
    assert_eq!(translator.key(0xe038).unwrap(), Km04Key::Name("RAlt"));
    assert!(translator.key(0xff00).is_none());

    let absolute = translator.translate(&mouse_move(u16::MAX, 0)).unwrap();
    assert_eq!(absolute, vec![Km04Command::StepToward(1920, 0)]);

    let button = translator
        .translate(&InputEvent::MouseButton {
            button: MouseButton::X2,
            down: true,
            at_current: false,
            x: 0x8000,
            y: 0x4000,
        })
        .unwrap();
    assert_eq!(
        button[1],
        Km04Command::MouseButton {
            button: Km04MouseButton::X2,
            down: true
        }
    );
    assert!(matches!(button[0], Km04Command::SetAbsolutePosition(_, _)));

    let current_button = translator
        .translate(&InputEvent::MouseButton {
            button: MouseButton::Left,
            down: false,
            at_current: true,
            x: 0x8000,
            y: 0x4000,
        })
        .unwrap();
    assert_eq!(
        current_button,
        vec![Km04Command::MouseButton {
            button: Km04MouseButton::Left,
            down: false
        }]
    );
}

#[test]
fn relative_mouse_motion_is_split_without_losing_any_delta() {
    let mut translator = Km04Translator::new(DisplayGeometry {
        width: 1920,
        height: 1080,
    });
    let commands = translator
        .translate(&InputEvent::MouseRelative { dx: 300, dy: -200 })
        .unwrap();
    assert_eq!(
        commands,
        vec![
            Km04Command::MoveRelative { dx: 127, dy: -127 },
            Km04Command::MoveRelative { dx: 127, dy: -73 },
            Km04Command::MoveRelative { dx: 46, dy: 0 },
        ]
    );
}

#[test]
fn vertical_scroll_preserves_partial_notches_and_horizontal_scroll_is_explicitly_unsupported() {
    let mut translator = Km04Translator::new(DisplayGeometry {
        width: 1920,
        height: 1080,
    });
    assert_eq!(
        translator
            .translate(&InputEvent::Scroll { dx: 0, dy: 60 })
            .unwrap(),
        vec![]
    );
    assert_eq!(
        translator
            .translate(&InputEvent::Scroll { dx: 0, dy: 60 })
            .unwrap(),
        vec![Km04Command::Wheel(1)]
    );
    assert_eq!(
        translator
            .translate(&InputEvent::Scroll { dx: 120, dy: 0 })
            .unwrap_err(),
        SinkError::Unsupported("horizontal wheel")
    );
}

#[test]
fn km04_sink_releases_all_inputs_when_a_backend_call_fails() {
    let backend = FakeKm04Backend::new();
    let records = backend.records();
    backend.fail_next(Km04Command::Key {
        key: Km04Key::Name("a"),
        down: true,
    });
    let sink = Km04Sink::new(
        backend,
        DisplayGeometry {
            width: 1920,
            height: 1080,
        },
    );

    assert!(sink
        .apply(&InputEvent::Key {
            scancode: 0x1e,
            down: true,
            repeat: false
        })
        .is_err());
    assert_eq!(sink.error_count(), 1);
    let seen = records.lock().unwrap();
    assert!(seen.iter().any(|entry| entry == "release_all_key"));
    assert!(seen.iter().any(|entry| entry == "release_all_mouse"));
}

#[test]
fn managed_sink_drops_unsupported_events_without_faulting_or_switching() {
    let hardware = Arc::new(RecordingSink::new(SinkKind::Km04));
    let software = Arc::new(RecordingSink::new(SinkKind::Software));
    hardware.fail_next_apply(SinkError::Unsupported("horizontal wheel"));
    let managed = ManagedSink::new(software.clone(), Some(hardware.clone()));
    managed
        .switch(SinkSelection::Km04WithSoftwareFallback)
        .unwrap();
    let releases_after_switch = hardware.snapshot().release_calls;

    assert_eq!(
        managed
            .apply(&InputEvent::Scroll { dx: 120, dy: 0 })
            .unwrap(),
        ApplyOutcome::DroppedUnsupported
    );
    let status = managed.status();
    assert!(!status.faulted);
    assert!(!status.fallback_active);
    assert_eq!(status.active, Some(SinkKind::Km04));
    assert_eq!(status.error_count, 0);
    assert_eq!(hardware.snapshot().release_calls, releases_after_switch);
    assert!(software.snapshot().applied.is_empty());

    assert_eq!(
        managed.apply(&mouse_move(7, 8)).unwrap(),
        ApplyOutcome::Delivered
    );
    assert_eq!(hardware.snapshot().applied, vec![mouse_move(7, 8)]);
}

#[test]
fn km04_sink_ignores_capability_gaps_and_keeps_supported_input_alive() {
    let hardware = Arc::new(Km04Sink::new(
        FakeKm04Backend::new(),
        DisplayGeometry {
            width: 1920,
            height: 1080,
        },
    ));
    let software = Arc::new(RecordingSink::new(SinkKind::Software));
    let managed = ManagedSink::new(software.clone(), Some(hardware.clone()));

    assert_eq!(
        managed
            .apply(&InputEvent::Scroll { dx: 120, dy: 0 })
            .unwrap(),
        ApplyOutcome::DroppedUnsupported
    );
    assert_eq!(
        managed
            .apply(&InputEvent::Key {
                scancode: 0xff00,
                down: true,
                repeat: false,
            })
            .unwrap(),
        ApplyOutcome::DroppedUnsupported
    );
    assert_eq!(
        managed
            .apply(&InputEvent::Key {
                scancode: 0x1e,
                down: true,
                repeat: false,
            })
            .unwrap(),
        ApplyOutcome::Delivered
    );
    assert_eq!(
        managed
            .apply(&InputEvent::Scroll { dx: 0, dy: 120 })
            .unwrap(),
        ApplyOutcome::Delivered
    );

    let status = managed.status();
    assert!(!status.faulted);
    assert_eq!(status.active, Some(SinkKind::Km04));
    assert_eq!(status.error_count, 0);
    assert_eq!(hardware.error_count(), 0);
    assert!(software.snapshot().applied.is_empty());
}

#[test]
fn managed_sink_software_selection_routes_every_standard_input_to_software() {
    let hardware = Arc::new(RecordingSink::new(SinkKind::Km04));
    let software = Arc::new(RecordingSink::new(SinkKind::Software));
    let managed = ManagedSink::new(software.clone(), Some(hardware.clone()));
    managed.switch(SinkSelection::Software).unwrap();

    let events = vec![
        mouse_move(100, 200),
        InputEvent::MouseRelative { dx: 20, dy: -10 },
        InputEvent::MouseButton {
            button: MouseButton::Left,
            down: true,
            at_current: false,
            x: 100,
            y: 200,
        },
        InputEvent::MouseButton {
            button: MouseButton::Left,
            down: false,
            at_current: false,
            x: 100,
            y: 200,
        },
        InputEvent::MouseButton {
            button: MouseButton::Right,
            down: true,
            at_current: true,
            x: 0,
            y: 0,
        },
        InputEvent::MouseButton {
            button: MouseButton::Middle,
            down: true,
            at_current: true,
            x: 0,
            y: 0,
        },
        InputEvent::MouseButton {
            button: MouseButton::X1,
            down: true,
            at_current: true,
            x: 0,
            y: 0,
        },
        InputEvent::MouseButton {
            button: MouseButton::X2,
            down: true,
            at_current: true,
            x: 0,
            y: 0,
        },
        InputEvent::Scroll { dx: 120, dy: -120 },
        InputEvent::Key {
            scancode: 0x1e,
            down: true,
            repeat: false,
        },
        InputEvent::ReleaseAll,
    ];
    for event in &events {
        assert_eq!(managed.apply(event).unwrap(), ApplyOutcome::Delivered);
    }

    let status = managed.status();
    assert_eq!(status.active, Some(SinkKind::Software));
    assert_eq!(status.error_count, 0);
    assert_eq!(software.snapshot().applied, events);
    assert!(hardware.snapshot().applied.is_empty());
}

#[test]
fn managed_sink_defaults_to_detected_hardware_without_implicit_fallback() {
    let hardware = Arc::new(RecordingSink::new(SinkKind::Km04));
    let software = Arc::new(RecordingSink::new(SinkKind::Software));
    let managed = ManagedSink::new(software, Some(hardware.clone()));

    let status = managed.status();
    assert_eq!(status.desired, SinkSelection::Km04);
    assert_eq!(status.active, Some(SinkKind::Km04));
    assert!(status.hardware_present);
    assert!(!status.fallback_active);
    managed.apply(&mouse_move(4, 5)).unwrap();
    assert_eq!(hardware.snapshot().applied, vec![mouse_move(4, 5)]);
}
#[test]
fn managed_sink_switches_after_release_and_reports_missing_hardware() {
    let software = Arc::new(RecordingSink::new(SinkKind::Software));
    let hardware = Arc::new(RecordingSink::new(SinkKind::Km04));
    let managed = ManagedSink::new(software.clone(), Some(hardware.clone()));
    managed.switch(SinkSelection::Software).unwrap();

    let status = managed.switch(SinkSelection::Km04).unwrap();
    assert_eq!(status.active, Some(SinkKind::Km04));
    assert_eq!(software.snapshot().release_calls, 1);
    managed.apply(&mouse_move(1, 1)).unwrap();
    assert_eq!(hardware.snapshot().applied, vec![mouse_move(1, 1)]);

    let missing = ManagedSink::new(Arc::new(RecordingSink::new(SinkKind::Software)), None);
    let status = missing.switch(SinkSelection::Km04).unwrap();
    assert_eq!(status.active, None);
    assert!(!status.hardware_present);
    assert_eq!(
        missing.apply(&mouse_move(2, 2)),
        Err(SinkError::Unavailable)
    );
}

#[test]
fn managed_sink_fallback_drops_the_failing_event_and_uses_software_next() {
    let hardware = Arc::new(RecordingSink::new(SinkKind::Km04));
    let software = Arc::new(RecordingSink::new(SinkKind::Software));
    hardware.fail_next_apply(SinkError::Backend("hardware failed".into()));
    let managed = ManagedSink::new(software.clone(), Some(hardware.clone()));
    managed
        .switch(SinkSelection::Km04WithSoftwareFallback)
        .unwrap();

    assert_eq!(
        managed.apply(&mouse_move(9, 9)).unwrap(),
        ApplyOutcome::DroppedAfterFallback
    );
    assert!(software.snapshot().applied.is_empty());
    assert!(managed.status().fallback_active);
    assert_eq!(managed.status().error_count, 1);
    assert_eq!(
        managed.apply(&mouse_move(10, 10)).unwrap(),
        ApplyOutcome::Delivered
    );
    assert_eq!(software.snapshot().applied, vec![mouse_move(10, 10)]);
}

#[test]
fn managed_sink_refuses_to_switch_when_the_old_sink_cannot_release() {
    let software = Arc::new(RecordingSink::new(SinkKind::Software));
    let hardware = Arc::new(RecordingSink::new(SinkKind::Km04));
    let managed = ManagedSink::new(software.clone(), Some(hardware));
    managed.switch(SinkSelection::Software).unwrap();
    software.fail_next_release(SinkError::Backend("release failed".into()));
    assert!(managed.switch(SinkSelection::Km04).is_err());
    assert_eq!(managed.status().desired, SinkSelection::Software);
    assert_eq!(managed.status().active, Some(SinkKind::Software));
    assert!(managed.status().faulted);
}

#[test]
fn km04_motion_coalescer_keeps_latest_absolute_and_sums_relative_motion() {
    let mut coalescer = MotionCoalescer::default();
    coalescer.push(InputEvent::MouseAbsolute { x: 1, y: 2 });
    coalescer.push(InputEvent::MouseAbsolute { x: 30, y: 40 });
    assert_eq!(
        coalescer.take(),
        Some(InputEvent::MouseAbsolute { x: 30, y: 40 })
    );

    coalescer.push(InputEvent::MouseRelative { dx: 10, dy: -5 });
    coalescer.push(InputEvent::MouseRelative { dx: 20, dy: 8 });
    assert_eq!(
        coalescer.take(),
        Some(InputEvent::MouseRelative { dx: 30, dy: 3 })
    );
    assert_eq!(coalescer.take(), None);
}
