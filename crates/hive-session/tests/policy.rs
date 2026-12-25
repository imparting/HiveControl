use std::collections::BTreeSet;

use hive_protocol::video::{DisplayMode, VideoProfile};
use hive_protocol::{AgentId, SessionId};
use hive_session::gate::InputMode;
use hive_session::policy::{HostPolicy, Layout, PolicyError, TargetSelector};

fn session(n: u128) -> SessionId {
    SessionId(uuid::Uuid::from_u128(n))
}

fn agent(n: u128) -> AgentId {
    AgentId(uuid::Uuid::from_u128(10_000 + n))
}

fn display(w: u16, h: u16) -> DisplayMode {
    DisplayMode {
        display_id: 1,
        width: w,
        height: h,
        refresh_hz: 60,
        primary: true,
    }
}

fn add(policy: &mut HostPolicy, n: u128) {
    policy
        .add_session(session(n), agent(n), format!("PC-{n}"), display(1920, 1080))
        .unwrap();
}

#[test]
fn layout_capacity_is_enforced_and_shrinking_keeps_session_order() {
    let mut policy = HostPolicy::new();
    for n in 1..=9 {
        add(&mut policy, n);
    }
    assert_eq!(policy.layout(), Layout::Nine);
    assert_eq!(policy.ordered_sessions().len(), 9);
    assert_eq!(
        policy.set_layout(Layout::Four),
        Err(PolicyError::TooManySessions {
            layout: Layout::Four,
            count: 9,
            capacity: 4
        })
    );
    assert_eq!(policy.layout(), Layout::Nine);

    for n in 5..=9 {
        policy.remove_session(session(n)).unwrap();
    }
    policy.set_layout(Layout::Four).unwrap();
    assert_eq!(policy.layout(), Layout::Four);
    assert_eq!(
        policy.ordered_sessions(),
        vec![session(1), session(2), session(3), session(4)]
    );
    assert_eq!(
        policy.add_session(session(10), agent(10), "extra".into(), display(1920, 1080)),
        Err(PolicyError::LayoutFull { capacity: 4 })
    );
}

#[test]
fn all_layouts_and_zoom_use_the_unified_quality_profile() {
    let mut policy = HostPolicy::new();
    policy.set_layout(Layout::Nine).unwrap();
    add(&mut policy, 1);
    add(&mut policy, 2);

    policy.focus(session(1)).unwrap();
    assert_eq!(
        policy.video_profile_for(session(1)),
        Ok(VideoProfile::standard())
    );
    assert_eq!(
        policy.video_profile_for(session(2)),
        Ok(VideoProfile::standard())
    );

    policy.zoom(session(1)).unwrap();
    assert_eq!(
        policy.video_profile_for(session(1)),
        Ok(VideoProfile::standard())
    );
    assert_eq!(
        policy.video_profile_for(session(2)),
        Ok(VideoProfile::standard())
    );

    policy.focus(session(2)).unwrap();
    assert_eq!(
        policy.video_profile_for(session(1)),
        Ok(VideoProfile::standard())
    );
    assert_eq!(
        policy.video_profile_for(session(2)),
        Ok(VideoProfile::standard())
    );
}

#[test]
fn groups_union_and_skip_offline_devices_when_resolving_targets() {
    let mut policy = HostPolicy::new();
    add(&mut policy, 1);
    add(&mut policy, 2);
    add(&mut policy, 3);
    let lab = policy.create_group("lab").unwrap();
    let backup = policy.create_group("backup").unwrap();
    policy
        .set_group_members(lab, BTreeSet::from([agent(1), agent(2), agent(99)]))
        .unwrap();
    policy
        .set_group_members(backup, BTreeSet::from([agent(2), agent(3)]))
        .unwrap();

    policy.focus(session(1)).unwrap();
    let decision = policy
        .set_mode(
            InputMode::FocusBroadcast,
            TargetSelector::Groups(BTreeSet::from([lab, backup])),
        )
        .unwrap();
    assert_eq!(
        decision.targets,
        BTreeSet::from([session(1), session(2), session(3)])
    );
    assert_eq!(decision.skipped_offline, BTreeSet::from([agent(99)]));
    assert_eq!(
        policy.current_input_plan().unwrap().targets,
        BTreeSet::from([session(1), session(2), session(3)])
    );
    assert_eq!(policy.delete_group(lab), Err(PolicyError::GroupInUse(lab)));
}

#[test]
fn focused_broadcast_must_include_the_focused_session() {
    let mut policy = HostPolicy::new();
    add(&mut policy, 1);
    add(&mut policy, 2);
    let group = policy.create_group("other").unwrap();
    policy
        .set_group_members(group, BTreeSet::from([agent(2)]))
        .unwrap();
    policy.focus(session(1)).unwrap();

    assert_eq!(
        policy.set_mode(
            InputMode::FocusBroadcast,
            TargetSelector::Groups(BTreeSet::from([group]))
        ),
        Err(PolicyError::FocusedNotTargeted)
    );
    assert_eq!(policy.active_mode(), InputMode::Paused);
}

#[test]
fn global_broadcast_rejects_mismatched_resolutions_and_pauses_on_later_change() {
    let mut policy = HostPolicy::new();
    add(&mut policy, 1);
    add(&mut policy, 2);
    policy
        .set_mode(InputMode::GlobalBroadcast, TargetSelector::AllConnected)
        .unwrap();

    policy
        .update_display(session(2), display(1280, 720))
        .unwrap();
    assert_eq!(policy.active_mode(), InputMode::Paused);
    assert!(matches!(
        policy.pause_reason(),
        Some(PolicyError::ResolutionMismatch(_))
    ));
    assert_eq!(
        policy.set_mode(InputMode::GlobalBroadcast, TargetSelector::AllConnected),
        Err(PolicyError::ResolutionMismatch(BTreeSet::from([
            session(1),
            session(2)
        ])))
    );

    policy
        .set_mode(InputMode::FocusSingle, TargetSelector::AllConnected)
        .unwrap();
    assert_eq!(
        policy.current_input_plan().unwrap().targets,
        BTreeSet::from([session(1)])
    );
}

#[test]
fn removing_the_focus_clears_zoom_and_fails_safe_to_pause() {
    let mut policy = HostPolicy::new();
    add(&mut policy, 1);
    add(&mut policy, 2);
    policy.focus(session(1)).unwrap();
    policy.zoom(session(1)).unwrap();
    policy
        .set_mode(InputMode::FocusSingle, TargetSelector::AllConnected)
        .unwrap();

    policy.remove_session(session(1)).unwrap();
    assert_eq!(policy.focused(), Some(session(2)));
    assert_eq!(policy.zoomed(), None);
    assert_eq!(policy.active_mode(), InputMode::FocusSingle);
    assert_eq!(
        policy.current_input_plan().unwrap().targets,
        BTreeSet::from([session(2)])
    );

    policy.remove_session(session(2)).unwrap();
    assert_eq!(policy.active_mode(), InputMode::Paused);
    assert_eq!(policy.focused(), None);
    assert!(policy.current_input_plan().unwrap().targets.is_empty());
}
