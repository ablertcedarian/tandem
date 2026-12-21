//! Tool search for agents with a tool limit (Gemini via Antigravity loads at most 128 MCP
//! tools; box's servers expose ~500). Instead of one MCP endpoint per upstream server, such a
//! session gets only tandem's own server, which then offers two more tools:
//!
//! - `search_tools {query, server?, limit?}`: ranked matches across every upstream server the
//!   turn may see, with each tool's input schema;
//! - `call_tool {server, tool, arguments}`: calls one of them through the gateway's normal
//!   `tools/call` path, so the same policy, approvals and sign-in handling apply.
//!
//! The gateway decides per session ([`needs_search`]) and keeps direct endpoints when the
//! servers fit, since a direct tool costs the agent one step less.

use serde_json::{Value, json};

pub const SEARCH_TOOL: &str = "search_tools";
pub const CALL_TOOL: &str = "call_tool";

/// Most tools an agent with a limit is handed directly (below Antigravity's 128, leaving room
/// for tandem's own tools and the agent's built-ins).
pub const TOOL_BUDGET: usize = 100;
/// What an upstream server with nothing cached yet is assumed to add.
pub const UNKNOWN_SERVER_TOOLS: usize = 40;
const DEFAULT_LIMIT: usize = 8;
const MAX_LIMIT: usize = 25;
const MAX_DESCRIPTION: usize = 400;

/// Whether a session for an agent with a tool limit should use tool search, given the tool
/// counts of the servers it would see (`None`: not cached yet).
pub fn needs_search(limited: bool, counts: &[Option<usize>]) -> bool {
    limited
        && counts
            .iter()
            .map(|c| c.unwrap_or(UNKNOWN_SERVER_TOOLS))
            .sum::<usize>()
            > TOOL_BUDGET
}

/// The two tool definitions, listing the servers they cover.
pub fn definitions(servers: &[String]) -> Vec<Value> {
    let list = if servers.is_empty() {
        "none connected yet".to_owned()
    } else {
        servers.join(", ")
    };
    vec![
        json!({
            "name": SEARCH_TOOL,
            "description": format!(
                "Find tools on the user's connected MCP servers ({list}). Their tools are not \
                 loaded directly: search here first, then run one with `{CALL_TOOL}`. Returns \
                 matching tools with their input schemas (or, for lower matches in a long list, a \
                 summary: search the exact tool name to see its full schema)."
            ),
            "inputSchema": {"type": "object", "required": ["query"], "properties": {
                "query": {"type": "string", "description": "What you want to do, or words from \
                    a tool name (e.g. \"fetch notion page\", \"sentry issues\")."},
                "server": {"type": "string", "description": "Only search this server."},
                "limit": {"type": "integer", "minimum": 1, "maximum": MAX_LIMIT,
                    "description": "Most results (default 8)."}
            }},
            "annotations": {"readOnlyHint": true}
        }),
        json!({
            "name": CALL_TOOL,
            "description": format!(
                "Run a tool found with `{SEARCH_TOOL}` on one of the user's MCP servers. Pass \
                 its server and name exactly as returned, and arguments matching its input \
                 schema."
            ),
            "inputSchema": {"type": "object", "required": ["server", "tool"], "properties": {
                "server": {"type": "string"},
                "tool": {"type": "string"},
                "arguments": {"type": "object"}
            }}
        }),
    ]
}

/// The search request, validated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchArgs {
    pub query: String,
    pub server: Option<String>,
    pub limit: usize,
}

impl SearchArgs {
    pub fn parse(args: &Value) -> Result<Self, String> {
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .ok_or("`query` is required")?
            .to_owned();
        let server = args
            .get("server")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .map_or(DEFAULT_LIMIT, |l| (l as usize).clamp(1, MAX_LIMIT));
        Ok(Self {
            query,
            server,
            limit,
        })
    }
}

fn words(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// How well `tool` on `server` matches the query words (0: no match).
fn score(query: &[String], server: &str, tool: &Value) -> u32 {
    let name = tool.get("name").and_then(Value::as_str).unwrap_or("");
    let desc = tool
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("");
    let name_words = words(name);
    let server_words = words(server);
    let desc_lower = desc.to_lowercase();
    let mut total = 0;
    for q in query {
        let s = if name_words.iter().any(|w| w == q) {
            6
        } else if name_words
            .iter()
            .any(|w| w.starts_with(q.as_str()) || q.starts_with(w.as_str()) && w.len() >= 4)
        {
            4
        } else if server_words.iter().any(|w| w == q) {
            3
        } else if desc_lower.contains(q.as_str()) {
            2
        } else {
            0
        };
        total += s;
    }
    total
}

fn trim_description(d: &str) -> String {
    if d.len() <= MAX_DESCRIPTION {
        return d.to_owned();
    }
    let mut end = MAX_DESCRIPTION;
    while !d.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &d[..end])
}

/// Ranks `catalog` (server name, its tools) for `args`, best first.
pub fn search(args: &SearchArgs, catalog: &[(String, Vec<Value>)]) -> Vec<Value> {
    let query = words(&args.query);
    let mut hits: Vec<(u32, &str, &Value)> = catalog
        .iter()
        .filter(|(s, _)| args.server.as_deref().is_none_or(|want| want == s))
        .flat_map(|(s, tools)| tools.iter().map(move |t| (s.as_str(), t)))
        .map(|(s, t)| (score(&query, s, t), s, t))
        .filter(|(sc, _, _)| *sc > 0)
        .collect();
    // Stable: equal scores keep server order, then the server's own tool order.
    hits.sort_by_key(|h| std::cmp::Reverse(h.0));
    hits.into_iter()
        .take(args.limit)
        .map(|(_, s, t)| {
            json!({
                "server": s,
                "tool": t.get("name").cloned().unwrap_or(Value::Null),
                "description": trim_description(
                    t.get("description").and_then(Value::as_str).unwrap_or("")
                ),
                "inputSchema": t.get("inputSchema").cloned().unwrap_or(json!({"type": "object"})),
            })
        })
        .collect()
}

/// Most bytes of `search_tools` output: Antigravity cuts a tool result at about 10 KB, and a
/// model that cannot see the middle of the list guesses tool names.
pub const OUTPUT_BUDGET: usize = 8 * 1024;

/// Shrinks `results` (best first) to fit `budget` bytes of compact JSON: from the worst hit
/// up, a full input schema becomes a summary (argument names, required ones), keeping the
/// best hits callable as they are. A summarized hit's full schema is one more search away (its
/// exact name ranks it first).
pub fn fit(results: &mut [Value], budget: usize) {
    let size = |r: &[Value]| serde_json::to_string(r).map_or(0, |s| s.len());
    for i in (0..results.len()).rev() {
        if size(results) <= budget {
            return;
        }
        let Some(schema) = results[i].get("inputSchema") else {
            continue;
        };
        let names: Vec<&str> = schema
            .get("properties")
            .and_then(Value::as_object)
            .map(|p| p.keys().map(String::as_str).collect())
            .unwrap_or_default();
        let summary = json!({
            "arguments": names,
            "required": schema.get("required").cloned().unwrap_or(json!([])),
        });
        let r = results[i].as_object_mut().expect("a hit is an object");
        r.remove("inputSchema");
        r.insert("schema_summary".into(), summary);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(name: &str, desc: &str) -> Value {
        json!({"name": name, "description": desc, "inputSchema": {"type": "object"}})
    }

    #[test]
    fn big_results_keep_the_best_schemas_and_summarize_the_rest() {
        let big = json!({"type": "object", "required": ["q"], "properties": {
            "q": {"type": "string", "description": "x".repeat(3000)},
            "n": {"type": "integer"}
        }});
        let mut r: Vec<Value> = (0..6)
            .map(|i| json!({"server": "s", "tool": format!("t{i}"), "description": "d", "inputSchema": big}))
            .collect();
        fit(&mut r, OUTPUT_BUDGET);
        assert!(serde_json::to_string(&r).unwrap().len() <= OUTPUT_BUDGET);
        assert!(r[0].get("inputSchema").is_some(), "the best hit keeps its schema");
        assert_eq!(r[5]["schema_summary"], json!({"arguments": ["n", "q"], "required": ["q"]}));
        assert_eq!(r.len(), 6, "every hit is still listed");
    }

    fn catalog() -> Vec<(String, Vec<Value>)> {
        vec![
            (
                "grafana".into(),
                vec![
                    t("query_loki_logs", "Run a LogQL query"),
                    t("search_dashboards", "Search dashboards by title"),
                ],
            ),
            (
                "notion".into(),
                vec![
                    t(
                        "notion-fetch",
                        "Fetch a Notion page or database by URL or id",
                    ),
                    t("notion-search", "Search the workspace"),
                ],
            ),
        ]
    }

    #[test]
    fn search_is_needed_only_for_limited_agents_over_budget() {
        assert!(!needs_search(false, &[Some(500)]));
        assert!(!needs_search(true, &[Some(40), Some(30)]));
        assert!(needs_search(true, &[Some(162), Some(78)]));
        // Unknown servers count as UNKNOWN_SERVER_TOOLS each.
        assert!(needs_search(true, &[None, None, None]));
    }

    #[test]
    fn ranks_name_matches_first_and_filters_by_server() {
        let a = SearchArgs::parse(&json!({"query": "fetch notion page"})).unwrap();
        let r = search(&a, &catalog());
        assert_eq!(r[0]["tool"], "notion-fetch");
        assert_eq!(r[0]["server"], "notion");

        let a = SearchArgs::parse(&json!({"query": "search", "server": "grafana"})).unwrap();
        let r = search(&a, &catalog());
        assert_eq!(r.len(), 1);
        assert_eq!(r[0]["tool"], "search_dashboards");
    }

    #[test]
    fn parse_validates_and_clamps() {
        assert!(SearchArgs::parse(&json!({"query": "  "})).is_err());
        let a = SearchArgs::parse(&json!({"query": "x", "limit": 999})).unwrap();
        assert_eq!(a.limit, MAX_LIMIT);
        assert_eq!(
            SearchArgs::parse(&json!({"query": "x"})).unwrap().limit,
            DEFAULT_LIMIT
        );
    }

    #[test]
    fn definitions_name_the_servers() {
        let d = definitions(&["notion".into(), "sentry".into()]);
        assert!(
            d[0]["description"]
                .as_str()
                .unwrap()
                .contains("notion, sentry")
        );
        assert_eq!(d[1]["name"], CALL_TOOL);
    }
}
