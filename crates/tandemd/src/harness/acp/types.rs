//! The few ACP v1 wire types the driver decodes (R3 §3.6), declared locally with serde.
//!
//! Field names and enum spellings follow the ACP schema (`agent-client-protocol-schema` 1.22,
//! `v1`). That crate is not used as a dependency because it turns on serde_json's
//! `preserve_order` feature for the whole workspace, which changes map ordering in every crate
//! (goldens, generators, the store). Only the fields the driver reads are declared; unknown
//! fields are ignored, and decoding is lenient (missing optional parts default) because each
//! use already falls back when a message does not decode.

use std::path::PathBuf;

use serde::Deserialize;
use serde_json::Value;

/// `initialize` result.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct InitializeResponse {
    pub agent_capabilities: AgentCapabilities,
    pub agent_info: Option<Implementation>,
    pub auth_methods: Vec<Value>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AgentCapabilities {
    pub load_session: bool,
    pub mcp_capabilities: McpCapabilities,
    pub prompt_capabilities: PromptCapabilities,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct McpCapabilities {
    pub http: bool,
    pub sse: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PromptCapabilities {
    pub image: bool,
    pub audio: bool,
    pub embedded_context: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Implementation {
    pub name: String,
}

/// One option of `session/request_permission`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionOption {
    pub option_id: String,
    pub name: String,
    pub kind: PermissionOptionKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionOptionKind {
    AllowOnce,
    AllowAlways,
    RejectOnce,
    RejectAlways,
    #[serde(other)]
    Other,
}

/// `modes` of `session/new` / `session/load`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionModeState {
    pub current_mode_id: String,
    #[serde(default)]
    pub available_modes: Vec<SessionMode>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SessionMode {
    pub id: String,
}

/// `agent_message_chunk` / `agent_thought_chunk` update.
#[derive(Debug, Clone, Deserialize)]
pub struct ContentChunk {
    pub content: ContentBlock,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text(TextContent),
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TextContent {
    pub text: String,
}

/// `plan` update.
#[derive(Debug, Clone, Deserialize)]
pub struct Plan {
    pub entries: Vec<PlanEntry>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PlanEntry {
    pub content: String,
    pub status: PlanEntryStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanEntryStatus {
    Pending,
    InProgress,
    Completed,
    #[serde(other)]
    Other,
}

/// `available_commands_update`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AvailableCommandsUpdate {
    pub available_commands: Vec<AvailableCommand>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AvailableCommand {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// `{"hint": "..."}` for unstructured input.
    #[serde(default)]
    pub input: Option<Value>,
}

/// `current_mode_update`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CurrentModeUpdate {
    pub current_mode_id: String,
}

/// `usage_update` (context window).
#[derive(Debug, Clone, Deserialize)]
pub struct UsageUpdate {
    pub size: u64,
    pub used: u64,
}

/// `fs/read_text_file` params.
#[derive(Debug, Clone, Deserialize)]
pub struct ReadTextFileRequest {
    pub path: PathBuf,
    #[serde(default)]
    pub line: Option<u32>,
    #[serde(default)]
    pub limit: Option<u32>,
}

/// `fs/write_text_file` params.
#[derive(Debug, Clone, Deserialize)]
pub struct WriteTextFileRequest {
    pub path: PathBuf,
    pub content: String,
}

/// `terminal/create` params.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateTerminalRequest {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: Vec<EnvVariable>,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub output_byte_limit: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct EnvVariable {
    pub name: String,
    pub value: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn decodes_the_schema_spellings() {
        let r: InitializeResponse = serde_json::from_value(json!({"protocolVersion": 1,
            "agentCapabilities": {"loadSession": true, "mcpCapabilities": {"http": true},
                "promptCapabilities": {"image": true}},
            "agentInfo": {"name": "x", "version": "1"}, "authMethods": [{"id": "a"}]}))
        .unwrap();
        assert!(r.agent_capabilities.load_session);
        assert!(r.agent_capabilities.mcp_capabilities.http);
        assert!(r.agent_capabilities.prompt_capabilities.image);
        assert_eq!(r.agent_info.unwrap().name, "x");
        assert_eq!(r.auth_methods.len(), 1);
        let o: Vec<PermissionOption> = serde_json::from_value(json!([
            {"optionId": "a", "name": "A", "kind": "allow_always"},
            {"optionId": "b", "name": "B", "kind": "something_new"}]))
        .unwrap();
        assert_eq!(o[0].kind, PermissionOptionKind::AllowAlways);
        assert_eq!(o[1].kind, PermissionOptionKind::Other);
        let c: ContentChunk =
            serde_json::from_value(json!({"content": {"type": "text", "text": "hi"}})).unwrap();
        assert!(matches!(c.content, ContentBlock::Text(t) if t.text == "hi"));
        let c: ContentChunk =
            serde_json::from_value(json!({"content": {"type": "image", "data": ""}})).unwrap();
        assert!(matches!(c.content, ContentBlock::Other));
        let p: Plan = serde_json::from_value(json!({"entries": [
            {"content": "a", "status": "in_progress", "priority": "high"}]}))
        .unwrap();
        assert_eq!(p.entries[0].status, PlanEntryStatus::InProgress);
        let t: CreateTerminalRequest = serde_json::from_value(json!({"sessionId": "s",
            "command": "ls", "args": ["-l"], "env": [{"name": "A", "value": "1"}],
            "outputByteLimit": 10}))
        .unwrap();
        assert_eq!(
            (t.args.len(), t.env.len(), t.output_byte_limit),
            (1, 1, Some(10))
        );
    }
}
