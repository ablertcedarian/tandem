//! The single writer: one OS thread, one connection, group commit.
//!
//! Batches queue on a channel. The writer takes the first, then drains whatever else is already
//! queued (up to `max_batches_per_tx`, or until `max_group_wait_us` has passed) into one
//! `BEGIN IMMEDIATE` transaction. It never idles waiting for more: a lone commit should not pay
//! the group window, and under load batches pile up behind the running commit anyway, which is
//! where grouping pays. Each batch runs inside its own savepoint, so one bad batch (a seq gap, a
//! duplicate op) fails alone without poisoning the rest of its group.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossbeam_channel::{Receiver, Sender};
use rusqlite::{Connection, TransactionBehavior, params};
use tandem_proto::{ItemStatus, SettingsScope, codec};
use tokio::sync::oneshot;

use crate::codes::{self, Code, effect_status, receipt_status, run_status, settings_scope};
use crate::rows::{AccountMeta, ItemMetaRow, RunMeta, ThreadMeta, json, ms, opt_ms};
use crate::{
    CommitBatch, CommitOutcome, ProjectionOp, Receipt, Shared, StoreError, StoreOptions, checkpoint,
};

/// Hot writer lookups, named for the plan tests.
pub const HEAD_SEQ: &str = "SELECT coalesce(max(seq), 0) FROM events WHERE thread_id = ?1";
pub const DELETE_CHUNKS: &str = "DELETE FROM item_chunks WHERE item_id = ?1";

#[derive(Debug)]
pub struct Job {
    pub batch: CommitBatch,
    pub reply: oneshot::Sender<Result<CommitOutcome, StoreError>>,
}

/// Process-bound effects belong to processes that died with the previous daemon: retire them
/// rather than replay them (SPEC §4.4). Leases held by the dead process lapse.
pub fn retire_process_bound(conn: &Connection) -> Result<usize, StoreError> {
    let retired = conn.execute(
        "UPDATE outbox SET status = ?1, lease_until_ms = NULL \
         WHERE process_bound = 1 AND status IN (?2, ?3)",
        params![
            effect_status::RETIRED,
            effect_status::PENDING,
            effect_status::LEASED
        ],
    )?;
    conn.execute(
        "UPDATE outbox SET status = ?1, lease_until_ms = NULL WHERE status = ?2",
        params![effect_status::PENDING, effect_status::LEASED],
    )?;
    if retired > 0 {
        tracing::info!(
            retired,
            "retired process-bound effects from the previous run"
        );
    }
    Ok(retired)
}

pub fn spawn(
    mut conn: Connection,
    rx: Receiver<Job>,
    options: StoreOptions,
    shared: Arc<Shared>,
    checkpoints: Sender<checkpoint::Request>,
) -> std::io::Result<JoinHandle<()>> {
    conn.set_prepared_statement_cache_capacity(64);
    // Statement journals (one per savepoint) stay in memory instead of spilling to a temp
    // file, which would add a write for every page a batch modifies twice.
    conn.pragma_update(None, "temp_store", "MEMORY")
        .map_err(std::io::Error::other)?;
    let hook_shared = shared.clone();
    // Reports the WAL's frame count after every commit so the checkpointer can react to size,
    // not only to its timer.
    conn.wal_hook(Some(move |_: &mut rusqlite::hooks::Wal, frames: i32| {
        let frames = frames.max(0) as u64;
        let before = hook_shared.wal_frames.swap(frames, Ordering::Relaxed);
        if frames < before {
            // The WAL restarted from its start: the size trigger counts from zero again.
            hook_shared
                .nudge_at
                .store(checkpoint::CHECKPOINT_PAGES, Ordering::Relaxed);
        }
        if frames >= hook_shared.nudge_at.load(Ordering::Relaxed)
            && !hook_shared.nudged.swap(true, Ordering::Relaxed)
        {
            let _ = checkpoints.send(checkpoint::Request::Nudge);
        }
        Ok(())
    }))
    .map_err(std::io::Error::other)?;
    std::thread::Builder::new()
        .name("tandem-store-writer".into())
        .spawn(move || {
            crate::record_tid(&shared.io_tids[0]);
            run(conn, rx, &options, &shared);
        })
}

fn run(mut conn: Connection, rx: Receiver<Job>, options: &StoreOptions, shared: &Shared) {
    let max_batches = options.max_batches_per_tx.max(1);
    let window = Duration::from_micros(options.max_group_wait_us);
    let mut group = Vec::with_capacity(max_batches);
    while let Ok(first) = rx.recv() {
        let deadline = Instant::now() + window;
        group.push(first);
        while group.len() < max_batches && Instant::now() < deadline {
            match rx.try_recv() {
                Ok(job) => group.push(job),
                Err(_) => break,
            }
        }
        shared
            .batches
            .fetch_add(group.len() as u64, Ordering::Relaxed);
        commit_group(&mut conn, &mut group);
        shared.groups.fetch_add(1, Ordering::Relaxed);
    }
}

fn commit_group(conn: &mut Connection, group: &mut Vec<Job>) {
    let now = now_ms();
    let mut results = Vec::with_capacity(group.len());
    let committed = (|| -> Result<(), StoreError> {
        let mut tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let [job] = group.as_slice() {
            // Alone in its group: the transaction itself isolates the batch, and skipping the
            // savepoint spares the statement journal copies of pages it frees and reuses.
            let result = apply(&tx, &job.batch, now);
            let failed = result.is_err();
            results.push(result);
            if failed {
                tx.rollback()?;
                return Ok(());
            }
        } else {
            for job in group.iter() {
                let mut sp = tx.savepoint()?;
                let result = apply(&sp, &job.batch, now);
                if result.is_ok() {
                    sp.commit()?;
                } else {
                    sp.rollback()?;
                }
                results.push(result);
            }
        }
        tx.commit()?;
        Ok(())
    })();
    if let Err(e) = committed {
        tracing::error!(error = %e, batches = group.len(), "group commit failed");
        let text = e.to_string();
        results = group
            .iter()
            .map(|_| Err(StoreError::GroupFailed(text.clone())))
            .collect();
    }
    for (job, result) in group.drain(..).zip(results) {
        // A dropped receiver just means the caller stopped waiting.
        let _ = job.reply.send(result);
    }
}

fn apply(conn: &Connection, batch: &CommitBatch, now: u64) -> Result<CommitOutcome, StoreError> {
    if let Some(r) = &batch.receipt
        && let Some(existing) = crate::reader::receipt(conn, r.principal_id, r.op_id)?
    {
        return Err(StoreError::DuplicateOp(Box::new(existing)));
    }

    for chunk in &batch.chunks {
        conn.prepare_cached(
            "INSERT OR IGNORE INTO item_chunks(item_id, byte_offset, text) VALUES (?1, ?2, ?3)",
        )?
        .execute(params![
            chunk.item_id.to_bytes(),
            ms(chunk.offset),
            chunk.text
        ])?;
    }

    // Chunks of items finished in this batch go first, so the pages they free are reused by
    // the final row or blob in the same transaction instead of growing the file.
    let finished: HashSet<_> = batch
        .projection_ops
        .iter()
        .filter_map(|op| match op {
            ProjectionOp::DeleteChunks { item_id } => Some(*item_id),
            ProjectionOp::PutItem(row) if row.item.status != ItemStatus::InProgress => {
                Some(row.item.item_id)
            }
            _ => None,
        })
        .collect();
    for item_id in &finished {
        conn.prepare_cached(DELETE_CHUNKS)?
            .execute([item_id.to_bytes()])?;
    }

    for blob in &batch.blobs {
        conn.prepare_cached(
            "INSERT OR IGNORE INTO blobs(hash, zstd, raw_len, in_file) VALUES (?1, ?2, ?3, ?4)",
        )?
        .execute(params![
            blob.hash,
            blob.zstd,
            ms(blob.raw_len),
            blob.in_file
        ])?;
    }

    let mut outcome = CommitOutcome {
        head_seq: None,
        last_gseq: None,
    };
    if !batch.events.is_empty() {
        let thread = batch
            .thread_id
            .ok_or_else(|| StoreError::Invalid("events without a thread_id".into()))?;
        let head: i64 = conn
            .prepare_cached(HEAD_SEQ)?
            .query_row([thread.to_bytes()], |r| r.get(0))?;
        for (expected, env) in (head as u64 + 1..).zip(&batch.events) {
            if env.thread_id != thread {
                return Err(StoreError::Invalid(format!(
                    "event for {} in a batch for {thread}",
                    env.thread_id
                )));
            }
            if env.seq.0 != expected {
                return Err(StoreError::SeqGap {
                    thread,
                    expected,
                    got: env.seq.0,
                });
            }
            let payload =
                codec::encode(env).map_err(|e| StoreError::Invalid(format!("event: {e}")))?;
            conn.prepare_cached(
                "INSERT INTO events(thread_id, seq, kind, item_id, op_id, principal_id, at_ms, \
                 payload) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?
            .execute(params![
                thread.to_bytes(),
                ms(env.seq.0),
                codes::event_kind(&env.event),
                env.event.item_id().map(|i| i.to_bytes()),
                env.op_id.map(|o| o.to_bytes()),
                env.author.as_ref().map(|a| a.principal.to_bytes()),
                ms(env.at_ms),
                payload,
            ])?;
        }
        outcome.head_seq = batch.events.last().map(|e| e.seq);
        outcome.last_gseq = Some(conn.last_insert_rowid() as u64);
    }

    for op in &batch.projection_ops {
        apply_op(conn, op, now)?;
    }

    if let Some(r) = &batch.receipt {
        insert_receipt(conn, r)?;
    }

    for e in &batch.effects {
        conn.prepare_cached(
            "INSERT INTO outbox(effect_id, thread_id, kind, process_bound, status, available_ms, \
             payload) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?
        .execute(params![
            e.effect_id,
            e.thread_id.to_bytes(),
            e.kind,
            e.process_bound,
            effect_status::PENDING,
            ms(e.available_ms),
            e.payload,
        ])?;
    }
    // `threads.head_seq` is not advanced here: readers take the head from the log, and an update
    // per commit would cost a page per commit (see `rows::thread_cols`).
    Ok(outcome)
}

fn insert_receipt(conn: &Connection, r: &Receipt) -> Result<(), StoreError> {
    conn.prepare_cached(
        "INSERT INTO receipts(principal_id, op_id, thread_id, result_seq, status, response, at_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?
    .execute(params![
        r.principal_id.to_bytes(),
        r.op_id.to_bytes(),
        r.thread_id.map(|t| t.to_bytes()),
        r.result_seq.map(|s| ms(s.0)),
        if r.ok {
            receipt_status::OK
        } else {
            receipt_status::ERR
        },
        r.response,
        ms(r.at_ms),
    ])?;
    Ok(())
}

pub(crate) fn apply_op(conn: &Connection, op: &ProjectionOp, now: u64) -> Result<(), StoreError> {
    match op {
        ProjectionOp::UpsertProject(p) => {
            conn.prepare_cached(
                "INSERT INTO projects(project_id, name, path, created_ms, meta) \
                 VALUES (?1, ?2, ?3, ?4, x'7b7d') ON CONFLICT(project_id) DO UPDATE SET \
                 name = excluded.name, path = excluded.path, deleted_ms = NULL",
            )?
            .execute(params![
                p.project_id.to_bytes(),
                p.name,
                p.path,
                ms(p.created_ms)
            ])?;
        }
        ProjectionOp::DeleteProject { project_id, at_ms } => {
            conn.prepare_cached("UPDATE projects SET deleted_ms = ?2 WHERE project_id = ?1")?
                .execute(params![project_id.to_bytes(), ms(*at_ms)])?;
        }
        ProjectionOp::UpsertThread(t) => {
            let meta = json(&ThreadMeta {
                selection: t.selection.clone(),
                worktree: t.worktree.clone(),
                taint_cap: t.taint_cap,
                recap: t.recap.clone(),
            })?;
            // SQLite rewrites an index entry whenever its column is assigned, even to the same
            // value, so the upsert leaves the indexed columns alone and two guarded updates set
            // them only when they changed: a status flip then costs the row's page, not also a
            // page in each of `threads_list`, `threads_recent` and `threads_pinned`.
            conn.prepare_cached(
                "INSERT INTO threads(thread_id, project_id, title, head_seq, status, harness, \
                 account_id, parent_thread_id, tainted, created_ms, updated_ms, pinned_ms, \
                 archived_ms, meta) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, \
                 ?13, ?14) ON CONFLICT(thread_id) DO UPDATE SET title = excluded.title, \
                 head_seq = max(head_seq, excluded.head_seq), status = excluded.status, \
                 harness = excluded.harness, account_id = excluded.account_id, \
                 parent_thread_id = excluded.parent_thread_id, tainted = excluded.tainted, \
                 meta = excluded.meta",
            )?
            .execute(params![
                t.thread_id.to_bytes(),
                t.project_id.map(|p| p.to_bytes()),
                t.title,
                ms(t.head_seq.0),
                t.status.code(),
                t.selection.harness.kind.code(),
                t.selection.account_id.map(|a| a.to_bytes()),
                t.parent_thread_id.map(|p| p.to_bytes()),
                t.tainted,
                ms(t.created_ms),
                ms(t.updated_ms),
                opt_ms(t.pinned_ms),
                opt_ms(t.archived_ms),
                meta,
            ])?;
            conn.prepare_cached(
                "UPDATE threads SET project_id = ?2, archived_ms = ?3, updated_ms = ?4 \
                 WHERE thread_id = ?1 AND (project_id IS NOT ?2 OR archived_ms IS NOT ?3 \
                 OR updated_ms IS NOT ?4)",
            )?
            .execute(params![
                t.thread_id.to_bytes(),
                t.project_id.map(|p| p.to_bytes()),
                opt_ms(t.archived_ms),
                ms(t.updated_ms),
            ])?;
            conn.prepare_cached(
                "UPDATE threads SET pinned_ms = ?2 WHERE thread_id = ?1 AND pinned_ms IS NOT ?2",
            )?
            .execute(params![t.thread_id.to_bytes(), opt_ms(t.pinned_ms)])?;
        }
        ProjectionOp::MarkThreadVisited { thread_id, at_ms } => {
            conn.prepare_cached("UPDATE threads SET last_visited_ms = ?2 WHERE thread_id = ?1")?
                .execute(params![thread_id.to_bytes(), ms(*at_ms)])?;
        }
        ProjectionOp::DeleteThread { thread_id, at_ms } => {
            conn.prepare_cached("UPDATE threads SET deleted_ms = ?2 WHERE thread_id = ?1")?
                .execute(params![thread_id.to_bytes(), ms(*at_ms)])?;
        }
        ProjectionOp::UpsertRun(r) => {
            use tandem_proto::RunOutcome as O;
            let status = match &r.outcome {
                None => run_status::RUNNING,
                Some(O::Completed) => run_status::COMPLETED,
                Some(O::Interrupted { .. }) => run_status::INTERRUPTED,
                Some(O::Failed { .. }) => run_status::FAILED,
                Some(O::UsageLimit { .. }) => run_status::USAGE_LIMIT,
            };
            let meta = json(&RunMeta {
                effective_mode: r.effective_mode,
                outcome: r.outcome.as_ref(),
                usage: r.usage.as_ref(),
            })?;
            conn.prepare_cached(
                "INSERT INTO runs(run_id, thread_id, ordinal, status, account_id, initiator, \
                 started_ms, ended_ms, meta) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) \
                 ON CONFLICT(run_id) DO UPDATE SET status = excluded.status, \
                 account_id = excluded.account_id, initiator = excluded.initiator, \
                 ended_ms = excluded.ended_ms, meta = excluded.meta",
            )?
            .execute(params![
                r.run_id.to_bytes(),
                r.thread_id.to_bytes(),
                ms(r.ordinal),
                status,
                r.account_id.map(|a| a.to_bytes()),
                r.initiator.map(|p| p.to_bytes()),
                ms(r.started_ms),
                opt_ms(r.ended_ms),
                meta,
            ])?;
        }
        ProjectionOp::PutItem(row) => {
            let item = &row.item;
            let meta = json(&ItemMetaRow {
                meta: item.meta.clone(),
                author: item.author.clone(),
            })?;
            let (text, text_len) = match row.body_blob {
                Some(_) => (None, item.text_len),
                None => (Some(item.text.as_str()), item.text.len() as u64),
            };
            conn.prepare_cached(
                "INSERT INTO items(item_id, thread_id, run_id, ordinal, kind, status, author, \
                 text, text_len, body_blob, last_seq, meta) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, \
                 ?8, ?9, ?10, ?11, ?12) ON CONFLICT(item_id) DO UPDATE SET \
                 run_id = excluded.run_id, status = excluded.status, author = excluded.author, \
                 text = excluded.text, text_len = excluded.text_len, \
                 body_blob = excluded.body_blob, last_seq = excluded.last_seq, \
                 meta = excluded.meta",
            )?
            .execute(params![
                item.item_id.to_bytes(),
                row.thread_id.to_bytes(),
                item.run_id.map(|r| r.to_bytes()),
                ms(item.ordinal),
                item.kind.code(),
                item.status.code(),
                item.author.as_ref().map(|a| a.principal.to_bytes()),
                text,
                ms(text_len),
                row.body_blob,
                ms(row.last_seq.0),
                meta,
            ])?;
        }
        // Done before the other ops; see `apply`.
        ProjectionOp::DeleteChunks { .. } => {}
        ProjectionOp::UpsertPrincipal(p) => {
            conn.prepare_cached(
                "INSERT INTO principals(principal_id, kind, name, noise_static, enrolled_ms, \
                 revoked_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT(principal_id) DO UPDATE \
                 SET kind = excluded.kind, name = excluded.name, \
                 noise_static = excluded.noise_static, revoked_ms = excluded.revoked_ms",
            )?
            .execute(params![
                p.principal.id.to_bytes(),
                p.principal.kind.code(),
                p.principal.name,
                p.noise_static,
                ms(p.enrolled_ms),
                opt_ms(p.revoked_ms),
            ])?;
        }
        ProjectionOp::UpsertMember(m) => {
            // A principal that left and is invited back gets its row revived, not a duplicate.
            conn.prepare_cached(
                "INSERT INTO members(member_id, thread_id, principal_id, role, joined_ms) \
                 VALUES (?1, ?2, ?3, ?4, ?5) \
                 ON CONFLICT(member_id) DO UPDATE SET role = excluded.role, removed_ms = NULL \
                 ON CONFLICT(thread_id, principal_id) DO UPDATE SET \
                 member_id = excluded.member_id, role = excluded.role, \
                 joined_ms = excluded.joined_ms, removed_ms = NULL",
            )?
            .execute(params![
                m.member_id.to_bytes(),
                m.thread_id.to_bytes(),
                m.principal_id.to_bytes(),
                m.role.code(),
                ms(m.joined_ms),
            ])?;
        }
        ProjectionOp::RemoveMember { member_id, at_ms } => {
            conn.prepare_cached("UPDATE members SET removed_ms = ?2 WHERE member_id = ?1")?
                .execute(params![member_id.to_bytes(), ms(*at_ms)])?;
        }
        ProjectionOp::UpsertInvite(inv) => {
            let i = &inv.info;
            let threads = json(&i.threads)?;
            conn.prepare_cached(
                "INSERT INTO invites(invite_id, created_by, threads, role, max_uses, uses, knock, \
                 expires_ms, revoked_ms, secret_hash) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, \
                 ?9, ?10) ON CONFLICT(invite_id) DO UPDATE SET threads = excluded.threads, \
                 role = excluded.role, max_uses = excluded.max_uses, uses = excluded.uses, \
                 knock = excluded.knock, expires_ms = excluded.expires_ms, \
                 revoked_ms = CASE WHEN excluded.revoked_ms IS NULL THEN NULL \
                 ELSE coalesce(invites.revoked_ms, excluded.revoked_ms) END",
            )?
            .execute(params![
                i.invite_id.to_bytes(),
                inv.created_by.to_bytes(),
                threads,
                i.role.code(),
                i.max_uses,
                i.uses,
                i.knock,
                ms(i.expires_ms),
                i.revoked.then_some(ms(now)),
                inv.secret_hash,
            ])?;
        }
        ProjectionOp::UpsertAccount(a) => {
            let i = &a.info;
            let meta = json(&AccountMeta { auth: i.auth })?;
            conn.prepare_cached(
                "INSERT INTO accounts(account_id, harness, agent, label, kind, is_default, home, \
                 identity, created_ms, meta) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) \
                 ON CONFLICT(account_id) DO UPDATE SET harness = excluded.harness, \
                 agent = excluded.agent, label = excluded.label, kind = excluded.kind, \
                 is_default = excluded.is_default, home = excluded.home, \
                 identity = excluded.identity, meta = excluded.meta",
            )?
            .execute(params![
                i.account_id.to_bytes(),
                i.harness.kind.code(),
                i.harness.agent,
                i.label,
                i.kind.code(),
                i.is_default,
                a.home,
                i.identity,
                ms(a.created_ms),
                meta,
            ])?;
        }
        ProjectionOp::RemoveAccount { account_id } => {
            conn.prepare_cached("DELETE FROM accounts WHERE account_id = ?1")?
                .execute([account_id.to_bytes()])?;
        }
        ProjectionOp::SetSetting {
            scope,
            key,
            value,
            at_ms,
        } => {
            let (scope, scope_id) = scope_key(scope);
            match value {
                Some(v) => {
                    conn.prepare_cached(
                        "INSERT INTO settings(scope, scope_id, key, value, updated_ms) \
                         VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT(scope, scope_id, key) \
                         DO UPDATE SET value = excluded.value, updated_ms = excluded.updated_ms",
                    )?
                    .execute(params![
                        scope,
                        scope_id,
                        key,
                        v.to_string(),
                        ms(*at_ms)
                    ])?;
                }
                None => {
                    conn.prepare_cached(
                        "DELETE FROM settings WHERE scope = ?1 AND scope_id = ?2 AND key = ?3",
                    )?
                    .execute(params![scope, scope_id, key])?;
                }
            }
        }
        ProjectionOp::EffectDone { effect_id } => {
            conn.prepare_cached("DELETE FROM outbox WHERE effect_id = ?1")?
                .execute([effect_id])?;
        }
        ProjectionOp::EffectRetry {
            effect_id,
            available_ms,
        } => {
            conn.prepare_cached(
                "UPDATE outbox SET status = ?2, attempts = attempts + 1, available_ms = ?3, \
                 lease_until_ms = NULL WHERE effect_id = ?1",
            )?
            .execute(params![
                effect_id,
                effect_status::PENDING,
                ms(*available_ms)
            ])?;
        }
        ProjectionOp::PruneReceipts { before_ms } => {
            conn.prepare_cached("DELETE FROM receipts WHERE at_ms < ?1")?
                .execute([ms(*before_ms)])?;
        }
        ProjectionOp::SetNativeSession {
            thread_id,
            harness,
            account_id,
            native_session_id,
            fork_at,
            at_ms,
        } => {
            let agent = harness.agent.as_deref().unwrap_or("");
            match native_session_id {
                Some(id) => {
                    conn.prepare_cached(
                        "INSERT INTO native_sessions(thread_id, harness, agent, account_id, \
                         native_session_id, fork_at, updated_ms) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
                         ON CONFLICT(thread_id, harness, agent, account_id) DO UPDATE SET \
                         native_session_id = excluded.native_session_id, \
                         fork_at = excluded.fork_at, updated_ms = excluded.updated_ms",
                    )?
                    .execute(params![
                        thread_id.to_bytes(),
                        harness.kind.code(),
                        agent,
                        account_id.to_bytes(),
                        id,
                        fork_at,
                        ms(*at_ms)
                    ])?;
                }
                None => {
                    conn.prepare_cached(
                        "DELETE FROM native_sessions WHERE thread_id = ?1 AND harness = ?2 \
                         AND agent = ?3 AND account_id = ?4",
                    )?
                    .execute(params![
                        thread_id.to_bytes(),
                        harness.kind.code(),
                        agent,
                        account_id.to_bytes()
                    ])?;
                }
            }
        }
        ProjectionOp::SetRunNative {
            run_id,
            native_session,
            native_turn,
        } => {
            conn.prepare_cached(
                "UPDATE runs SET native_session = ?2, native_turn = ?3 WHERE run_id = ?1",
            )?
            .execute(params![run_id.to_bytes(), native_session, native_turn])?;
        }
        ProjectionOp::SetRunTurns { run_id, turn_log } => {
            let log = serde_json::to_string(turn_log)
                .map_err(|e| StoreError::Invalid(format!("unencodable turn log: {e}")))?;
            conn.prepare_cached("UPDATE runs SET turn_log = ?2 WHERE run_id = ?1")?
                .execute(params![run_id.to_bytes(), log])?;
        }
        ProjectionOp::Rewind {
            thread_id,
            from_ordinal,
        } => {
            let (t, from) = (thread_id.to_bytes(), ms(*from_ordinal));
            conn.prepare_cached(
                "INSERT OR IGNORE INTO rewound_items(item_id, thread_id) \
                 SELECT item_id, thread_id FROM items WHERE thread_id = ?1 AND ordinal >= ?2",
            )?
            .execute(params![t, from])?;
            conn.prepare_cached(
                "DELETE FROM item_chunks WHERE item_id IN \
                 (SELECT item_id FROM items WHERE thread_id = ?1 AND ordinal >= ?2)",
            )?
            .execute(params![t, from])?;
            conn.prepare_cached("DELETE FROM items WHERE thread_id = ?1 AND ordinal >= ?2")?
                .execute(params![t, from])?;
            conn.prepare_cached("DELETE FROM runs WHERE thread_id = ?1 AND ordinal >= ?2")?
                .execute(params![t, from])?;
        }
        ProjectionOp::SetHandoff {
            thread_id,
            handoff_from,
            at_ms,
        } => match handoff_from {
            Some(from) => {
                conn.prepare_cached(
                    "INSERT INTO thread_handoffs(thread_id, handoff_from, updated_ms) \
                     VALUES (?1, ?2, ?3) ON CONFLICT(thread_id) DO UPDATE SET \
                     handoff_from = excluded.handoff_from, updated_ms = excluded.updated_ms",
                )?
                .execute(params![thread_id.to_bytes(), from, ms(*at_ms)])?;
            }
            None => {
                conn.prepare_cached("DELETE FROM thread_handoffs WHERE thread_id = ?1")?
                    .execute([thread_id.to_bytes()])?;
            }
        },
        ProjectionOp::UpsertShim(r) => {
            conn.prepare_cached(
                "INSERT INTO shim_sessions(thread_id, harness, agent, account_id, socket, \
                 shim_pid, child_pid, native_session_id, stdout_offset, replay, driver, \
                 updated_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12) \
                 ON CONFLICT(thread_id) DO UPDATE SET harness = excluded.harness, \
                 agent = excluded.agent, account_id = excluded.account_id, \
                 socket = excluded.socket, shim_pid = excluded.shim_pid, \
                 child_pid = excluded.child_pid, native_session_id = excluded.native_session_id, \
                 stdout_offset = excluded.stdout_offset, replay = excluded.replay, \
                 driver = excluded.driver, updated_ms = excluded.updated_ms",
            )?
            .execute(params![
                r.thread_id.to_bytes(),
                r.harness.kind.code(),
                r.harness.agent.as_deref().unwrap_or(""),
                r.account_id.to_bytes(),
                r.socket,
                i64::from(r.shim_pid),
                i64::from(r.child_pid),
                r.native_session_id,
                ms(r.stdout_offset),
                json(&r.replay)?,
                json(&r.driver)?,
                ms(r.updated_ms),
            ])?;
        }
        ProjectionOp::ShimProgress {
            thread_id,
            stdout_offset,
            replay,
            at_ms,
        } => {
            conn.prepare_cached(
                "UPDATE shim_sessions SET stdout_offset = ?2, replay = ?3, updated_ms = ?4 \
                 WHERE thread_id = ?1",
            )?
            .execute(params![
                thread_id.to_bytes(),
                ms(*stdout_offset),
                json(replay)?,
                ms(*at_ms)
            ])?;
        }
        ProjectionOp::RemoveShim { thread_id } => {
            conn.prepare_cached("DELETE FROM shim_sessions WHERE thread_id = ?1")?
                .execute([thread_id.to_bytes()])?;
        }
        ProjectionOp::Trust(op) => crate::trust::apply(conn, op, now)?,
        ProjectionOp::Push(op) => crate::push::apply(conn, op)?,
    }
    Ok(())
}

/// `(settings.scope, settings.scope_id)` for a scope; the daemon scope uses an empty id.
pub fn scope_key(scope: &SettingsScope) -> (i64, Vec<u8>) {
    match scope {
        SettingsScope::Daemon => (settings_scope::DAEMON, Vec::new()),
        SettingsScope::Project { project_id } => {
            (settings_scope::PROJECT, project_id.to_bytes().to_vec())
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}
