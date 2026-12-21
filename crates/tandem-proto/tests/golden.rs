//! Golden round-trip: every catalog variant is encoded to `tests/golden/<dir>/<tag>.json`, the
//! files must match byte for byte, and decoding a file must give back the same value. The TS
//! side (apps/ui) decodes the same files against the generated types.
//!
//! Regenerate after an intentional change with `TANDEM_BLESS=1 cargo test -p tandem-proto`.

mod samples;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use specta::datatype::DataType;
use tandem_proto::*;

fn golden_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden")
}

fn bless() -> bool {
    std::env::var_os("TANDEM_BLESS").is_some()
}

fn tag_of<T: Serialize>(v: &T) -> String {
    match serde_json::to_value(v).unwrap().get("type") {
        Some(Value::String(s)) => s.clone(),
        other => panic!("no string type tag: {other:?}"),
    }
}

/// Writes or checks one directory of fixtures; returns the file stems.
fn check_dir<M>(dir: &str, cases: Vec<(String, M)>) -> BTreeSet<String>
where
    M: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let path = golden_dir().join(dir);
    std::fs::create_dir_all(&path).unwrap();
    let mut names = BTreeSet::new();
    for (name, msg) in cases {
        assert!(names.insert(name.clone()), "duplicate fixture {dir}/{name}");
        let file = path.join(format!("{name}.json"));
        let mut json = serde_json::to_string_pretty(&msg).unwrap();
        json.push('\n');
        if bless() {
            std::fs::write(&file, &json).unwrap();
        }
        let on_disk = std::fs::read_to_string(&file).unwrap_or_else(|_| {
            panic!(
                "missing {}; run with TANDEM_BLESS=1 to create it",
                file.display()
            )
        });
        assert_eq!(
            on_disk, json,
            "{dir}/{name}.json is stale; re-bless if intended"
        );
        let decoded: M = serde_json::from_str(&on_disk).unwrap();
        assert_eq!(decoded, msg, "{dir}/{name}.json does not round-trip");
        // The compact form used on the wire round-trips too.
        let compact = serde_json::to_vec(&msg).unwrap();
        assert_eq!(serde_json::from_slice::<M>(&compact).unwrap(), msg);
    }
    let on_disk: BTreeSet<String> = std::fs::read_dir(&path)
        .unwrap()
        .filter_map(|e| e.ok()?.path().file_stem()?.to_str().map(str::to_owned))
        .collect();
    if bless() {
        for stale in on_disk.difference(&names) {
            std::fs::remove_file(path.join(format!("{stale}.json"))).unwrap();
        }
    } else {
        assert_eq!(on_disk, names, "{dir}: fixture files and samples differ");
    }
    names
}

/// Number of variants specta sees for a named enum: the coverage target for its directory.
fn variant_count(name: &str) -> usize {
    let types = tandem_proto::ts::types();
    let ndt = types
        .into_sorted_iter()
        .find(|t| t.name == name)
        .unwrap_or_else(|| panic!("{name} not exported"));
    match &ndt.ty {
        Some(DataType::Enum(e)) => e.variants.len(),
        other => panic!("{name} is not an enum: {other:?}"),
    }
}

#[test]
fn every_rpc_round_trips() {
    let cases: Vec<_> = samples::rpcs()
        .into_iter()
        .enumerate()
        .map(|(i, rpc)| {
            assert_eq!(
                rpc.type_name(),
                tag_of(&rpc),
                "Rpc::type_name drifted from serde"
            );
            let op_id = rpc.is_mutation().then(samples::op);
            (
                tag_of(&rpc),
                ClientMsg::Call {
                    id: i as u32 + 1,
                    op_id,
                    rpc,
                },
            )
        })
        .collect();
    let names = check_dir("rpc", cases);
    assert_eq!(
        names.len(),
        variant_count("Rpc"),
        "an Rpc variant has no golden sample"
    );
}

#[test]
fn every_rpc_ok_round_trips() {
    let cases: Vec<_> = samples::oks()
        .into_iter()
        .enumerate()
        .map(|(i, ok)| {
            (
                tag_of(&ok),
                ServerMsg::Ok {
                    id: i as u32 + 1,
                    result: ok,
                },
            )
        })
        .collect();
    let names = check_dir("ok", cases);
    assert_eq!(
        names.len(),
        variant_count("RpcOk"),
        "an RpcOk variant has no golden sample"
    );
}

#[test]
fn every_event_round_trips() {
    let cases: Vec<_> = samples::events()
        .into_iter()
        .enumerate()
        .map(|(i, ev)| {
            assert_eq!(
                ev.type_name(),
                tag_of(&ev),
                "Event::type_name drifted from serde"
            );
            (
                tag_of(&ev),
                ServerMsg::Event(samples::envelope(i as u64 + 1, ev)),
            )
        })
        .collect();
    let names = check_dir("event", cases);
    assert_eq!(
        names.len(),
        variant_count("Event"),
        "an Event variant has no golden sample"
    );
}

#[test]
fn every_top_level_message_round_trips() {
    let client: Vec<_> = samples::client_msgs()
        .into_iter()
        .map(|m| (tag_of(&m), m))
        .collect();
    assert_eq!(
        check_dir("client", client).len(),
        variant_count("ClientMsg")
    );
    let server: Vec<_> = samples::server_msgs()
        .into_iter()
        .map(|m| (tag_of(&m), m))
        .collect();
    assert_eq!(
        check_dir("server", server).len(),
        variant_count("ServerMsg")
    );
    check_dir("extra", samples::extra_server_msgs());
}

#[test]
fn every_rpc_has_a_category_and_mutations_are_classified() {
    for rpc in samples::rpcs() {
        let c = rpc.category();
        if matches!(
            c,
            ActionCategory::Read | ActionCategory::Presence | ActionCategory::GitRead
        ) {
            assert!(
                !rpc.is_mutation(),
                "{} is a read but marked mutation",
                rpc.type_name()
            );
        }
    }
    assert!(
        Rpc::TurnSend {
            thread_id: samples::thread(),
            input: TurnInput::default()
        }
        .is_mutation()
    );
    assert!(!Rpc::AccountList.is_mutation());
}

#[test]
fn ids_are_crockford_strings_on_the_wire() {
    let v = serde_json::to_value(ServerMsg::Resync {
        thread_id: samples::thread(),
        from_seq: Seq(1),
    })
    .unwrap();
    let id = v["thread_id"].as_str().unwrap();
    assert_eq!(id.len(), 26);
    assert!(
        id.bytes()
            .all(|b| b"0123456789ABCDEFGHJKMNPQRSTVWXYZ".contains(&b))
    );
    assert_eq!(v["from_seq"], 1);
}

#[test]
fn unknown_fields_are_tolerated_for_skew() {
    // Newer peers may add fields; older decoders must ignore them (capability-gated features).
    let json = r#"{"type":"resync","thread_id":"%T","from_seq":3,"added_in_v2":true}"#
        .replace("%T", &samples::thread().to_string());
    let msg: ServerMsg = serde_json::from_str(&json).unwrap();
    assert_eq!(
        msg,
        ServerMsg::Resync {
            thread_id: samples::thread(),
            from_seq: Seq(3)
        }
    );
}

#[test]
fn generated_typescript_is_fresh() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(tandem_proto::ts::TS_OUT);
    let generated = tandem_proto::ts::export().unwrap();
    if bless() {
        std::fs::write(&path, &generated).unwrap();
    }
    let on_disk = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(
        on_disk == generated,
        "{} is stale: run `cargo run -p tandem-proto --bin gen-ts`",
        tandem_proto::ts::TS_OUT
    );
}

/// Every RPC that can answer with a secret-class result, and the result's tag. Adding a secret
/// `RpcOk` variant (or a new RPC answering one) without a row here fails the test below.
const SECRET_REPLIES: &[(&str, &str)] = &[
    ("account.sign_in_start", "sign_in"),
    ("mcp.sign_in_start", "sign_in"),
    ("mcp.export", "mcp_bundle"),
    ("pairing.start", "pairing_offer"),
    ("pairing.claim", "enroll"),
    ("invite.knock", "enroll"),
    ("invite.create", "invite"),
    ("relay.grant", "relay_grant"),
];

#[test]
fn secret_results_only_answer_channel_zero_calls() {
    use tandem_proto::channels::{ChannelClass, client_class};
    for ok in samples::oks() {
        if ok.carries_secret() {
            let tag = tag_of(&ok);
            assert!(
                SECRET_REPLIES.iter().any(|(_, t)| *t == tag),
                "secret result {tag} has no row in SECRET_REPLIES"
            );
        }
    }
    let rpcs = samples::rpcs();
    for (name, _) in SECRET_REPLIES {
        let rpc = rpcs
            .iter()
            .find(|r| r.type_name() == *name)
            .unwrap_or_else(|| panic!("no sample for {name}"));
        assert!(rpc.reply_is_secret(), "{name} must be reply_is_secret");
        let call = ClientMsg::Call {
            id: 1,
            op_id: None,
            rpc: rpc.clone(),
        };
        assert_eq!(client_class(&call), ChannelClass::Secret, "{name}");
    }
    for rpc in &rpcs {
        if rpc.reply_is_secret() {
            assert!(
                SECRET_REPLIES.iter().any(|(n, _)| *n == rpc.type_name()),
                "{} is reply_is_secret but has no row",
                rpc.type_name()
            );
        }
    }
}

/// `tests/golden/channels/secret_rpcs.json`: the RPC tags the client sends on channel 0. The TS
/// side (`apps/ui/src/protocol/mux.ts`) has no classifier copy; its vitest compares its list with
/// this generated file, so a variant added to `Rpc::carries_secret` / `Rpc::reply_is_secret`
/// later fails the TS check until the TS list follows.
#[test]
fn secret_rpc_list_fixture_is_fresh() {
    let mut carries: Vec<&str> = Vec::new();
    let mut reply: Vec<&str> = Vec::new();
    for rpc in samples::rpcs() {
        if rpc.carries_secret() {
            carries.push(rpc.type_name());
        }
        if rpc.reply_is_secret() {
            reply.push(rpc.type_name());
        }
    }
    carries.sort_unstable();
    carries.dedup();
    reply.sort_unstable();
    reply.dedup();
    let mut channel_zero: Vec<&str> = carries.iter().chain(reply.iter()).copied().collect();
    channel_zero.sort_unstable();
    channel_zero.dedup();
    let value = serde_json::json!({
        "carries_secret": carries,
        "reply_is_secret": reply,
        "channel_zero": channel_zero,
    });
    let mut json = serde_json::to_string_pretty(&value).unwrap();
    json.push('\n');
    let dir = golden_dir().join("channels");
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("secret_rpcs.json");
    if bless() {
        std::fs::write(&file, &json).unwrap();
    }
    let on_disk = std::fs::read_to_string(&file).unwrap_or_default();
    assert_eq!(
        on_disk,
        json,
        "{} is stale; run TANDEM_BLESS=1 cargo test -p tandem-proto",
        file.display()
    );
}
