//! M5 trust rows (`migrations/0007_trust.sql`): enrolled devices, members with caps and quotas,
//! invites with their psk, per-session share switches and the audit log. Written through
//! [`ProjectionOp::Trust`](crate::ProjectionOp::Trust) like every other durable change; read
//! once at startup ([`Store::trust_snapshot_blocking`]) into the daemon's trust directory, which
//! then keeps them in memory (they are small), and on demand for the audit log and usage.

use rusqlite::{Connection, params};
use tandem_proto::*;

use crate::rows::{
    code_col, from_json, id_col, json, ms, opt_id_col, opt_ms, opt_u64_col, u64_col,
};
use crate::{InviteRow, PrincipalRow, Store, StoreError};

/// An enrolled Noise static key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceRow {
    pub device_id: DeviceId,
    pub principal_id: PrincipalId,
    pub info: DeviceInfo,
    pub noise_static: [u8; 32],
    /// `derive_psk(device_secret, Device(device_id))`; the secret itself is never stored.
    pub psk: [u8; 32],
    pub created_ms: u64,
    pub last_seen_ms: Option<u64>,
    pub expires_ms: Option<u64>,
    pub revoked_ms: Option<u64>,
    /// The invite that admitted this guest key; revoking the invite revokes the key.
    pub invite_id: Option<InviteId>,
}

/// A member row with the M5 columns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustMemberRow {
    pub member_id: MemberId,
    pub thread_id: ThreadId,
    pub principal_id: PrincipalId,
    pub role: Role,
    pub joined_ms: u64,
    pub cap: Option<TurnCap>,
    pub quota: Option<Quota>,
    pub removed_ms: Option<u64>,
}

/// An invite row with its psk.
#[derive(Debug, Clone, PartialEq)]
pub struct TrustInviteRow {
    pub invite: InviteRow,
    pub psk: [u8; 32],
}

/// One audit log row; `audit_seq` is assigned by the database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditRow {
    pub at_ms: u64,
    pub actor: Author,
    pub action: AuditAction,
    pub thread_id: Option<ThreadId>,
    pub target: Option<String>,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TrustOp {
    UpsertDevice(DeviceRow),
    TouchDevice {
        device_id: DeviceId,
        at_ms: u64,
    },
    RenameDevice {
        device_id: DeviceId,
        info: DeviceInfo,
    },
    RevokeDevice {
        device_id: DeviceId,
        at_ms: u64,
    },
    UpsertMember(TrustMemberRow),
    UpsertInvite(TrustInviteRow),
    SetShare {
        thread_id: ThreadId,
        share: ShareSettings,
        at_ms: u64,
    },
    Audit(AuditRow),
}

/// Everything the trust directory loads at startup.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TrustSnapshot {
    pub principals: Vec<PrincipalRow>,
    pub devices: Vec<DeviceRow>,
    pub members: Vec<TrustMemberRow>,
    pub invites: Vec<TrustInviteRow>,
    pub shares: Vec<(ThreadId, ShareSettings)>,
}

/// On-disk codes of [`AuditAction`] (append only, never renumber).
pub fn audit_code(a: AuditAction) -> i64 {
    use AuditAction as A;
    match a {
        A::DeviceEnrolled => 1,
        A::DeviceRevoked => 2,
        A::PairingRefused => 3,
        A::InviteCreated => 4,
        A::InviteRevoked => 5,
        A::Knocked => 6,
        A::Admitted => 7,
        A::Refused => 8,
        A::Joined => 9,
        A::Left => 10,
        A::RoleChanged => 11,
        A::CapChanged => 12,
        A::QuotaChanged => 13,
        A::QuotaExceeded => 14,
        A::Prompted => 15,
        A::Steered => 16,
        A::Stopped => 17,
        A::Approved => 18,
        A::Declined => 19,
        A::Answered => 20,
        A::TaintCleared => 21,
        A::PtyViewChanged => 22,
        A::SharingStopped => 23,
        A::PortShared => 24,
        A::Forbidden => 25,
        A::Commented => 26,
        A::QueueEdited => 27,
        A::Uploaded => 28,
    }
}

pub fn audit_from_code(c: i64) -> Option<AuditAction> {
    use AuditAction as A;
    const ALL: [AuditAction; 28] = [
        A::DeviceEnrolled,
        A::DeviceRevoked,
        A::PairingRefused,
        A::InviteCreated,
        A::InviteRevoked,
        A::Knocked,
        A::Admitted,
        A::Refused,
        A::Joined,
        A::Left,
        A::RoleChanged,
        A::CapChanged,
        A::QuotaChanged,
        A::QuotaExceeded,
        A::Prompted,
        A::Steered,
        A::Stopped,
        A::Approved,
        A::Declined,
        A::Answered,
        A::TaintCleared,
        A::PtyViewChanged,
        A::SharingStopped,
        A::PortShared,
        A::Forbidden,
        A::Commented,
        A::QueueEdited,
        A::Uploaded,
    ];
    ALL.into_iter().find(|a| audit_code(*a) == c)
}

fn key32(v: Vec<u8>, what: &str) -> Result<[u8; 32], StoreError> {
    v.try_into()
        .map_err(|_| StoreError::Corrupt(format!("{what} is not 32 bytes")))
}

pub(crate) fn apply(conn: &Connection, op: &TrustOp, now: u64) -> Result<(), StoreError> {
    match op {
        TrustOp::UpsertDevice(d) => {
            conn.prepare_cached(
                "INSERT INTO devices(device_id, principal_id, info, noise_static, psk, created_ms, \
                 last_seen_ms, expires_ms, revoked_ms, invite_id) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) \
                 ON CONFLICT(device_id) DO UPDATE SET info = excluded.info, \
                 last_seen_ms = excluded.last_seen_ms, expires_ms = excluded.expires_ms, \
                 revoked_ms = coalesce(devices.revoked_ms, excluded.revoked_ms)",
            )?
            .execute(params![
                d.device_id.to_bytes(),
                d.principal_id.to_bytes(),
                json(&d.info)?,
                d.noise_static.to_vec(),
                d.psk.to_vec(),
                ms(d.created_ms),
                opt_ms(d.last_seen_ms),
                opt_ms(d.expires_ms),
                opt_ms(d.revoked_ms),
                d.invite_id.map(|i| i.to_bytes()),
            ])?;
        }
        TrustOp::TouchDevice { device_id, at_ms } => {
            conn.prepare_cached("UPDATE devices SET last_seen_ms = ?2 WHERE device_id = ?1")?
                .execute(params![device_id.to_bytes(), ms(*at_ms)])?;
        }
        TrustOp::RenameDevice { device_id, info } => {
            conn.prepare_cached("UPDATE devices SET info = ?2 WHERE device_id = ?1")?
                .execute(params![device_id.to_bytes(), json(info)?])?;
        }
        TrustOp::RevokeDevice { device_id, at_ms } => {
            conn.prepare_cached(
                "UPDATE devices SET revoked_ms = coalesce(revoked_ms, ?2) WHERE device_id = ?1",
            )?
            .execute(params![device_id.to_bytes(), ms(*at_ms)])?;
        }
        TrustOp::UpsertMember(m) => {
            let cap = m.cap.as_ref().map(json).transpose()?;
            let quota = m.quota.as_ref().map(json).transpose()?;
            conn.prepare_cached(
                "INSERT INTO members(member_id, thread_id, principal_id, role, joined_ms, \
                 removed_ms, cap, quota) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
                 ON CONFLICT(member_id) DO UPDATE SET role = excluded.role, \
                 removed_ms = excluded.removed_ms, cap = excluded.cap, quota = excluded.quota \
                 ON CONFLICT(thread_id, principal_id) DO UPDATE SET \
                 member_id = excluded.member_id, role = excluded.role, \
                 joined_ms = excluded.joined_ms, removed_ms = excluded.removed_ms, \
                 cap = excluded.cap, quota = excluded.quota",
            )?
            .execute(params![
                m.member_id.to_bytes(),
                m.thread_id.to_bytes(),
                m.principal_id.to_bytes(),
                crate::codes::Code::code(m.role),
                ms(m.joined_ms),
                opt_ms(m.removed_ms),
                cap,
                quota,
            ])?;
        }
        TrustOp::UpsertInvite(inv) => {
            crate::writer::apply_op(
                conn,
                &crate::ProjectionOp::UpsertInvite(inv.invite.clone()),
                now,
            )?;
            conn.prepare_cached("UPDATE invites SET psk = ?2 WHERE invite_id = ?1")?
                .execute(params![
                    inv.invite.info.invite_id.to_bytes(),
                    inv.psk.to_vec()
                ])?;
        }
        TrustOp::SetShare {
            thread_id,
            share,
            at_ms,
        } => {
            conn.prepare_cached(
                "INSERT INTO thread_share(thread_id, pty_view, updated_ms) VALUES (?1, ?2, ?3) \
                 ON CONFLICT(thread_id) DO UPDATE SET pty_view = excluded.pty_view, \
                 updated_ms = excluded.updated_ms",
            )?
            .execute(params![thread_id.to_bytes(), share.pty_view, ms(*at_ms)])?;
        }
        TrustOp::Audit(a) => {
            conn.prepare_cached(
                "INSERT INTO audit(at_ms, actor, action, thread_id, target, detail) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?
            .execute(params![
                ms(a.at_ms),
                json(&a.actor)?,
                audit_code(a.action),
                a.thread_id.map(|t| t.to_bytes()),
                a.target,
                a.detail,
            ])?;
        }
    }
    Ok(())
}

fn snapshot(conn: &Connection) -> Result<TrustSnapshot, StoreError> {
    let mut out = TrustSnapshot::default();
    let mut s = conn.prepare(
        "SELECT principal_id, kind, name, noise_static, enrolled_ms, revoked_ms FROM principals",
    )?;
    let mut rows = s.query([])?;
    while let Some(r) = rows.next()? {
        let noise: Option<Vec<u8>> = r.get(3)?;
        out.principals.push(PrincipalRow {
            principal: Principal {
                id: id_col(r, 0, PrincipalId::from_bytes)?,
                kind: code_col(r, 1)?,
                name: r.get(2)?,
            },
            noise_static: noise.map(|n| key32(n, "noise_static")).transpose()?,
            enrolled_ms: u64_col(r, 4)?,
            revoked_ms: opt_u64_col(r, 5)?,
        });
    }
    let mut s = conn.prepare(
        "SELECT device_id, principal_id, info, noise_static, psk, created_ms, last_seen_ms, \
         expires_ms, revoked_ms, invite_id FROM devices",
    )?;
    let mut rows = s.query([])?;
    while let Some(r) = rows.next()? {
        out.devices.push(DeviceRow {
            device_id: id_col(r, 0, DeviceId::from_bytes)?,
            principal_id: id_col(r, 1, PrincipalId::from_bytes)?,
            info: from_json(&r.get::<_, Vec<u8>>(2)?)?,
            noise_static: key32(r.get(3)?, "noise_static")?,
            psk: key32(r.get(4)?, "psk")?,
            created_ms: u64_col(r, 5)?,
            last_seen_ms: opt_u64_col(r, 6)?,
            expires_ms: opt_u64_col(r, 7)?,
            revoked_ms: opt_u64_col(r, 8)?,
            invite_id: opt_id_col(r, 9, InviteId::from_bytes)?,
        });
    }
    let mut s = conn.prepare(
        "SELECT member_id, thread_id, principal_id, role, joined_ms, removed_ms, cap, quota \
         FROM members",
    )?;
    let mut rows = s.query([])?;
    while let Some(r) = rows.next()? {
        let cap: Option<Vec<u8>> = r.get(6)?;
        let quota: Option<Vec<u8>> = r.get(7)?;
        out.members.push(TrustMemberRow {
            member_id: id_col(r, 0, MemberId::from_bytes)?,
            thread_id: id_col(r, 1, ThreadId::from_bytes)?,
            principal_id: id_col(r, 2, PrincipalId::from_bytes)?,
            role: code_col(r, 3)?,
            joined_ms: u64_col(r, 4)?,
            removed_ms: opt_u64_col(r, 5)?,
            cap: cap.map(|c| from_json(&c)).transpose()?,
            quota: quota.map(|q| from_json(&q)).transpose()?,
        });
    }
    let mut s = conn.prepare(
        "SELECT invite_id, created_by, threads, role, max_uses, uses, knock, expires_ms, \
         revoked_ms, secret_hash, psk FROM invites WHERE psk IS NOT NULL",
    )?;
    let mut rows = s.query([])?;
    while let Some(r) = rows.next()? {
        out.invites.push(TrustInviteRow {
            invite: InviteRow {
                info: InviteInfo {
                    invite_id: id_col(r, 0, InviteId::from_bytes)?,
                    threads: from_json(&r.get::<_, Vec<u8>>(2)?)?,
                    role: code_col(r, 3)?,
                    max_uses: r.get(4)?,
                    uses: r.get(5)?,
                    expires_ms: u64_col(r, 7)?,
                    knock: r.get(6)?,
                    revoked: r.get::<_, Option<i64>>(8)?.is_some(),
                    link: None,
                },
                created_by: id_col(r, 1, PrincipalId::from_bytes)?,
                secret_hash: key32(r.get(9)?, "secret_hash")?,
            },
            psk: key32(r.get(10)?, "psk")?,
        });
    }
    let mut s = conn.prepare("SELECT thread_id, pty_view FROM thread_share")?;
    let mut rows = s.query([])?;
    while let Some(r) = rows.next()? {
        out.shares.push((
            id_col(r, 0, ThreadId::from_bytes)?,
            ShareSettings {
                pty_view: r.get(1)?,
            },
        ));
    }
    Ok(out)
}

fn audit_list(
    conn: &Connection,
    thread_id: Option<ThreadId>,
    before: Option<u64>,
    limit: u32,
) -> Result<Vec<AuditEntry>, StoreError> {
    let before = before.map_or(i64::MAX, |b| b as i64);
    let mut s = conn.prepare_cached(
        "SELECT audit_seq, at_ms, actor, action, thread_id, target, detail FROM audit \
         WHERE audit_seq < ?1 AND (?2 IS NULL OR thread_id = ?2) \
         ORDER BY audit_seq DESC LIMIT ?3",
    )?;
    let mut rows = s.query(params![
        before,
        thread_id.map(|t| t.to_bytes()),
        i64::from(limit)
    ])?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        let code: i64 = r.get(3)?;
        out.push(AuditEntry {
            audit_seq: u64_col(r, 0)?,
            at_ms: u64_col(r, 1)?,
            actor: from_json(&r.get::<_, Vec<u8>>(2)?)?,
            action: audit_from_code(code)
                .ok_or_else(|| StoreError::Corrupt(format!("unknown audit action {code}")))?,
            thread_id: opt_id_col(r, 4, ThreadId::from_bytes)?,
            target: r.get(5)?,
            detail: r.get(6)?,
        });
    }
    Ok(out)
}

/// One initiator's usage on one session.
pub type UsageRow = ((PrincipalId, ThreadId), MemberUsage);

/// Turns started since `hour_ms` and tokens (input + output) of runs started since `day_ms`,
/// per initiator and session, from the `runs` table (usage attribution, SPEC §10.4; quotas are
/// per member row, i.e. per session).
fn usage(conn: &Connection, hour_ms: u64, day_ms: u64) -> Result<Vec<UsageRow>, StoreError> {
    let mut s = conn.prepare_cached(
        "SELECT initiator, thread_id, \
         sum(CASE WHEN started_ms >= ?1 THEN 1 ELSE 0 END), \
         sum(coalesce(json_extract(meta, '$.usage.input'), 0) + \
             coalesce(json_extract(meta, '$.usage.output'), 0)) \
         FROM runs WHERE initiator IS NOT NULL AND started_ms >= ?2 \
         GROUP BY initiator, thread_id",
    )?;
    let mut rows = s.query(params![ms(hour_ms), ms(hour_ms.min(day_ms))])?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        out.push((
            (
                id_col(r, 0, PrincipalId::from_bytes)?,
                id_col(r, 1, ThreadId::from_bytes)?,
            ),
            MemberUsage {
                turns_last_hour: r.get::<_, i64>(2)?.max(0) as u32,
                tokens_today: r.get::<_, Option<i64>>(3)?.unwrap_or(0).max(0) as u64,
            },
        ));
    }
    // Tokens count only runs of today; the hour window may reach into yesterday.
    if hour_ms < day_ms {
        let mut s = conn.prepare_cached(
            "SELECT initiator, thread_id, sum(coalesce(json_extract(meta, '$.usage.input'), 0) + \
             coalesce(json_extract(meta, '$.usage.output'), 0)) FROM runs \
             WHERE initiator IS NOT NULL AND started_ms >= ?1 GROUP BY initiator, thread_id",
        )?;
        let mut rows = s.query(params![ms(day_ms)])?;
        let mut today = std::collections::HashMap::new();
        while let Some(r) = rows.next()? {
            today.insert(
                (
                    id_col(r, 0, PrincipalId::from_bytes)?,
                    id_col(r, 1, ThreadId::from_bytes)?,
                ),
                r.get::<_, Option<i64>>(2)?.unwrap_or(0).max(0) as u64,
            );
        }
        for (p, u) in &mut out {
            u.tokens_today = today.get(p).copied().unwrap_or(0);
        }
    }
    Ok(out)
}

impl Store {
    /// Reads every trust row synchronously on a fresh read-only connection (once, while the
    /// daemon starts and before it accepts connections).
    pub fn trust_snapshot_blocking(&self) -> Result<TrustSnapshot, StoreError> {
        let conn = crate::reader::connect(self.path(), self.options())?;
        snapshot(&conn)
    }

    /// Audit entries, newest first, with `audit_seq < before`.
    pub async fn audit_list(
        &self,
        thread_id: Option<ThreadId>,
        before: Option<u64>,
        limit: u32,
    ) -> Result<Vec<AuditEntry>, StoreError> {
        self.read(move |c| audit_list(c, thread_id, before, limit))
            .await
    }

    /// Whether a live (not deleted) thread with this id exists.
    pub async fn thread_exists(&self, thread_id: ThreadId) -> Result<bool, StoreError> {
        self.read(move |c| {
            Ok(c.query_row(
                "SELECT 1 FROM threads WHERE thread_id = ?1 AND deleted_ms IS NULL",
                params![thread_id.to_bytes()],
                |_| Ok(()),
            )
            .map(|()| true)
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(false),
                e => Err(e),
            })?)
        })
        .await
    }

    /// Per-initiator usage (see [`usage`]).
    pub async fn usage_by_initiator(
        &self,
        hour_ms: u64,
        day_ms: u64,
    ) -> Result<Vec<UsageRow>, StoreError> {
        self.read(move |c| usage(c, hour_ms, day_ms)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CommitBatch, ProjectionOp, StoreOptions};

    async fn commit(store: &Store, ops: Vec<ProjectionOp>) {
        store
            .commit(CommitBatch {
                projection_ops: ops,
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn trust_rows_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db"), StoreOptions::default()).unwrap();
        let p = Principal {
            id: PrincipalId::new(),
            kind: PrincipalKind::Member,
            name: "Ana".into(),
        };
        let t = ThreadId::new();
        let device = DeviceRow {
            device_id: DeviceId::new(),
            principal_id: p.id,
            info: DeviceInfo {
                name: "phone".into(),
                kind: ClientKind::Phone,
                platform: "ios".into(),
            },
            noise_static: [3; 32],
            psk: [4; 32],
            created_ms: 10,
            last_seen_ms: None,
            expires_ms: Some(99),
            revoked_ms: None,
            invite_id: Some(InviteId::new()),
        };
        let member = TrustMemberRow {
            member_id: MemberId::new(),
            thread_id: t,
            principal_id: p.id,
            role: Role::Driver,
            joined_ms: 11,
            cap: Some(TurnCap::NON_OWNER_DEFAULT),
            quota: Some(Quota {
                turns_per_hour: Some(3),
                tokens_per_day: None,
            }),
            removed_ms: None,
        };
        let invite = TrustInviteRow {
            invite: InviteRow {
                info: InviteInfo {
                    invite_id: InviteId::new(),
                    threads: vec![t],
                    role: Role::Viewer,
                    max_uses: 1,
                    uses: 0,
                    expires_ms: 1000,
                    knock: true,
                    revoked: false,
                    link: None,
                },
                created_by: p.id,
                secret_hash: [5; 32],
            },
            psk: [6; 32],
        };
        commit(
            &store,
            vec![
                ProjectionOp::UpsertPrincipal(PrincipalRow {
                    principal: p.clone(),
                    noise_static: None,
                    enrolled_ms: 1,
                    revoked_ms: None,
                }),
                ProjectionOp::Trust(TrustOp::UpsertDevice(device.clone())),
                ProjectionOp::Trust(TrustOp::UpsertMember(member.clone())),
                ProjectionOp::Trust(TrustOp::UpsertInvite(invite.clone())),
                ProjectionOp::Trust(TrustOp::SetShare {
                    thread_id: t,
                    share: ShareSettings { pty_view: true },
                    at_ms: 5,
                }),
                ProjectionOp::Trust(TrustOp::TouchDevice {
                    device_id: device.device_id,
                    at_ms: 77,
                }),
            ],
        )
        .await;
        for action in [AuditAction::Joined, AuditAction::Forbidden] {
            commit(
                &store,
                vec![ProjectionOp::Trust(TrustOp::Audit(AuditRow {
                    at_ms: 9,
                    actor: p.author(),
                    action,
                    thread_id: Some(t),
                    target: Some("x".into()),
                    detail: None,
                }))],
            )
            .await;
        }
        let snap = store.trust_snapshot_blocking().unwrap();
        assert_eq!(snap.principals.len(), 1);
        assert_eq!(
            snap.devices,
            vec![DeviceRow {
                last_seen_ms: Some(77),
                ..device.clone()
            }]
        );
        assert_eq!(snap.members, vec![member]);
        assert_eq!(snap.invites, vec![invite]);
        assert_eq!(snap.shares, vec![(t, ShareSettings { pty_view: true })]);

        commit(
            &store,
            vec![ProjectionOp::Trust(TrustOp::RevokeDevice {
                device_id: device.device_id,
                at_ms: 100,
            })],
        )
        .await;
        let snap = store.trust_snapshot_blocking().unwrap();
        assert_eq!(snap.devices[0].revoked_ms, Some(100));

        let all = store.audit_list(None, None, 10).await.unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].action, AuditAction::Forbidden, "newest first");
        let older = store
            .audit_list(Some(t), Some(all[0].audit_seq), 10)
            .await
            .unwrap();
        assert_eq!(older.len(), 1);
        assert_eq!(older[0].action, AuditAction::Joined);
        assert!(
            store
                .audit_list(Some(ThreadId::new()), None, 10)
                .await
                .unwrap()
                .is_empty()
        );
        for a in 1..=25 {
            assert_eq!(audit_code(audit_from_code(a).unwrap()), a);
        }
    }
}
