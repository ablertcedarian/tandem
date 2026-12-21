//! The pre-revert check for Codex (SPEC §8: reject before touching files). Codex 0.173 has no
//! `thread/rollback`; a rollback is `thread/revert{beforeTurnId}`, which only works on a
//! paginated thread and drops the named turn and every later one. So before the actor restores
//! any file, this reads Codex's own turn list and confirms the newest turns are exactly the ones
//! tandem recorded for the checkpoints being dropped, and that the turn before them is the one
//! tandem expects to keep.
//!
//! Recorded against codex 0.173 (`fixtures/codex/rollback.ndjson`): `thread/turns/list` lists
//! a turn whose `turn/start` succeeded but which failed (status `failed`); `thread/turns/list`
//! and `thread/revert` both work on a thread no client is subscribed to; `thread/revert` with an
//! unknown id answers `-32600 "turn not found: <id>"`.

use futures::future::BoxFuture;
use serde_json::{Value, json};

use crate::harness::{HarnessError, KeptTurn, RollbackPlan};

/// Turns listed per page.
const PAGE: usize = 50;

/// One app-server request (the account's [`super::AppServer`], or canned replies in tests).
pub trait Requester: Send + Sync {
    fn request<'a>(
        &'a self,
        method: &'a str,
        params: Value,
    ) -> BoxFuture<'a, Result<Value, String>>;
}

fn refuse(why: impl Into<String>) -> HarnessError {
    HarnessError::Protocol(why.into())
}

/// Confirms Codex can drop exactly `plan`'s turns.
pub async fn check(rpc: &dyn Requester, plan: &RollbackPlan) -> Result<(), HarnessError> {
    if plan.drop_turns.is_empty() || plan.drop_turns.len() as u32 != plan.turns {
        return Err(refuse(
            "tandem has no Codex turn id for every turn to drop (they ran before turn ids were \
             recorded, or Codex never confirmed them)",
        ));
    }
    let thread = &plan.session;
    let read = rpc
        .request("thread/read", json!({"threadId": thread}))
        .await
        .map_err(|e| refuse(format!("codex thread/read: {e}")))?;
    if read["thread"]["historyMode"].as_str() == Some("legacy") {
        return Err(refuse(
            "this Codex thread keeps legacy history, which thread/revert cannot rewrite",
        ));
    }
    let want = plan.drop_turns.len() + 1;
    let mut newest: Vec<String> = Vec::new();
    let mut cursor: Option<Value> = None;
    loop {
        let mut params = json!({
            "threadId": thread,
            "limit": PAGE.min(want - newest.len()),
            "sortDirection": "desc",
            "itemsView": "notLoaded",
        });
        if let Some(c) = cursor.take() {
            params["cursor"] = c;
        }
        let page = rpc
            .request("thread/turns/list", params)
            .await
            .map_err(|e| refuse(format!("codex thread/turns/list: {e}")))?;
        let data = page["data"].as_array().cloned().unwrap_or_default();
        newest.extend(
            data.iter()
                .filter_map(|t| t["id"].as_str().map(str::to_owned)),
        );
        match page.get("nextCursor").filter(|c| !c.is_null()) {
            Some(c) if newest.len() < want && !data.is_empty() => cursor = Some(c.clone()),
            _ => break,
        }
    }
    let n = plan.drop_turns.len();
    let mut found: Vec<String> = newest.iter().take(n).cloned().collect();
    found.reverse();
    if found != plan.drop_turns {
        return Err(refuse(format!(
            "Codex's newest turns are not the {n} tandem would drop (Codex has {}, tandem \
             recorded {})",
            found.join(", "),
            plan.drop_turns.join(", ")
        )));
    }
    let before = newest.get(n);
    match &plan.keep {
        KeptTurn::Nothing if before.is_some() => Err(refuse(
            "Codex holds an older turn tandem never recorded, so reverting to the start would \
             drop it too",
        )),
        KeptTurn::Turn(id) if before != Some(id) => Err(refuse(format!(
            "the turn before them in Codex is {}, not {id}",
            before.map_or("none", String::as_str)
        ))),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// Replies for `thread/read`, then one page per `thread/turns/list`, newest first.
    struct Canned {
        history: &'static str,
        turns: Vec<&'static str>,
        page: usize,
        calls: Mutex<Vec<Value>>,
    }

    impl Requester for Canned {
        fn request<'a>(
            &'a self,
            method: &'a str,
            params: Value,
        ) -> BoxFuture<'a, Result<Value, String>> {
            self.calls
                .lock()
                .unwrap()
                .push(json!({"method": method, "params": params}));
            let r = match method {
                "thread/read" => Ok(json!({"thread": {"historyMode": self.history}})),
                "thread/turns/list" => {
                    let skip: usize = params["cursor"]["skip"].as_u64().unwrap_or(0) as usize;
                    let limit = (params["limit"].as_u64().unwrap() as usize).min(self.page);
                    let data: Vec<Value> = self
                        .turns
                        .iter()
                        .skip(skip)
                        .take(limit)
                        .map(|id| json!({"id": id, "status": "completed", "items": []}))
                        .collect();
                    let next =
                        (skip + limit < self.turns.len()).then(|| json!({"skip": skip + limit}));
                    Ok(json!({"data": data, "nextCursor": next}))
                }
                _ => Err(format!("unexpected {method}")),
            };
            Box::pin(async move { r })
        }
    }

    fn canned(turns: Vec<&'static str>) -> Canned {
        Canned {
            history: "paginated",
            turns,
            page: 2,
            calls: Mutex::default(),
        }
    }

    fn plan(drop: &[&str], keep: KeptTurn) -> RollbackPlan {
        RollbackPlan {
            session: "thread-1".into(),
            turns: drop.len() as u32,
            drop_turns: drop.iter().map(|s| s.to_string()).collect(),
            keep,
        }
    }

    #[tokio::test]
    async fn accepts_exactly_the_recorded_turns_across_pages() {
        // Codex lists newest first; a failed turn (t2) is a real turn and is recorded too.
        let c = canned(vec!["t4", "t3", "t2", "t1"]);
        check(&c, &plan(&["t2", "t3", "t4"], KeptTurn::Turn("t1".into())))
            .await
            .unwrap();
        let calls = c.calls.lock().unwrap().clone();
        assert_eq!(calls[0]["method"], "thread/read");
        assert_eq!(calls[1]["params"]["itemsView"], "notLoaded");
        assert_eq!(calls.len(), 3, "two pages of two");
        check(
            &canned(vec!["t2", "t1"]),
            &plan(&["t1", "t2"], KeptTurn::Nothing),
        )
        .await
        .unwrap();
        check(&canned(vec!["t2", "t1"]), &plan(&["t2"], KeptTurn::Unknown))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn refuses_anything_but_an_exact_match() {
        let c = || canned(vec!["t3", "t2", "t1"]);
        // A turn tandem never saw (a refused turn/start that Codex kept, a turn run elsewhere).
        assert!(
            check(&c(), &plan(&["t3"], KeptTurn::Turn("t1".into())))
                .await
                .is_err()
        );
        assert!(
            check(&c(), &plan(&["t2"], KeptTurn::Turn("t1".into())))
                .await
                .is_err()
        );
        assert!(
            check(&c(), &plan(&["t2", "t3"], KeptTurn::Nothing))
                .await
                .is_err()
        );
        assert!(
            check(&c(), &plan(&["t1", "t2", "t3", "t0"], KeptTurn::Nothing))
                .await
                .is_err()
        );
        let mut count_only = plan(&[], KeptTurn::Unknown);
        count_only.turns = 1;
        assert!(check(&c(), &count_only).await.is_err(), "ids are required");
        let legacy = Canned {
            history: "legacy",
            ..c()
        };
        let err = check(&legacy, &plan(&["t3"], KeptTurn::Turn("t2".into())))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("legacy"), "{err}");
    }
}
