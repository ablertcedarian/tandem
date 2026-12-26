use std::collections::HashMap;
use std::path::PathBuf;

use futures::future::BoxFuture;
use serde_json::{Value, json};
use tandem_proto::*;
use tandem_store::{CommitBatch, ItemTextSlice, ProjectionOp, Store, StoreOptions, finalize_item};

use super::thread_read::{self, ThreadReadError};
use super::*;

/// History in memory: items carry store-like previews, full bodies live beside them.
#[derive(Default)]
struct Mem {
    items: HashMap<ThreadId, Vec<ItemSnapshot>>,
    bodies: HashMap<ItemId, String>,
}

impl Mem {
    fn push(&mut self, thread: ThreadId, mut item: ItemSnapshot) {
        let full = item.text.clone();
        item.text_len = full.len() as u64;
        // Like the store: large bodies come back from `history` as a 4 KiB head.
        item.text = head(&full, 4 * 1024).to_owned();
        self.bodies.insert(item.item_id, full);
        let v = self.items.entry(thread).or_default();
        item.ordinal = v.len() as u64;
        v.push(item);
    }
}

impl HistorySource for Mem {
    fn history(
        &self,
        thread: ThreadId,
        before: u64,
        limit: u32,
    ) -> BoxFuture<'_, Result<(Vec<ItemSnapshot>, bool), HandoffError>> {
        let all: Vec<ItemSnapshot> = self
            .items
            .get(&thread)
            .map(|v| v.iter().filter(|i| i.ordinal < before).cloned().collect())
            .unwrap_or_default();
        let start = all.len().saturating_sub(limit as usize);
        let more = start > 0;
        Box::pin(async move { Ok((all[start..].to_vec(), more)) })
    }

    fn item_text(
        &self,
        item: ItemId,
        from: u64,
    ) -> BoxFuture<'_, Result<Option<ItemTextSlice>, HandoffError>> {
        let out = self.bodies.get(&item).map(|b| ItemTextSlice {
            text: b[(from as usize).min(b.len())..].to_owned(),
            text_len: b.len() as u64,
            complete: true,
        });
        Box::pin(async move { Ok(out) })
    }
}

fn item(kind: ItemKind, text: &str) -> ItemSnapshot {
    ItemSnapshot {
        item_id: ItemId::new(),
        run_id: None,
        ordinal: 0,
        kind,
        status: ItemStatus::Completed,
        author: None,
        meta: ItemMeta::default(),
        text: text.into(),
        text_len: text.len() as u64,
    }
}

fn coverage(thread: ThreadId) -> Coverage {
    Coverage {
        thread,
        transition: "Claude → Codex".into(),
    }
}

fn request(thread: ThreadId, before: u64) -> HandoffRequest {
    HandoffRequest {
        coverage: coverage(thread),
        since_ordinal: 0,
        before_ordinal: before,
        token_cap: DEFAULT_TOKEN_CAP,
        target: TargetContext::default(),
    }
}

#[test]
fn budget_follows_cap_window_and_reserve() {
    // Default cap: 16k tokens -> 64,000 bytes, the hard ceiling.
    assert_eq!(byte_cap(DEFAULT_TOKEN_CAP), 64_000);
    assert_eq!(byte_cap(10), 4 * MIN_TOKEN_CAP as usize);
    assert_eq!(byte_cap(1_000_000), BYTE_CAP);
    let fresh = TargetContext::default();
    assert_eq!(budget(DEFAULT_TOKEN_CAP, "hi", &[], &fresh), 64_000);
    // A 32k window reserves 16k for work: 32,000 - 16,000 - prompt.
    let small = TargetContext {
        window: Some(32_000),
        used: 0,
    };
    assert_eq!(
        budget(DEFAULT_TOKEN_CAP, "hi", &[], &small),
        32_000 - 16_000 - 2
    );
    // An image costs 8,192, another attachment 4,096.
    let with = budget(
        DEFAULT_TOKEN_CAP,
        "hi",
        &[PathBuf::from("a.PNG"), PathBuf::from("b.txt")],
        &small,
    );
    assert_eq!(with, 32_000 - 16_000 - 2 - 8_192 - 4_096);
    // A session that is already full gets nothing.
    let full = TargetContext {
        window: Some(32_000),
        used: 30_000,
    };
    assert_eq!(budget(DEFAULT_TOKEN_CAP, "hi", &[], &full), 0);
}

#[tokio::test]
async fn short_threads_transfer_intact_and_the_prompt_is_last() {
    let t = ThreadId::new();
    let mut mem = Mem::default();
    mem.push(t, item(ItemKind::UserMessage, "Add a --verbose flag"));
    mem.push(t, item(ItemKind::Reasoning, "secret chain of thought"));
    let mut tool = item(ItemKind::ToolCall, "{\"raw\":1}");
    tool.meta.tool_name = Some("Read".into());
    mem.push(t, tool);
    let mut cmd = item(ItemKind::Command, "test result: ok. 3 passed");
    cmd.meta.input = Some(json!({"command": ["cargo", "test"]}));
    cmd.meta.exit_code = Some(0);
    mem.push(t, cmd);
    let mut fc = item(ItemKind::FileChange, "");
    fc.meta.paths = vec!["src/main.rs".into()];
    mem.push(t, fc);
    mem.push(t, item(ItemKind::AssistantMessage, "Done: the flag is in."));

    let h = prepare(&mem, &request(t, 6), "Now document it.", &[])
        .await
        .unwrap();
    assert!(h.selection.omitted.is_empty());
    assert_eq!(
        h.selection.messages.len(),
        4,
        "reasoning and raw tool calls are not replayed"
    );
    assert!(h.text.ends_with("</tandem-handoff>\n\nNow document it."));
    assert!(h.text.contains(&format!("tandem thread {t}")));
    assert!(h.text.contains("Claude → Codex"));
    assert!(
        h.text
            .contains("Command: cargo test\nExit code: 0\ntest result: ok. 3 passed")
    );
    assert!(h.text.contains("File change: src/main.rs"));
    assert!(!h.text.contains("secret chain of thought"));
    assert!(!h.text.contains("{\"raw\":1}"));
    assert!(
        h.text
            .contains("Selected 4 item(s) intact; omitted 0 item(s).")
    );
}

#[tokio::test]
async fn long_threads_stay_in_budget_and_keep_the_anchors() {
    let t = ThreadId::new();
    let mut mem = Mem::default();
    mem.push(
        t,
        item(ItemKind::UserMessage, "ORIGINAL REQUEST: port the parser"),
    );
    for i in 0..200 {
        mem.push(
            t,
            item(
                ItemKind::AssistantMessage,
                &format!("step {i}: {}", "x".repeat(900)),
            ),
        );
        mem.push(t, item(ItemKind::UserMessage, &format!("go on {i}")));
    }
    mem.push(t, item(ItemKind::AssistantMessage, "LATEST ANSWER"));
    let n = mem.items[&t].len() as u64;

    let mut req = request(t, n);
    req.token_cap = 4_000; // 16,000 bytes
    let h = prepare(&mem, &req, "continue", &[]).await.unwrap();
    let block = h.selection.render();
    assert!(block.len() <= byte_cap(4_000), "{} > budget", block.len());
    let kept: Vec<&str> = h
        .selection
        .messages
        .iter()
        .map(|m| m.text.as_str())
        .collect();
    assert!(kept.contains(&"ORIGINAL REQUEST: port the parser"));
    assert!(kept.contains(&"LATEST ANSWER"));
    assert!(kept.contains(&"go on 199"));
    // Kept items are in conversation order; the newest are favoured after the anchors.
    let ords: Vec<u64> = h.selection.messages.iter().map(|m| m.ordinal).collect();
    assert!(ords.windows(2).all(|w| w[0] < w[1]));
    assert_eq!(ords[0], 0);
    assert_eq!(*ords.last().unwrap(), n - 1);
    assert!(!h.selection.omitted.is_empty());
    // Omitted items are referenced newest last, at most 20, with the remainder counted.
    let newest_omitted = *h.selection.omitted.last().unwrap();
    assert!(h.selection.context.contains(&format!("{newest_omitted}.")));
    assert!(
        h.selection
            .context
            .contains("older omitted item(s) not listed")
    );
    assert!(h.selection.context.contains("\"ordinal\":<n>"));
}

#[tokio::test]
async fn the_new_prompt_is_never_shortened() {
    let t = ThreadId::new();
    let mut mem = Mem::default();
    mem.push(t, item(ItemKind::UserMessage, "old"));
    let prompt = "p".repeat(200_000);
    let h = prepare(&mem, &request(t, 1), &prompt, &[]).await.unwrap();
    // The prompt alone overflows the window: no history, prompt verbatim.
    assert!(h.selection.messages.is_empty());
    assert_eq!(h.selection.omitted, vec![0]);
    assert!(h.text.ends_with(&prompt));
}

#[tokio::test]
async fn oversized_messages_are_cut_and_readable_with_thread_read() {
    let t = ThreadId::new();
    let mut mem = Mem::default();
    mem.push(t, item(ItemKind::UserMessage, "dump the log"));
    let body: String = (0..3_000).map(|i| format!("line {i} é\n")).collect();
    let mut cmd = item(ItemKind::Command, &body);
    cmd.meta.input = Some(json!("cat log"));
    cmd.meta.exit_code = Some(1);
    mem.push(t, cmd);
    let mut req = request(t, 2);
    req.token_cap = 2_000; // 8,000 bytes: per-message cap 2,000
    let h = prepare(&mem, &req, "why did it fail?", &[]).await.unwrap();
    let m = h
        .selection
        .messages
        .iter()
        .find(|m| m.kind == ItemKind::Command)
        .expect("the command is kept, cut");
    assert!(m.truncated);
    assert!(m.text.len() <= 2_000);
    assert!(h.text.contains(&format!(
        "[... cut; the full text is {} bytes: thread_read ordinal=1 text_offset=0]",
        body.len()
    )));

    // The agent follows the reference until next_text_offset is null.
    let scope = move |th: ThreadId| th == t;
    let mut out = String::new();
    let mut offset = 0u64;
    let mut first = true;
    loop {
        let r = thread_read::call(
            &mem,
            &scope,
            json!({"thread_id": t, "ordinal": 1, "text_offset": offset, "max_bytes_per_item": 5000}),
        )
        .await
        .unwrap();
        let text = r["text"].as_str().unwrap();
        if first {
            let rest = text
                .strip_prefix("Command: cat log\nExit code: 1\n")
                .unwrap();
            out.push_str(rest);
            first = false;
        } else {
            out.push_str(text);
        }
        match r["next_text_offset"].as_u64() {
            Some(n) => offset = n,
            None => break,
        }
    }
    assert_eq!(out, body);
}

#[tokio::test]
async fn since_ordinal_cuts_at_a_clear_boundary_and_notes_go_with_messages() {
    let t = ThreadId::new();
    let mut mem = Mem::default();
    mem.push(t, item(ItemKind::UserMessage, "before clear"));
    mem.push(t, item(ItemKind::AssistantMessage, "old answer"));
    let mut guest = item(ItemKind::UserMessage, "please also add tests");
    guest.author = Some(Author {
        principal: PrincipalId::new(),
        kind: AuthorKind::Guest,
        name: Some("Ana".into()),
    });
    mem.push(t, guest);
    let mut req = request(t, 3);
    req.since_ordinal = 2;
    let h = prepare(&mem, &req, "ok", &[]).await.unwrap();
    assert_eq!(h.selection.messages.len(), 1);
    assert!(
        h.text
            .contains("[sent by guest Ana]\nplease also add tests")
    );
    assert!(!h.text.contains("before clear"));
}

#[tokio::test]
async fn thread_read_is_scoped_and_validates_arguments() {
    let t = ThreadId::new();
    let other = ThreadId::new();
    let mut mem = Mem::default();
    for i in 0..30 {
        mem.push(t, item(ItemKind::AssistantMessage, &format!("msg {i}")));
    }
    mem.push(other, item(ItemKind::AssistantMessage, "private"));
    let scope = move |th: ThreadId| th == t;

    // Another thread reads exactly like a missing one.
    let denied = thread_read::call(&mem, &scope, json!({"thread_id": other, "ordinal": 0})).await;
    assert!(matches!(denied, Err(ThreadReadError::ThreadNotFound)));
    let missing = thread_read::call(
        &mem,
        &scope,
        json!({"thread_id": ThreadId::new(), "ordinal": 0}),
    )
    .await;
    assert_eq!(
        denied.unwrap_err().to_string(),
        missing.unwrap_err().to_string()
    );

    // An item id from another thread is not found in this one.
    let foreign = mem.items[&other][0].item_id;
    let r = thread_read::call(&mem, &scope, json!({"thread_id": t, "item_id": foreign})).await;
    assert!(matches!(r, Err(ThreadReadError::ItemNotFound)));
    // Ordinal and id must agree.
    let id5 = mem.items[&t][5].item_id;
    let r = thread_read::call(
        &mem,
        &scope,
        json!({"thread_id": t, "ordinal": 6, "item_id": id5}),
    )
    .await;
    assert!(matches!(r, Err(ThreadReadError::ItemNotFound)));
    let r = thread_read::call(&mem, &scope, json!({"thread_id": t, "item_id": id5}))
        .await
        .unwrap();
    assert_eq!(r["ordinal"], 5);
    assert_eq!(r["text"], "msg 5");
    assert_eq!(r["next_text_offset"], Value::Null);

    for bad in [
        json!({"thread_id": t, "bogus": 1}),
        json!({"thread_id": "nope"}),
        json!({"thread_id": t, "text_offset": 3}),
    ] {
        let r = thread_read::call(&mem, &scope, bad).await;
        assert!(matches!(r, Err(ThreadReadError::Args(_))), "{r:?}");
    }

    // Paging backwards.
    let p = thread_read::call(&mem, &scope, json!({"thread_id": t, "limit": 10}))
        .await
        .unwrap();
    let items = p["items"].as_array().unwrap();
    assert_eq!(items.len(), 10);
    assert_eq!(items[0]["ordinal"], 20);
    assert_eq!(p["next_before_ordinal"], 20);
    let p = thread_read::call(
        &mem,
        &scope,
        json!({"thread_id": t, "before_ordinal": 5, "limit": 10}),
    )
    .await
    .unwrap();
    assert_eq!(p["items"].as_array().unwrap().len(), 5);
    assert_eq!(p["next_before_ordinal"], Value::Null);

    let def = thread_read::tool_definition();
    assert_eq!(def["name"], "thread_read");
    // The gateway fills in the session's own thread when `thread_id` is omitted.
    assert!(def["inputSchema"].get("required").is_none());
    assert!(def["inputSchema"]["properties"]["thread_id"].is_object());
}

#[test]
fn resume_failures_route_to_handoff() {
    assert!(resume_failed(
        "stream error: {\"code\":\"invalid_encrypted_content\"}"
    ));
    assert!(resume_failed("No conversation found with session ID abc"));
    assert!(!resume_failed("rate limited, retrying"));
}

// --- against the real store -------------------------------------------------------------

fn selection() -> tandem_proto::Selection {
    tandem_proto::Selection {
        harness: HarnessRef {
            kind: HarnessKind::Claude,
            agent: None,
        },
        account_id: None,
        model: None,
        effort: None,
        mode: RuntimeMode::ApprovalRequired,
        interaction: InteractionMode::Default,
    }
}

async fn seed(store: &Store, t: ThreadId, items: Vec<ItemSnapshot>) {
    let summary = ThreadSummary {
        thread_id: t,
        project_id: None,
        title: "t".into(),
        status: ThreadStatus::Idle,
        selection: selection(),
        head_seq: Seq(1),
        created_ms: 1,
        updated_ms: 1,
        pinned_ms: None,
        archived_ms: None,
        worktree: None,
        parent_thread_id: None,
        tainted: false,
        watchers: 0,
        taint_cap: None,
        recap: None,
    };
    let created = EventEnvelope {
        thread_id: t,
        seq: Seq(1),
        at_ms: 1,
        author: None,
        op_id: None,
        event: Event::ThreadCreated {
            project_id: None,
            title: "t".into(),
            selection: selection(),
            parent_thread_id: None,
        },
    };
    let mut ops = vec![ProjectionOp::UpsertThread(summary)];
    let mut blobs = Vec::new();
    for (i, mut it) in items.into_iter().enumerate() {
        it.ordinal = i as u64;
        let (row, blob) = finalize_item(t, it, Seq(1)).unwrap();
        ops.push(ProjectionOp::PutItem(row));
        blobs.extend(blob);
    }
    store
        .commit(CommitBatch {
            thread_id: Some(t),
            events: vec![created],
            projection_ops: ops,
            blobs,
            ..CommitBatch::default()
        })
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn handoff_and_thread_read_against_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db"), StoreOptions::default()).unwrap();
    let t = ThreadId::new();
    let big: String = (0..4_000).map(|i| format!("row {i}\n")).collect(); // > 16 KiB: a blob
    let mut cmd = item(ItemKind::Command, &big);
    cmd.meta.input = Some(json!("psql -c 'select *'"));
    cmd.meta.exit_code = Some(0);
    seed(
        &store,
        t,
        vec![
            item(ItemKind::UserMessage, "list the rows"),
            cmd,
            item(ItemKind::AssistantMessage, "There are 4000 rows."),
        ],
    )
    .await;

    let h = prepare(&store, &request(t, u64::MAX), "count again", &[])
        .await
        .unwrap();
    assert_eq!(h.selection.messages.len(), 3);
    let c = &h.selection.messages[1];
    assert!(c.truncated, "the store returns a preview of a blob body");
    assert_eq!(c.text_len, big.len() as u64);
    assert!(h.text.ends_with("count again"));

    let scope = move |th: ThreadId| th == t;
    let mut offset = 10_000u64;
    let mut out = String::new();
    loop {
        let r = thread_read::call(
            &store,
            &scope,
            json!({"thread_id": t, "ordinal": 1, "text_offset": offset, "max_bytes_per_item": 20_000}),
        )
        .await
        .unwrap();
        assert_eq!(r["complete"], true);
        out.push_str(r["text"].as_str().unwrap());
        match r["next_text_offset"].as_u64() {
            Some(n) => {
                assert_eq!(n, offset + 20_000);
                offset = n;
            }
            None => break,
        }
    }
    assert_eq!(out, &big[10_000..]);
}
