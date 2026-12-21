//! The committed generated module matches the committed schema, and decoding is tolerant.

use std::path::Path;

use codex_proto::latest as cx;
use serde_json::{Value, json};

fn bundle() -> Value {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("schema/v0_173/codex_app_server_protocol.schemas.json");
    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
}

#[test]
fn generated_module_is_up_to_date() {
    let code = codex_proto::generator::generate(&bundle(), "0.173.0").unwrap();
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/gen/v0_173.rs");
    let committed = std::fs::read_to_string(&path).unwrap();
    assert!(
        code == committed,
        "src/gen/v0_173.rs is stale: run `cargo run -p codex-proto --bin codex-proto-gen`"
    );
}

#[test]
fn method_tables_cover_the_driver() {
    let m = codex_proto::generator::methods(&bundle()).unwrap();
    for (rows, needed) in [
        (&m.client_requests, codex_proto::generator::ROOT_REQUESTS),
        (
            &m.server_notifications,
            codex_proto::generator::ROOT_NOTIFICATIONS,
        ),
    ] {
        for n in needed {
            assert!(rows.iter().any(|r| r.method == *n), "missing {n}");
        }
    }
    assert_eq!(cx::method::TURN_STEER, "turn/steer");
    assert!(
        cx::SERVER_REQUESTS
            .iter()
            .any(|(m, _)| *m == "item/commandExecution/requestApproval")
    );
}

#[test]
fn unknown_fields_survive_a_round_trip() {
    let raw = json!({"delta": "hi", "itemId": "i1", "threadId": "t", "turnId": "u",
        "futureField": {"x": 1}});
    let n: cx::AgentMessageDeltaNotification = serde_json::from_value(raw.clone()).unwrap();
    assert_eq!(n.delta, "hi");
    assert_eq!(n.rest.get("futureField"), Some(&json!({"x": 1})));
    assert_eq!(serde_json::to_value(&n).unwrap(), raw);
}

#[test]
fn missing_and_null_required_fields_default() {
    let n: cx::AgentMessageDeltaNotification =
        serde_json::from_value(json!({"delta": null, "itemId": "i"})).unwrap();
    assert_eq!(n.delta, "");
    assert_eq!(n.thread_id, "");
}

#[test]
fn unknown_enum_values_and_union_tags_are_kept() {
    let s: cx::TurnStatus = serde_json::from_value(json!("pausedForever")).unwrap();
    assert_eq!(s, cx::TurnStatus::Unknown("pausedForever".into()));
    assert_eq!(serde_json::to_value(&s).unwrap(), json!("pausedForever"));
    let s: cx::TurnStatus = serde_json::from_value(json!("inProgress")).unwrap();
    assert_eq!(s, cx::TurnStatus::InProgress);

    let item: cx::ThreadItem =
        serde_json::from_value(json!({"type": "hologram", "id": "x"})).unwrap();
    assert!(matches!(&item, cx::ThreadItem::Unknown(_)));
    assert_eq!(item.tag(), Some("hologram"));

    // A known tag whose body no longer decodes is Unknown, not an error.
    let item: cx::ThreadItem =
        serde_json::from_value(json!({"type": "agentMessage", "id": 5, "text": {"no": 1}}))
            .unwrap();
    assert!(matches!(item, cx::ThreadItem::Unknown(_)));
}

#[test]
fn tagged_unions_round_trip_without_duplicating_the_tag() {
    let raw = json!({"type": "agentMessage", "id": "m1", "text": "hello", "phase": "final_answer"});
    let item: cx::ThreadItem = serde_json::from_value(raw.clone()).unwrap();
    let cx::ThreadItem::AgentMessage(m) = &item else {
        panic!("decoded as {item:?}");
    };
    assert_eq!(m.text, "hello");
    assert!(m.rest.is_empty(), "tag left in rest: {:?}", m.rest);
    assert_eq!(serde_json::to_value(&item).unwrap(), raw);

    let input = cx::UserInput::Text(cx::TextUserInput {
        text: "hi".into(),
        ..Default::default()
    });
    assert_eq!(
        serde_json::to_value(&input).unwrap(),
        json!({"type": "text", "text": "hi"})
    );
}
