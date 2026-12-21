//! The trust RPCs (`rpc::Route::Trust`): pairing, devices, invites and knocks, members, caps
//! and quotas, sharing switches, presence and the audit log. `Daemon::dispatch` has already run
//! `authorize` (owner-only categories, `Enroll` for pending principals, `Presence`/`Read` on a
//! thread the caller belongs to) and the op_id check.

use std::sync::Arc;

use data_encoding::BASE64URL_NOPAD;
use futures::future::BoxFuture;
use tandem_proto::relay::{GrantKind, InviteLink, PairingLink, key_fingerprint};
use tandem_proto::{
    ActionCategory, AuditAction, DeviceInfo, EnrollState, ErrorCode, Event, GoawayReason, InviteId,
    InviteInfo, Knock, MemberId, OpId, PairingId, PairingOffer, PairingRequest, PresencePeer,
    Principal, PrincipalId, PrincipalKind, Role, Rpc, RpcError, RpcOk, ServerMsg, SettingsScope,
    ShareSettings, ShellChange, ThreadId, TurnCap,
};
use tandem_store::{InviteRow, ProjectionOp, TrustInviteRow, TrustMemberRow, TrustOp};
use tandem_wire::PskRef;

use super::{
    INVITE_DEFAULT_TTL_SECS, INVITE_MAX_TTL_SECS, INVITE_MAX_USES, KnockRec, PAIRING_TTL, Pairing,
    PairingState, PendingVia, Trust, err, names, now_ms, random32, sha256,
};
use crate::daemon::{ConnShared, Daemon};

/// Routes one trust RPC.
pub fn handle(
    daemon: &Daemon,
    conn: &Arc<ConnShared>,
    op_id: Option<OpId>,
    rpc: Rpc,
) -> BoxFuture<'static, Result<RpcOk, RpcError>> {
    let daemon = daemon.clone();
    let conn = conn.clone();
    Box::pin(async move {
        let dir = daemon.trust();
        let Some(trust) = dir.concrete() else {
            return Err(err(
                ErrorCode::Unavailable,
                "sharing and devices are not set up on this daemon",
            ));
        };
        let key = op_id
            .filter(|_| rpc.is_mutation())
            .map(|op| (conn.principal.id, op));
        if let Some(k) = key
            && let Some(r) = trust.recent_op(k)
        {
            return r;
        }
        let r = run(&daemon, trust, &conn, rpc).await;
        if let Some(k) = key {
            trust.remember_op(k, &r);
        }
        r
    })
}

async fn run(
    daemon: &Daemon,
    trust: &Trust,
    conn: &Arc<ConnShared>,
    rpc: Rpc,
) -> Result<RpcOk, RpcError> {
    let me = &conn.principal;
    match rpc {
        Rpc::PairingStart { name_hint } => pairing_start(daemon, trust, name_hint).await,
        Rpc::PairingClaim { pairing_id, device } => {
            pairing_claim(daemon, trust, me, pairing_id, device)
        }
        Rpc::PairingConfirm { pairing_id, sas } => {
            pairing_confirm(daemon, trust, me, pairing_id, &sas).await
        }
        Rpc::PairingCancel { pairing_id } => {
            let rec = trust.state.lock().pairings.remove(&pairing_id);
            let Some(rec) = rec else {
                return Err(err(ErrorCode::NotFound, "no such pairing"));
            };
            if let Some(p) = pairing_principal(&rec.state) {
                daemon.close_principal(p, GoawayReason::Revoked, "the pairing was cancelled");
                trust.state.lock().pending.remove(&p);
            }
            daemon.shell_publish(ShellChange::PairingResolved {
                pairing_id,
                state: EnrollState::Refused,
            });
            Ok(ack())
        }
        Rpc::DeviceList => {
            let rows: Vec<_> = trust.state.lock().devices.values().cloned().collect();
            let mut devices: Vec<_> = rows
                .iter()
                .filter(|d| d.revoked_ms.is_none())
                .map(|d| trust.device_record(d, daemon.is_online(d.principal_id)))
                .collect();
            devices.sort_by_key(|d| (d.created_ms, d.device_id));
            Ok(RpcOk::Devices { devices })
        }
        Rpc::DeviceRename { device_id, name } => {
            let name =
                names::validate_name(&name).map_err(|m| err(ErrorCode::InvalidArgument, m))?;
            let row = {
                let mut s = trust.state.lock();
                let d = s
                    .devices
                    .get_mut(&device_id)
                    .filter(|d| d.revoked_ms.is_none())
                    .ok_or_else(|| err(ErrorCode::NotFound, "no such device"))?;
                d.info.name = name;
                d.clone()
            };
            trust
                .persist(vec![ProjectionOp::Trust(TrustOp::RenameDevice {
                    device_id,
                    info: row.info.clone(),
                })])
                .await?;
            daemon.shell_publish(ShellChange::DeviceUpsert {
                device: trust.device_record(&row, daemon.is_online(row.principal_id)),
            });
            Ok(ack())
        }
        Rpc::DeviceRevoke { device_id } => {
            device_revoke(daemon, trust, me, device_id).await?;
            Ok(ack())
        }
        Rpc::InviteCreate {
            threads,
            role,
            max_uses,
            ttl_secs,
            knock,
        } => invite_create(daemon, trust, me, threads, role, max_uses, ttl_secs, knock).await,
        Rpc::InviteList => {
            let mut invites: Vec<InviteInfo> = trust
                .state
                .lock()
                .invites
                .values()
                .map(|i| InviteInfo {
                    link: None,
                    ..i.invite.info.clone()
                })
                .collect();
            invites.sort_by_key(|i| i.invite_id);
            Ok(RpcOk::Invites { invites })
        }
        Rpc::InviteRevoke { invite_id } => {
            let row = {
                let mut s = trust.state.lock();
                let i = s
                    .invites
                    .get_mut(&invite_id)
                    .ok_or_else(|| err(ErrorCode::NotFound, "no such invite"))?;
                i.invite.info.revoked = true;
                let row = i.clone();
                let knocking: Vec<_> = s
                    .knocks
                    .iter()
                    .filter(|(_, k)| k.invite_id == invite_id)
                    .map(|(p, _)| *p)
                    .collect();
                for p in &knocking {
                    s.knocks.remove(p);
                }
                (row, knocking)
            };
            trust
                .persist(vec![ProjectionOp::Trust(TrustOp::UpsertInvite(row.0))])
                .await?;
            for p in row.1 {
                daemon.close_principal(p, GoawayReason::Revoked, "the invite was revoked");
            }
            // Guests are session-scoped (SPEC §10.2): the guests this invite admitted lose
            // their sessions and keys with it. Members admitted through it stay.
            end_guests_of(daemon, trust, me, invite_id).await?;
            trust.audit(
                me,
                AuditAction::InviteRevoked,
                None,
                Some(invite_id.to_string()),
                None,
            );
            Ok(ack())
        }
        Rpc::InviteKnock {
            invite_id,
            name,
            device,
            requested_role,
        } => invite_knock(daemon, trust, me, invite_id, name, device, requested_role).await,
        Rpc::InviteAdmit {
            invite_id,
            principal_id,
            admit,
            persistent,
        } => {
            invite_admit(
                daemon,
                trust,
                me,
                invite_id,
                principal_id,
                admit,
                persistent,
            )
            .await
        }
        Rpc::MemberList { thread_id } => {
            let rows: Vec<TrustMemberRow> = {
                let s = trust.state.lock();
                Trust::live_members(&s)
                    .filter(|m| m.thread_id == thread_id)
                    .cloned()
                    .collect()
            };
            let mut members: Vec<_> = rows
                .iter()
                .map(|m| trust.member_info(m, daemon.is_online(m.principal_id)))
                .collect();
            members.sort_by_key(|m| (m.joined_ms, m.member_id));
            Ok(RpcOk::Members {
                members,
                share: Some(trust.share(thread_id)),
            })
        }
        Rpc::MemberListAll => {
            trust.refresh_usage().await;
            let rows: Vec<TrustMemberRow> = {
                let s = trust.state.lock();
                Trust::live_members(&s).cloned().collect()
            };
            let mut members: Vec<_> = rows
                .iter()
                .map(|m| trust.member_info(m, daemon.is_online(m.principal_id)))
                .collect();
            members.sort_by_key(|m| (m.thread_id, m.joined_ms, m.member_id));
            Ok(RpcOk::Members {
                members,
                share: None,
            })
        }
        Rpc::MemberSetRole { member_id, role } => {
            if role == Role::Owner {
                return Err(err(
                    ErrorCode::InvalidArgument,
                    "the owner role cannot be granted",
                ));
            }
            let row = update_member(trust, member_id, |m| m.role = role).await?;
            daemon
                .thread_events(
                    row.thread_id,
                    me,
                    vec![Event::MemberRoleChanged { member_id, role }],
                )
                .await;
            // The member's clients gate their controls on `Welcome.roles`: reconnecting gets
            // them the new role (enforcement is live either way).
            daemon.close_principal(
                row.principal_id,
                GoawayReason::Reconnect,
                "your role in a session changed",
            );
            trust.audit(
                me,
                AuditAction::RoleChanged,
                Some(row.thread_id),
                Some(member_id.to_string()),
                Some(format!("{role:?}").to_lowercase()),
            );
            Ok(ack())
        }
        Rpc::MemberRemove { member_id } => {
            let row = trust
                .member_row(member_id)
                .ok_or_else(|| err(ErrorCode::NotFound, "no such member"))?;
            remove_members(daemon, trust, me, vec![row]).await?;
            Ok(ack())
        }
        Rpc::MemberSetCap { member_id, cap } => {
            let row = update_member(trust, member_id, |m| m.cap = Some(cap)).await?;
            daemon
                .thread_events(
                    row.thread_id,
                    me,
                    vec![Event::MemberCapChanged { member_id, cap }],
                )
                .await;
            trust.audit(
                me,
                AuditAction::CapChanged,
                Some(row.thread_id),
                Some(member_id.to_string()),
                Some(cap_label(&cap)),
            );
            Ok(ack())
        }
        Rpc::MemberSetQuota { member_id, quota } => {
            let row = update_member(trust, member_id, |m| {
                m.quota = (quota != tandem_proto::Quota::default()).then_some(quota)
            })
            .await?;
            trust.audit(
                me,
                AuditAction::QuotaChanged,
                Some(row.thread_id),
                Some(member_id.to_string()),
                Some(format!(
                    "turns/h {}, tokens/day {}",
                    limit_label(quota.turns_per_hour),
                    limit_label(quota.tokens_per_day)
                )),
            );
            Ok(ack())
        }
        Rpc::ShareStop { thread_id } => share_stop(daemon, trust, me, thread_id).await,
        Rpc::SharePtyView { thread_id, allowed } => {
            let share = ShareSettings { pty_view: allowed };
            if trust.share(thread_id) == share {
                return Ok(ack());
            }
            trust
                .persist(vec![ProjectionOp::Trust(TrustOp::SetShare {
                    thread_id,
                    share,
                    at_ms: now_ms(),
                })])
                .await?;
            trust.state.lock().shares.insert(thread_id, share);
            daemon
                .thread_events(thread_id, me, vec![Event::ThreadPtyView { allowed }])
                .await;
            if !allowed {
                // Open PTY views of members end with their connection; they reconnect without
                // the grant and cannot attach again.
                for p in trust.principals_of(thread_id) {
                    daemon.close_principal(
                        p,
                        GoawayReason::Reconnect,
                        "terminal viewing was turned off",
                    );
                }
            }
            trust.audit(
                me,
                AuditAction::PtyViewChanged,
                Some(thread_id),
                None,
                Some(if allowed { "on" } else { "off" }.into()),
            );
            Ok(ack())
        }
        Rpc::AuditList {
            thread_id,
            before,
            limit,
        } => {
            let limit = limit.unwrap_or(100).clamp(1, 500);
            // Audit rows are queued without waiting; an empty batch behind them is a barrier
            // (one writer, in order), so the list includes everything recorded before it.
            let _ = daemon
                .store()
                .commit(tandem_store::CommitBatch::default())
                .await;
            let entries = daemon
                .store()
                .audit_list(thread_id, before, limit)
                .await
                .map_err(|e| err(ErrorCode::Internal, e.to_string()))?;
            let next_before = (entries.len() as u32 == limit)
                .then(|| entries.last().map(|e| e.audit_seq))
                .flatten();
            Ok(RpcOk::Audit {
                entries,
                next_before,
            })
        }
        Rpc::PresenceUpdate {
            thread_id,
            viewing_item,
            typing,
        } => {
            let peer = PresencePeer {
                principal_id: me.id,
                name: me.name.clone(),
                client: conn.client_kind(),
                viewing_item,
                typing,
                idle_since_ms: None,
            };
            let peers = trust.presence.update(thread_id, peer, now_ms());
            daemon.broadcast_presence(thread_id, peers);
            daemon.start_presence_ticker();
            Ok(ack())
        }
        other => Err(RpcError::unimplemented(&other)),
    }
}

fn ack() -> RpcOk {
    RpcOk::Ack { seq: None }
}

fn cap_label(cap: &TurnCap) -> String {
    format!(
        "mode {}, exec {}, network {}, outside writes {}",
        wire(&cap.mode),
        wire(&cap.exec),
        wire(&cap.network),
        wire(&cap.writes_outside_worktree)
    )
}

/// An enum value in an audit detail as it is on the wire (`auto-accept-edits`, `ask`).
fn wire<T: serde::Serialize>(v: &T) -> String {
    match serde_json::to_value(v) {
        Ok(serde_json::Value::String(s)) => s,
        Ok(other) => other.to_string(),
        Err(_) => "?".into(),
    }
}

fn limit_label<T: std::fmt::Display>(v: Option<T>) -> String {
    v.map_or_else(|| "unlimited".into(), |n| n.to_string())
}

fn pairing_principal(s: &PairingState) -> Option<PrincipalId> {
    match s {
        PairingState::Offered => None,
        PairingState::Connected { principal, .. } | PairingState::Claimed { principal, .. } => {
            Some(*principal)
        }
    }
}

/// What a link needs: routes (direct, then relay), daemon id and key, display name.
struct LinkBase {
    /// `relay.url`, or empty without a relay.
    relay: String,
    /// Every route, in default priority order (M5 §15).
    routes: Vec<tandem_proto::RouteHint>,
    daemon_id: String,
    dk: String,
    name: String,
    guest_origin: Option<String>,
}

async fn link_base(daemon: &Daemon, trust: &Trust) -> Result<LinkBase, RpcError> {
    let identity = trust.identity.clone().ok_or_else(|| {
        err(
            ErrorCode::Unavailable,
            "this daemon has no identity keys, so it cannot make links",
        )
    })?;
    let settings = daemon
        .store()
        .settings(SettingsScope::Daemon)
        .await
        .map_err(|e| err(ErrorCode::Internal, e.to_string()))?;
    let get = |k: &str| {
        settings
            .get(k)
            .and_then(|v| v.as_str())
            .map(str::to_owned)
            .filter(|s| !s.trim().is_empty())
    };
    let relay = get("relay.url");
    let mut routes = crate::direct::direct_routes(daemon);
    if let Some(url) = &relay {
        routes.push(crate::direct::relay_route(url));
    }
    if routes.is_empty() {
        return Err(err(
            ErrorCode::Conflict,
            "no route to this daemon: turn on direct connections (network.direct.enabled) or set relay.url",
        ));
    }
    let name = get("share.daemon_name").unwrap_or_else(|| {
        let user = std::env::var("USER").unwrap_or_else(|_| "tandem".into());
        format!("{user}'s tandem")
    });
    Ok(LinkBase {
        relay: relay.unwrap_or_default(),
        routes,
        daemon_id: identity.daemon_id().to_owned(),
        dk: BASE64URL_NOPAD.encode(&identity.x25519_public()),
        name,
        guest_origin: get("share.guest_origin"),
    })
}

fn nonce16() -> Result<[u8; 16], RpcError> {
    let mut n = [0u8; 16];
    n.copy_from_slice(&random32()?[..16]);
    Ok(n)
}

fn encode_link<T: serde::Serialize>(v: &T) -> String {
    BASE64URL_NOPAD.encode(&serde_json::to_vec(v).expect("links are plain data"))
}

async fn pairing_start(
    daemon: &Daemon,
    trust: &Trust,
    name_hint: Option<String>,
) -> Result<RpcOk, RpcError> {
    let name_hint = name_hint
        .map(|n| names::validate_name(&n).map_err(|m| err(ErrorCode::InvalidArgument, m)))
        .transpose()?;
    let base = link_base(daemon, trust).await?;
    let identity = trust.identity.clone().expect("checked by link_base");
    let pairing_id = PairingId::new();
    let secret = random32()?;
    let psk = tandem_wire::derive_psk(&secret, &PskRef::Pairing(pairing_id.to_string()));
    let expires_ms = now_ms() + PAIRING_TTL.as_millis() as u64;
    let grant = crate::relay::mint_grant(
        &*identity,
        GrantKind::Pairing,
        &pairing_id.to_string(),
        expires_ms / 1000,
        nonce16()?,
    );
    let link = format!(
        "tandem://pair#{}",
        encode_link(&PairingLink {
            v: 1,
            relay: base.relay,
            d: base.daemon_id,
            dk: base.dk,
            p: pairing_id.to_string(),
            s: BASE64URL_NOPAD.encode(&secret),
            g: grant,
            n: base.name,
            r: base.routes,
        })
    );
    {
        let mut s = trust.state.lock();
        let now = now_ms();
        s.pairings
            .retain(|_, p| p.expires_ms > now || matches!(p.state, PairingState::Claimed { .. }));
        s.pairings.insert(
            pairing_id,
            Pairing {
                psk,
                expires_ms,
                name_hint,
                state: PairingState::Offered,
            },
        );
    }
    // Expire it on time even if nobody asks again.
    let d = daemon.clone();
    tokio::spawn(async move {
        tokio::time::sleep(PAIRING_TTL).await;
        let dir = d.trust();
        let Some(trust) = dir.concrete() else { return };
        let gone = {
            let mut s = trust.state.lock();
            match s.pairings.get(&pairing_id) {
                Some(p) if p.expires_ms <= now_ms() => {
                    let p = s.pairings.remove(&pairing_id);
                    if let Some(pid) = p.as_ref().and_then(|p| pairing_principal(&p.state)) {
                        s.pending.remove(&pid);
                    }
                    p
                }
                _ => None,
            }
        };
        if let Some(p) = gone {
            if let Some(pid) = pairing_principal(&p.state) {
                d.close_principal(pid, GoawayReason::Revoked, "the pairing expired");
            }
            d.shell_publish(ShellChange::PairingResolved {
                pairing_id,
                state: EnrollState::Expired,
            });
        }
    });
    Ok(RpcOk::PairingOffer {
        offer: PairingOffer {
            pairing_id,
            link,
            expires_ms,
        },
    })
}

fn validate_device(device: DeviceInfo) -> Result<DeviceInfo, RpcError> {
    let name =
        names::validate_name(&device.name).map_err(|m| err(ErrorCode::InvalidArgument, m))?;
    let platform: String = device
        .platform
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .take(32)
        .collect();
    Ok(DeviceInfo {
        name,
        platform,
        ..device
    })
}

fn pairing_claim(
    daemon: &Daemon,
    trust: &Trust,
    me: &Principal,
    pairing_id: PairingId,
    device: DeviceInfo,
) -> Result<RpcOk, RpcError> {
    if me.kind != PrincipalKind::Pending {
        return Err(err(
            ErrorCode::InvalidArgument,
            "this connection is already enrolled",
        ));
    }
    let device = validate_device(device)?;
    let rec = trust.pending(me.id);
    if !matches!(rec.as_ref().map(|r| &r.via), Some(PendingVia::Pairing(p)) if *p == pairing_id) {
        return Err(err(
            ErrorCode::Forbidden,
            "this connection did not open that pairing",
        ));
    }
    let request = {
        let mut s = trust.state.lock();
        let p = s
            .pairings
            .get_mut(&pairing_id)
            .ok_or_else(|| err(ErrorCode::NotFound, "the pairing expired"))?;
        if p.expires_ms <= now_ms() {
            return Err(err(ErrorCode::NotFound, "the pairing expired"));
        }
        let (remote_static, handshake_hash) = match &p.state {
            PairingState::Connected {
                principal,
                remote_static,
                handshake_hash,
            } if *principal == me.id => (*remote_static, handshake_hash.clone()),
            PairingState::Claimed { principal, .. } if *principal == me.id => {
                return Ok(RpcOk::Enroll {
                    state: EnrollState::AwaitingConfirmation,
                });
            }
            _ => {
                return Err(err(
                    ErrorCode::Forbidden,
                    "this pairing belongs to another connection",
                ));
            }
        };
        let at_ms = now_ms();
        p.state = PairingState::Claimed {
            principal: me.id,
            remote_static,
            handshake_hash,
            device: device.clone(),
        };
        PairingRequest {
            pairing_id,
            device,
            key_fingerprint: key_fingerprint(&remote_static),
            at_ms,
        }
    };
    daemon.shell_publish(ShellChange::PairingPending { request });
    Ok(RpcOk::Enroll {
        state: trust
            .enroll_state_for_pairing(pairing_id)
            .unwrap_or(EnrollState::AwaitingConfirmation),
    })
}

/// SAS codes compare without separators, case-insensitively, with Crockford's look-alikes.
fn normalize_sas(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| match c.to_ascii_uppercase() {
            'O' => '0',
            'I' | 'L' => '1',
            c => c,
        })
        .collect()
}

async fn pairing_confirm(
    daemon: &Daemon,
    trust: &Trust,
    me: &Principal,
    pairing_id: PairingId,
    sas: &str,
) -> Result<RpcOk, RpcError> {
    let (pending, remote_static, hash, device) = {
        let s = trust.state.lock();
        let p = s
            .pairings
            .get(&pairing_id)
            .ok_or_else(|| err(ErrorCode::NotFound, "no such pairing"))?;
        match &p.state {
            PairingState::Claimed {
                principal,
                remote_static,
                handshake_hash,
                device,
                ..
            } => (
                *principal,
                *remote_static,
                handshake_hash.clone(),
                device.clone(),
            ),
            _ => {
                return Err(err(
                    ErrorCode::Conflict,
                    "no device has claimed this pairing yet",
                ));
            }
        }
    };
    let expected = tandem_wire::sas_code(&hash);
    let typed = normalize_sas(sas);
    let ok = {
        use subtle_eq::ct_eq;
        ct_eq(typed.as_bytes(), normalize_sas(&expected).as_bytes())
    };
    // One try: a wrong code ends the pairing (the link is single use), so nobody can guess.
    {
        let mut s = trust.state.lock();
        s.pairings.remove(&pairing_id);
        s.pending.remove(&pending);
    }
    if !ok {
        trust.audit(
            me,
            AuditAction::PairingRefused,
            None,
            Some(pairing_id.to_string()),
            Some("the code did not match".into()),
        );
        daemon.close_principal(
            pending,
            GoawayReason::Revoked,
            "the code did not match; start the pairing again",
        );
        daemon.shell_publish(ShellChange::PairingResolved {
            pairing_id,
            state: EnrollState::Refused,
        });
        return Err(err(
            ErrorCode::InvalidArgument,
            "the code does not match the one on the new device; the pairing was cancelled",
        ));
    }
    let principal = Principal {
        id: PrincipalId::new(),
        kind: PrincipalKind::OwnerDevice,
        name: device.name.clone(),
    };
    let new = trust
        .enroll(principal, device, remote_static, None, &[], None)
        .await?;
    trust.audit(
        me,
        AuditAction::DeviceEnrolled,
        None,
        Some(new.device.device_id.to_string()),
        Some(new.device.info.name.clone()),
    );
    daemon.shell_publish(ShellChange::DeviceUpsert {
        device: new.device.clone(),
    });
    daemon.shell_publish(ShellChange::PairingResolved {
        pairing_id,
        state: EnrollState::Admitted,
    });
    daemon.enrolled(pending, new.enrollment);
    Ok(ack())
}

async fn device_revoke(
    daemon: &Daemon,
    trust: &Trust,
    me: &Principal,
    device_id: tandem_proto::DeviceId,
) -> Result<(), RpcError> {
    let at_ms = now_ms();
    let principal = {
        let mut s = trust.state.lock();
        let d = s
            .devices
            .get_mut(&device_id)
            .filter(|d| d.revoked_ms.is_none())
            .ok_or_else(|| err(ErrorCode::NotFound, "no such device"))?;
        d.revoked_ms = Some(at_ms);
        d.principal_id
    };
    trust
        .persist(vec![ProjectionOp::Trust(TrustOp::RevokeDevice {
            device_id,
            at_ms,
        })])
        .await?;
    daemon.close_principal(
        principal,
        GoawayReason::Revoked,
        "this device was removed by the owner",
    );
    trust.presence_remove(daemon, principal);
    crate::relay::push::forget_device(daemon, device_id);
    daemon.shell_publish(ShellChange::DeviceRemoved { device_id });
    trust.audit(
        me,
        AuditAction::DeviceRevoked,
        None,
        Some(device_id.to_string()),
        None,
    );
    Ok(())
}

/// Whether every category `narrow` allows is one `wide` allows too.
pub(crate) fn role_within(narrow: Role, wide: Role) -> bool {
    use ActionCategory::*;
    [
        Read,
        Presence,
        Comment,
        Prompt,
        Control,
        AnswerInput,
        Approve,
        GitRead,
        GitWrite,
        TerminalRead,
        TerminalWrite,
        Forward,
        ThreadManage,
    ]
    .iter()
    .all(|c| !c.allowed_for(narrow) || c.allowed_for(wide))
}

#[allow(clippy::too_many_arguments)]
async fn invite_create(
    daemon: &Daemon,
    trust: &Trust,
    me: &Principal,
    threads: Vec<ThreadId>,
    role: Role,
    max_uses: u32,
    ttl_secs: u32,
    knock: bool,
) -> Result<RpcOk, RpcError> {
    let mut threads = threads;
    threads.sort();
    threads.dedup();
    if threads.is_empty() || threads.len() > 50 {
        return Err(err(
            ErrorCode::InvalidArgument,
            "an invite names 1 to 50 sessions",
        ));
    }
    if role == Role::Owner {
        return Err(err(
            ErrorCode::InvalidArgument,
            "nobody can be invited as owner",
        ));
    }
    if !knock && matches!(role, Role::Driver | Role::Approver) {
        return Err(err(
            ErrorCode::InvalidArgument,
            "driver and approver invites need the owner to admit each knock",
        ));
    }
    for t in &threads {
        let known = daemon
            .store()
            .thread_exists(*t)
            .await
            .map_err(|e| err(ErrorCode::Internal, e.to_string()))?;
        if !known {
            return Err(err(ErrorCode::NotFound, format!("no such session {t}")));
        }
    }
    let max_uses = match max_uses {
        0 => 1,
        n => n.min(INVITE_MAX_USES),
    };
    let ttl = match ttl_secs {
        0 => INVITE_DEFAULT_TTL_SECS,
        n => n.min(INVITE_MAX_TTL_SECS),
    };
    let base = link_base(daemon, trust).await?;
    let identity = trust.identity.clone().expect("checked by link_base");
    let invite_id = InviteId::new();
    let secret = random32()?;
    let psk = tandem_wire::derive_psk(&secret, &PskRef::Invite(invite_id.to_string()));
    let expires_ms = now_ms() + u64::from(ttl) * 1000;
    let grant = crate::relay::mint_grant(
        &*identity,
        GrantKind::Invite,
        &invite_id.to_string(),
        expires_ms / 1000,
        nonce16()?,
    );
    let payload = encode_link(&InviteLink {
        v: 1,
        relay: base.relay,
        d: base.daemon_id,
        dk: base.dk,
        i: invite_id.to_string(),
        s: BASE64URL_NOPAD.encode(&secret),
        g: grant,
        n: base.name,
        role,
        exp: expires_ms / 1000,
        r: base.routes,
    });
    let link = match base.guest_origin {
        Some(origin) => format!("{}/j#{payload}", origin.trim_end_matches('/')),
        None => format!("tandem://join#{payload}"),
    };
    let info = InviteInfo {
        invite_id,
        threads,
        role,
        max_uses,
        uses: 0,
        expires_ms,
        knock,
        revoked: false,
        link: None,
    };
    let row = TrustInviteRow {
        invite: InviteRow {
            info: info.clone(),
            created_by: me.id,
            secret_hash: sha256(&secret),
        },
        psk,
    };
    trust
        .persist(vec![ProjectionOp::Trust(TrustOp::UpsertInvite(
            row.clone(),
        ))])
        .await?;
    trust.state.lock().invites.insert(invite_id, row);
    trust.audit(
        me,
        AuditAction::InviteCreated,
        info.threads.first().copied(),
        Some(invite_id.to_string()),
        Some(format!(
            "{} session(s), {role:?}, {max_uses} use(s), knock {}",
            info.threads.len(),
            if knock { "on" } else { "off" }
        )),
    );
    Ok(RpcOk::Invite {
        invite: InviteInfo {
            link: Some(link),
            ..info
        },
    })
}

async fn invite_knock(
    daemon: &Daemon,
    trust: &Trust,
    me: &Principal,
    invite_id: InviteId,
    name: String,
    device: DeviceInfo,
    requested_role: Option<Role>,
) -> Result<RpcOk, RpcError> {
    if me.kind != PrincipalKind::Pending {
        return Err(err(
            ErrorCode::InvalidArgument,
            "this connection is already enrolled",
        ));
    }
    let name = names::validate_name(&name).map_err(|m| err(ErrorCode::InvalidArgument, m))?;
    let device = validate_device(device)?;
    let rec = trust.pending(me.id);
    let Some(rec) = rec.filter(|r| matches!(r.via, PendingVia::Invite(i) if i == invite_id)) else {
        return Err(err(
            ErrorCode::Forbidden,
            "this connection did not open that invite",
        ));
    };
    let info = trust
        .state
        .lock()
        .invites
        .get(&invite_id)
        .map(|i| i.invite.info.clone())
        .ok_or_else(|| err(ErrorCode::NotFound, "no such invite"))?;
    if info.revoked || info.expires_ms <= now_ms() {
        return Err(err(
            ErrorCode::NotFound,
            "the invite expired or was revoked",
        ));
    }
    // The role comes from the daemon's record; a client may only ask for less.
    let role = match requested_role {
        None => info.role,
        Some(r) if r != Role::Owner && role_within(r, info.role) => r,
        Some(r) => {
            trust.audit(
                me,
                AuditAction::Forbidden,
                info.threads.first().copied(),
                Some(invite_id.to_string()),
                Some(format!("asked for {r:?} on a {:?} invite", info.role)),
            );
            return Err(err(
                ErrorCode::Forbidden,
                "the invite does not grant that role",
            ));
        }
    };
    let knock = KnockRec {
        invite_id,
        name: name.clone(),
        role,
        device: device.clone(),
        remote_static: rec.remote_static,
        at_ms: now_ms(),
    };
    if info.knock {
        let msg = Knock {
            invite_id,
            principal_id: me.id,
            name: name.clone(),
            requested_role: role,
            at_ms: knock.at_ms,
            device: Some(device),
            key_fingerprint: Some(key_fingerprint(&rec.remote_static)),
        };
        trust.state.lock().knocks.insert(me.id, knock);
        // Owners who connect later get it too (`Trust::pending_knocks`, from `welcome`).
        for c in daemon.owner_conns() {
            daemon.push_direct(&c, ServerMsg::Knock(msg.clone()));
        }
        trust.audit(
            &Principal {
                name: name.clone(),
                ..me.clone()
            },
            AuditAction::Knocked,
            info.threads.first().copied(),
            Some(invite_id.to_string()),
            Some(format!("{role:?}").to_lowercase()),
        );
        return Ok(RpcOk::Enroll {
            state: EnrollState::AwaitingOwner,
        });
    }
    // Knock off: admitted at once, as a guest of this invite.
    admit(
        daemon,
        trust,
        me,
        me.id,
        knock,
        &info,
        false,
        PrincipalKind::Guest,
    )
    .await?;
    Ok(RpcOk::Enroll {
        state: EnrollState::Admitted,
    })
}

#[allow(clippy::too_many_arguments)]
async fn invite_admit(
    daemon: &Daemon,
    trust: &Trust,
    me: &Principal,
    invite_id: InviteId,
    principal_id: PrincipalId,
    admit_it: bool,
    persistent: bool,
) -> Result<RpcOk, RpcError> {
    let knock = {
        let mut s = trust.state.lock();
        match s.knocks.get(&principal_id) {
            Some(k) if k.invite_id == invite_id => s.knocks.remove(&principal_id),
            _ => None,
        }
    };
    let Some(knock) = knock else {
        return Err(err(
            ErrorCode::NotFound,
            "no such knock (it was answered, or the guest left)",
        ));
    };
    let info = trust
        .state
        .lock()
        .invites
        .get(&invite_id)
        .map(|i| i.invite.info.clone())
        .ok_or_else(|| err(ErrorCode::NotFound, "no such invite"))?;
    if !admit_it {
        trust.state.lock().pending.remove(&principal_id);
        daemon.close_principal(
            principal_id,
            GoawayReason::Revoked,
            "the owner declined the request",
        );
        trust.audit(
            me,
            AuditAction::Refused,
            info.threads.first().copied(),
            Some(knock.name.clone()),
            None,
        );
        return Ok(ack());
    }
    if info.revoked || info.expires_ms <= now_ms() {
        daemon.close_principal(principal_id, GoawayReason::Revoked, "the invite expired");
        return Err(err(
            ErrorCode::NotFound,
            "the invite expired or was revoked",
        ));
    }
    let kind = if persistent {
        PrincipalKind::Member
    } else {
        PrincipalKind::Guest
    };
    admit(
        daemon,
        trust,
        me,
        principal_id,
        knock,
        &info,
        persistent,
        kind,
    )
    .await?;
    Ok(ack())
}

/// Enrolls a knock's key as a member (persistent) or guest (ends with the invite), adds it to
/// the invite's sessions, and hands the pending connection its enrollment.
#[allow(clippy::too_many_arguments)]
async fn admit(
    daemon: &Daemon,
    trust: &Trust,
    by: &Principal,
    pending: PrincipalId,
    knock: KnockRec,
    info: &InviteInfo,
    persistent: bool,
    kind: PrincipalKind,
) -> Result<(), RpcError> {
    let principal = Principal {
        id: PrincipalId::new(),
        kind,
        name: knock.name.clone(),
    };
    let expires = (!persistent).then_some(info.expires_ms);
    let threads: Vec<(ThreadId, Role)> = info.threads.iter().map(|t| (*t, knock.role)).collect();
    let new = trust
        .enroll(
            principal.clone(),
            knock.device,
            knock.remote_static,
            expires,
            &threads,
            (!persistent).then_some(info.invite_id),
        )
        .await?;
    trust.state.lock().pending.remove(&pending);
    for m in &new.members {
        daemon
            .thread_events(
                m.thread_id,
                by,
                vec![Event::MemberJoined {
                    member_id: m.member_id,
                    principal: principal.clone(),
                    role: m.role,
                }],
            )
            .await;
        trust.audit(
            by,
            if by.id == pending {
                AuditAction::Joined
            } else {
                AuditAction::Admitted
            },
            Some(m.thread_id),
            Some(m.member_id.to_string()),
            Some(format!(
                "{} as {:?} ({})",
                principal.name,
                m.role,
                if persistent { "member" } else { "guest" }
            )),
        );
    }
    daemon.shell_publish(ShellChange::DeviceUpsert {
        device: new.device.clone(),
    });
    daemon.enrolled(pending, new.enrollment);
    Ok(())
}

async fn update_member(
    trust: &Trust,
    member_id: MemberId,
    f: impl FnOnce(&mut TrustMemberRow),
) -> Result<TrustMemberRow, RpcError> {
    let mut row = trust
        .member_row(member_id)
        .ok_or_else(|| err(ErrorCode::NotFound, "no such member"))?;
    f(&mut row);
    trust
        .persist(vec![ProjectionOp::Trust(TrustOp::UpsertMember(
            row.clone(),
        ))])
        .await?;
    trust.state.lock().members.insert(member_id, row.clone());
    Ok(row)
}

/// Ends memberships: `member.left` on each session, their streams there stop, and a principal
/// left with no session loses its keys and connections.
async fn remove_members(
    daemon: &Daemon,
    trust: &Trust,
    by: &Principal,
    rows: Vec<TrustMemberRow>,
) -> Result<(), RpcError> {
    if rows.is_empty() {
        return Ok(());
    }
    let at_ms = now_ms();
    let removed: Vec<TrustMemberRow> = rows
        .into_iter()
        .map(|m| TrustMemberRow {
            removed_ms: Some(at_ms),
            ..m
        })
        .collect();
    trust
        .persist(
            removed
                .iter()
                .map(|m| ProjectionOp::Trust(TrustOp::UpsertMember(m.clone())))
                .collect(),
        )
        .await?;
    {
        let mut s = trust.state.lock();
        for m in &removed {
            s.members.insert(m.member_id, m.clone());
        }
    }
    let mut principals: Vec<PrincipalId> = Vec::new();
    for m in &removed {
        daemon
            .thread_events(
                m.thread_id,
                by,
                vec![Event::MemberLeft {
                    member_id: m.member_id,
                }],
            )
            .await;
        daemon.evict(m.principal_id, m.thread_id);
        trust.audit(
            by,
            AuditAction::Left,
            Some(m.thread_id),
            Some(m.member_id.to_string()),
            None,
        );
        if !principals.contains(&m.principal_id) {
            principals.push(m.principal_id);
        }
    }
    for p in principals {
        trust.presence_remove(daemon, p);
        if trust.threads_of(p).is_empty() {
            let devices: Vec<_> = trust
                .state
                .lock()
                .devices
                .values()
                .filter(|d| d.principal_id == p && d.revoked_ms.is_none())
                .map(|d| d.device_id)
                .collect();
            for d in devices {
                if let Some(r) = trust.state.lock().devices.get_mut(&d) {
                    r.revoked_ms = Some(at_ms);
                }
                trust
                    .persist(vec![ProjectionOp::Trust(TrustOp::RevokeDevice {
                        device_id: d,
                        at_ms,
                    })])
                    .await?;
                daemon.shell_publish(ShellChange::DeviceRemoved { device_id: d });
            }
            daemon.close_principal(
                p,
                GoawayReason::Revoked,
                "you were removed from the session",
            );
        }
    }
    Ok(())
}

async fn share_stop(
    daemon: &Daemon,
    trust: &Trust,
    me: &Principal,
    thread_id: ThreadId,
) -> Result<RpcOk, RpcError> {
    let (rows, invites, knocks) = {
        let mut s = trust.state.lock();
        let rows: Vec<_> = Trust::live_members(&s)
            .filter(|m| m.thread_id == thread_id)
            .cloned()
            .collect();
        let mut invites = Vec::new();
        for i in s.invites.values_mut() {
            if i.invite.info.threads.contains(&thread_id) && !i.invite.info.revoked {
                i.invite.info.revoked = true;
                invites.push(i.clone());
            }
        }
        let ids: Vec<InviteId> = invites.iter().map(|i| i.invite.info.invite_id).collect();
        let knocks: Vec<PrincipalId> = s
            .knocks
            .iter()
            .filter(|(_, k)| ids.contains(&k.invite_id))
            .map(|(p, _)| *p)
            .collect();
        for p in &knocks {
            s.knocks.remove(p);
        }
        (rows, invites, knocks)
    };
    if !invites.is_empty() {
        trust
            .persist(
                invites
                    .into_iter()
                    .map(|i| ProjectionOp::Trust(TrustOp::UpsertInvite(i)))
                    .collect(),
            )
            .await?;
    }
    for p in knocks {
        daemon.close_principal(p, GoawayReason::Revoked, "the owner stopped sharing");
    }
    remove_members(daemon, trust, me, rows).await?;
    trust.audit(me, AuditAction::SharingStopped, Some(thread_id), None, None);
    Ok(ack())
}

/// Ends every guest the invite admitted: their memberships go (as `share.stop` does), their
/// keys are revoked and their connections closed.
async fn end_guests_of(
    daemon: &Daemon,
    trust: &Trust,
    me: &Principal,
    invite_id: InviteId,
) -> Result<(), RpcError> {
    let (guests, rows) = {
        let s = trust.state.lock();
        let guests: Vec<PrincipalId> = s
            .devices
            .values()
            .filter(|d| d.invite_id == Some(invite_id) && d.revoked_ms.is_none())
            .map(|d| d.principal_id)
            .collect();
        let rows: Vec<_> = Trust::live_members(&s)
            .filter(|m| guests.contains(&m.principal_id))
            .cloned()
            .collect();
        (guests, rows)
    };
    remove_members(daemon, trust, me, rows).await?;
    // Keys whose memberships were already gone.
    let at_ms = now_ms();
    let left: Vec<_> = trust
        .state
        .lock()
        .devices
        .values()
        .filter(|d| d.invite_id == Some(invite_id) && d.revoked_ms.is_none())
        .map(|d| d.device_id)
        .collect();
    for d in left {
        if let Some(r) = trust.state.lock().devices.get_mut(&d) {
            r.revoked_ms = Some(at_ms);
        }
        trust
            .persist(vec![ProjectionOp::Trust(TrustOp::RevokeDevice {
                device_id: d,
                at_ms,
            })])
            .await?;
        daemon.shell_publish(ShellChange::DeviceRemoved { device_id: d });
    }
    for p in guests {
        daemon.close_principal(p, GoawayReason::Revoked, "the invite was revoked");
    }
    Ok(())
}

/// Constant-time byte comparison (SAS codes).
mod subtle_eq {
    pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
        if a.len() != b.len() {
            return false;
        }
        a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_narrow_only() {
        assert!(role_within(Role::Viewer, Role::Driver));
        assert!(role_within(Role::Commenter, Role::Approver));
        assert!(role_within(Role::Driver, Role::Driver));
        assert!(!role_within(Role::Driver, Role::Viewer));
        assert!(!role_within(Role::Approver, Role::Driver), "not a subset");
        assert!(!role_within(Role::Driver, Role::Approver));
        assert!(!role_within(Role::Commenter, Role::Viewer));
    }

    #[test]
    fn sas_normalizes() {
        assert_eq!(normalize_sas("ab-1o il"), "AB1011");
        assert!(subtle_eq::ct_eq(b"ABC", b"ABC"));
        assert!(!subtle_eq::ct_eq(b"ABC", b"ABD"));
        assert!(!subtle_eq::ct_eq(b"ABC", b"AB"));
    }
}
