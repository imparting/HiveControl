use hive_protocol::{HostId, LeaseEpoch};
use hive_session::lease::{
    ClaimDecision, ConfirmOutcome, Coordinator, LeaseSnapshot, Role, RoleError,
};
use uuid::Uuid;

fn host(n: u128) -> HostId {
    HostId(Uuid::from_u128(n))
}

fn snapshot(epoch: u64, host_id: HostId, host_name: &str) -> LeaseSnapshot {
    LeaseSnapshot {
        epoch: LeaseEpoch(epoch),
        host_id,
        host_name: host_name.into(),
        paused: false,
    }
}

#[test]
fn confirmed_claim_activates_controller_and_blocks_host_role() {
    let mut c = Coordinator::new();
    let a = host(1);

    let ClaimDecision::Ready { epoch, displaced } = c.request_claim(a, "A", false, 0).unwrap()
    else {
        panic!("idle agent must accept a claim");
    };
    assert_eq!(epoch, LeaseEpoch(1));
    assert!(displaced.is_none());
    assert_eq!(
        c.role(),
        Role::Idle,
        "claim is not active before confirmation"
    );

    let ConfirmOutcome::Activated { lease, displaced } = c.confirm_claim(epoch, 0).unwrap() else {
        panic!("idle claim activates");
    };
    assert_eq!(lease, snapshot(1, a, "A"));
    assert!(displaced.is_none());
    assert_eq!(c.role(), Role::Controlled);
    assert_eq!(c.active(), Some(&lease));
    assert_eq!(c.begin_host_session(), Err(RoleError::ControlledByAgent));
    assert_eq!(
        c.confirm_claim(epoch, 1),
        Err(hive_session::lease::LeaseError::UnknownClaim)
    );
}

#[test]
fn local_host_role_is_machine_wide_and_cannot_be_force_overridden() {
    let mut c = Coordinator::new();
    c.begin_host_session().unwrap();
    c.begin_host_session().unwrap();
    assert_eq!(c.role(), Role::Hosting { sessions: 2 });

    let decision = c.request_claim(host(2), "remote", true, 0).unwrap();
    assert_eq!(decision, ClaimDecision::RoleLockedAsHost);

    c.end_host_session().unwrap();
    assert_eq!(c.role(), Role::Hosting { sessions: 1 });
    c.end_host_session().unwrap();
    assert_eq!(c.role(), Role::Idle);
}

#[test]
fn force_takeover_waits_for_old_input_release_before_switching() {
    let mut c = Coordinator::new();
    let a = host(1);
    let b = host(2);
    let ClaimDecision::Ready { epoch: ea, .. } = c.request_claim(a, "A", false, 0).unwrap() else {
        panic!()
    };
    c.confirm_claim(ea, 0).unwrap();

    assert_eq!(
        c.request_claim(b, "B", false, 10).unwrap(),
        ClaimDecision::Occupied {
            holder: snapshot(1, a, "A")
        }
    );
    let ClaimDecision::Ready {
        epoch: eb,
        displaced: Some(old),
    } = c.request_claim(b, "B", true, 10).unwrap()
    else {
        panic!("force claim should be pending");
    };
    assert_eq!(eb, LeaseEpoch(2));
    assert_eq!(old, snapshot(1, a, "A"));

    assert_eq!(
        c.confirm_claim(eb, 20).unwrap(),
        ConfirmOutcome::ReleaseRequired {
            old: snapshot(1, a, "A"),
            new_epoch: eb,
        }
    );
    assert_eq!(
        c.active().unwrap().host_id,
        a,
        "old controller stays active during release"
    );

    let outcome = c.complete_takeover(eb, ea, 25).unwrap();
    let ConfirmOutcome::Activated { lease, displaced } = outcome else {
        panic!()
    };
    assert_eq!(lease, snapshot(2, b, "B"));
    assert_eq!(displaced.unwrap().host_id, a);
    assert_eq!(c.active().unwrap().host_id, b);
    assert_eq!(
        c.set_paused(a, ea, true, 30),
        Err(hive_session::lease::LeaseError::NotController)
    );
    c.set_paused(b, eb, true, 30).unwrap();
    assert!(c.active().unwrap().paused);
}

#[test]
fn disconnect_releases_control_but_reserves_host_for_reconnect_grace() {
    let mut c = Coordinator::new();
    let a = host(1);
    let b = host(2);
    let ClaimDecision::Ready { epoch: ea, .. } = c.request_claim(a, "A", false, 0).unwrap() else {
        panic!()
    };
    c.confirm_claim(ea, 0).unwrap();
    c.disconnect(a, ea, 100).unwrap();
    assert!(c.active().is_none());
    assert_eq!(c.role(), Role::Idle);
    assert_eq!(
        c.request_claim(b, "B", false, 101).unwrap(),
        ClaimDecision::Occupied {
            holder: snapshot(1, a, "A")
        }
    );

    let ClaimDecision::Ready { epoch: ea2, .. } = c.request_claim(a, "A", false, 102).unwrap()
    else {
        panic!("same host may reclaim during grace");
    };
    assert_eq!(ea2, LeaseEpoch(2));
    assert!(matches!(
        c.confirm_claim(ea2, 103).unwrap(),
        ConfirmOutcome::Activated { .. }
    ));

    c.disconnect(a, ea2, 200).unwrap();
    c.expire(5_200);
    let ClaimDecision::Ready { epoch: eb, .. } = c.request_claim(b, "B", false, 5_201).unwrap()
    else {
        panic!("grace must expire");
    };
    assert_eq!(eb, LeaseEpoch(3));
}

#[test]
fn explicit_release_clears_the_lease_without_reconnect_grace() {
    let mut c = Coordinator::new();
    let a = host(1);
    let b = host(2);
    let ClaimDecision::Ready { epoch: ea, .. } = c.request_claim(a, "A", false, 0).unwrap() else {
        panic!()
    };
    c.confirm_claim(ea, 0).unwrap();
    c.release(a, ea, 10).unwrap();
    assert!(c.active().is_none());
    assert_eq!(c.role(), Role::Idle);
    assert_eq!(
        c.release(a, ea, 11),
        Err(hive_session::lease::LeaseError::NotController)
    );

    // A different HostId must be able to claim the machine immediately, with
    // no 5-second reconnect grace reservation left behind by the old HostId.
    let ClaimDecision::Ready {
        epoch: eb,
        displaced,
    } = c.request_claim(b, "B", false, 12).unwrap()
    else {
        panic!("explicit release must not reserve the machine for old HostId");
    };
    assert!(displaced.is_none());
    assert!(matches!(
        c.confirm_claim(eb, 13).unwrap(),
        ConfirmOutcome::Activated { lease, .. } if lease.host_id == b
    ));
}

#[test]
fn release_can_also_clear_a_matching_grace_reservation() {
    let mut c = Coordinator::new();
    let a = host(1);
    let b = host(2);
    let ClaimDecision::Ready { epoch, .. } = c.request_claim(a, "A", false, 0).unwrap() else {
        panic!()
    };
    c.confirm_claim(epoch, 0).unwrap();
    c.disconnect(a, epoch, 10).unwrap();
    c.release(a, epoch, 11).unwrap();
    let ClaimDecision::Ready {
        epoch: eb,
        displaced,
    } = c.request_claim(b, "B", false, 12).unwrap()
    else {
        panic!("released grace must not block another host");
    };
    assert!(displaced.is_none());
    assert_eq!(eb, LeaseEpoch(2));
}

#[test]
fn beginning_a_local_host_session_cancels_an_idle_reconnect_reservation() {
    let mut c = Coordinator::new();
    let a = host(1);
    let ClaimDecision::Ready { epoch, .. } = c.request_claim(a, "A", false, 0).unwrap() else {
        panic!()
    };
    c.confirm_claim(epoch, 0).unwrap();
    c.disconnect(a, epoch, 10).unwrap();

    c.begin_host_session().unwrap();
    assert_eq!(
        c.request_claim(a, "A", true, 20).unwrap(),
        ClaimDecision::RoleLockedAsHost
    );
}
