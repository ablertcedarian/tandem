//! The trust directory on its own: single-use pairing records, device keys bound to their
//! static key, guest expiry, caps, and rows that survive a restart.

use super::*;
use tandem_proto::ClientKind;
use tandem_store::StoreOptions;

fn owner() -> Principal {
    Principal {
        id: PrincipalId::new(),
        kind: PrincipalKind::Owner,
        name: "user".into(),
    }
}

fn open(dir: &std::path::Path, owner: &Principal) -> Trust {
    let store = Store::open(dir.join("db.sqlite"), StoreOptions::default()).unwrap();
    let keys = crate::relay::FileIdentity::load_or_create(&dir.join("keys")).unwrap();
    Trust::open(store, Some(Arc::new(keys)), owner.clone()).unwrap()
}

fn info() -> DeviceInfo {
    DeviceInfo {
        name: "phone".into(),
        kind: ClientKind::Phone,
        platform: "ios".into(),
    }
}

fn principal(kind: PrincipalKind) -> Principal {
    Principal {
        id: PrincipalId::new(),
        kind,
        name: "p".into(),
    }
}

#[tokio::test]
async fn pairing_records_are_single_use_and_expire() {
    let dir = tempfile::tempdir().unwrap();
    let t = open(dir.path(), &owner());
    let (live, old) = (PairingId::new(), PairingId::new());
    {
        let mut s = t.state.lock();
        for (id, expires_ms) in [(live, now_ms() + 60_000), (old, now_ms() - 1)] {
            s.pairings.insert(
                id,
                Pairing {
                    psk: [7; 32],
                    expires_ms,
                    name_hint: None,
                    state: PairingState::Offered,
                },
            );
        }
    }
    let r = PskRef::Pairing(live.to_string());
    assert_eq!(t.psk_for(&r), Some([7; 32]));
    let p = t
        .principal_for_noise(&[1; 32], &r, b"hash", "relay")
        .unwrap();
    assert_eq!(p.kind, PrincipalKind::Pending);
    assert_eq!(t.psk_for(&r), None, "taken by the first handshake");
    assert!(
        t.principal_for_noise(&[2; 32], &r, b"hash", "relay")
            .is_none()
    );
    let expired = PskRef::Pairing(old.to_string());
    assert_eq!(t.psk_for(&expired), None);
    assert!(
        t.principal_for_noise(&[1; 32], &expired, b"h", "relay")
            .is_none()
    );
    assert!(t.psk_for(&PskRef::Pairing("not-an-id".into())).is_none());
    assert!(
        t.psk_for(&PskRef::Device(DeviceId::new().to_string()))
            .is_none()
    );
}

#[tokio::test]
async fn devices_are_bound_to_their_key_and_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let o = owner();
    let thread = ThreadId::new();
    let (member, device_id) = {
        let t = open(dir.path(), &o);
        let m = principal(PrincipalKind::Member);
        let new = t
            .enroll(
                m.clone(),
                info(),
                [5; 32],
                None,
                &[(thread, Role::Commenter)],
                None,
            )
            .await
            .unwrap();
        (m, new.enrollment.device_id)
    };
    let t = open(dir.path(), &o);
    let r = PskRef::Device(device_id.to_string());
    assert!(t.psk_for(&r).is_some());
    assert!(
        t.principal_for_noise(&[6; 32], &r, b"h", "relay").is_none(),
        "another key"
    );
    let p = t.principal_for_noise(&[5; 32], &r, b"h", "relay").unwrap();
    assert_eq!((p.id, p.kind), (member.id, PrincipalKind::Member));
    let acl = t.acl(thread).expect("shared");
    assert_eq!(acl.roles.get(&member.id), Some(&Role::Commenter));
    assert!(
        t.acl(ThreadId::new()).is_none(),
        "unshared threads are owner-only"
    );
    assert_eq!(
        t.turn_cap(member.id, thread),
        Some(TurnCap::NON_OWNER_DEFAULT)
    );
    assert_eq!(t.turn_cap(o.id, thread), None);
    assert!(t.visible(member.id, thread));
    assert!(!t.visible(member.id, ThreadId::new()));
}

#[tokio::test]
async fn guests_end_with_their_invite_and_owner_devices_run_uncapped() {
    let dir = tempfile::tempdir().unwrap();
    let t = open(dir.path(), &owner());
    let thread = ThreadId::new();
    let g = principal(PrincipalKind::Guest);
    let new = t
        .enroll(
            g.clone(),
            info(),
            [3; 32],
            Some(now_ms() - 1),
            &[(thread, Role::Viewer)],
            None,
        )
        .await
        .unwrap();
    let r = PskRef::Device(new.enrollment.device_id.to_string());
    assert!(t.psk_for(&r).is_none(), "expired with its invite");
    assert!(t.principal_for_noise(&[3; 32], &r, b"h", "relay").is_none());

    let phone = principal(PrincipalKind::OwnerDevice);
    let new = t
        .enroll(phone.clone(), info(), [4; 32], None, &[], None)
        .await
        .unwrap();
    assert_eq!(new.enrollment.roles.len(), 1, "owner devices are owners");
    assert_eq!(new.enrollment.roles[0].role, Role::Owner);
    assert_eq!(t.turn_cap(phone.id, thread), None);
}
