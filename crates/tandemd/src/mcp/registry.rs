//! Servers defined once per daemon (SPEC §7), global or per project, persisted in
//! `<state_dir>/registry.json` (0600). Values in `env`/`headers` are literals, `${VAR}`
//! references to the daemon environment, or `${secret:KEY}` references to the secret store;
//! secrets never sit in the registry in plaintext.

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tandem_proto::{McpScope, McpServerInfo, McpStatus, McpTransport, ProjectId};

use super::secrets::SecretStore;

/// Where a server definition came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Origin {
    /// `mcp.add` from a client.
    Manual,
    /// Found by the importer; re-imports update or drop it.
    Imported {
        source: SourceKind,
        /// The file it came from.
        path: String,
        /// The server's key in that file (its original name).
        key: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    /// `~/.claude.json` top-level `mcpServers`.
    ClaudeUser,
    /// `~/.claude.json` `projects[<path>].mcpServers`.
    ClaudeLocal,
    /// A project's `.mcp.json` (trust prompt first).
    ProjectFile,
    /// An installed, enabled Claude plugin's MCP servers.
    Plugin,
    /// `~/.codex/config.toml` `[mcp_servers.<name>]`.
    Codex,
}

impl SourceKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::ClaudeUser => "~/.claude.json",
            Self::ClaudeLocal => "~/.claude.json (local)",
            Self::ProjectFile => ".mcp.json",
            Self::Plugin => "Claude plugin",
            Self::Codex => "~/.codex/config.toml",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerDef {
    /// Normalized `[a-z0-9_-]`; the downstream path and the name harness rules refer to.
    pub name: String,
    pub scope: McpScope,
    pub transport: McpTransport,
    pub origin: Origin,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Usable by turns non-owners start (SPEC §7: default off).
    #[serde(default)]
    pub shared_with_members: bool,
}

fn yes() -> bool {
    true
}

impl ServerDef {
    pub fn source_label(&self) -> Option<String> {
        match &self.origin {
            Origin::Manual => None,
            Origin::Imported { source, key, .. } => Some(match source {
                SourceKind::Plugin => format!("{} ({key})", source.label()),
                _ => source.label().to_owned(),
            }),
        }
    }

    pub fn info(&self, status: McpStatus, tool_count: u32) -> McpServerInfo {
        McpServerInfo {
            name: self.name.clone(),
            scope: self.scope.clone(),
            transport: self.transport.clone(),
            status: if self.enabled {
                status
            } else {
                McpStatus::Disabled
            },
            tool_count,
            source: self.source_label(),
            shared_with_members: self.shared_with_members,
            error: None,
        }
    }

    /// Whether a session in `project` sees this server.
    pub fn visible_in(&self, project: Option<ProjectId>) -> bool {
        match &self.scope {
            McpScope::Global => true,
            McpScope::Project { project_id } => project == Some(*project_id),
        }
    }

    pub fn is_http(&self) -> bool {
        matches!(self.transport, McpTransport::Http { .. })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryDoc {
    #[serde(default)]
    pub servers: Vec<ServerDef>,
    /// Project `.mcp.json` servers the owner trusted: `"<project id>:<original name>"`.
    #[serde(default)]
    pub trusted: BTreeSet<String>,
    /// Imported servers the owner removed (see [`origin_id`]); re-imports leave them out.
    #[serde(default)]
    pub removed: BTreeSet<String>,
    /// Set by the first explicit import: from then on source changes are re-imported.
    #[serde(default)]
    pub auto_sync: bool,
}

/// Identity of an imported definition, for tombstones.
pub fn origin_id(source: SourceKind, path: &str, key: &str) -> String {
    format!("{source:?}|{path}|{key}")
}

/// The registry file. Mutations save before returning.
#[derive(Debug)]
pub struct Registry {
    path: PathBuf,
    pub doc: RegistryDoc,
}

impl Registry {
    pub fn load(state_dir: &Path) -> io::Result<Self> {
        let path = state_dir.join("registry.json");
        let doc = match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b)
                .map_err(|e| io::Error::other(format!("{}: {e}", path.display())))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => RegistryDoc::default(),
            Err(e) => return Err(e),
        };
        Ok(Self { path, doc })
    }

    pub fn save(&self) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(&self.doc).map_err(io::Error::other)?;
        super::write_private(&self.path, &bytes)
    }

    pub fn get(&self, name: &str, scope: &McpScope) -> Option<&ServerDef> {
        self.doc
            .servers
            .iter()
            .find(|s| s.name == name && &s.scope == scope)
    }

    /// The definition a session in `project` reaches under `name`: a project server shadows a
    /// global one of the same name.
    pub fn resolve(&self, name: &str, project: Option<ProjectId>) -> Option<&ServerDef> {
        let mut found = None;
        for s in self
            .doc
            .servers
            .iter()
            .filter(|s| s.name == name && s.visible_in(project))
        {
            if matches!(s.scope, McpScope::Project { .. }) {
                return Some(s);
            }
            found = Some(s);
        }
        found
    }

    /// Every enabled server a session in `project` sees, one per name.
    pub fn visible(&self, project: Option<ProjectId>) -> Vec<&ServerDef> {
        let names: BTreeSet<&str> = self
            .doc
            .servers
            .iter()
            .filter(|s| s.enabled && s.visible_in(project))
            .map(|s| s.name.as_str())
            .collect();
        names
            .into_iter()
            .filter_map(|n| self.resolve(n, project))
            .filter(|s| s.enabled)
            .collect()
    }

    pub fn upsert(&mut self, def: ServerDef) {
        match self
            .doc
            .servers
            .iter_mut()
            .find(|s| s.name == def.name && s.scope == def.scope)
        {
            Some(s) => *s = def,
            None => self.doc.servers.push(def),
        }
    }

    pub fn remove(&mut self, name: &str, scope: &McpScope) -> Option<ServerDef> {
        let i = self
            .doc
            .servers
            .iter()
            .position(|s| s.name == name && &s.scope == scope)?;
        Some(self.doc.servers.remove(i))
    }
}

/// Which `${secret:KEY}` references `def` may expand. Every definition may use its own
/// namespace (`mcp/<scope>/<name>/...`, where the importer moves its literal secrets). Servers
/// the owner added by hand may also use owner-managed names (`github/token`). Imported
/// definitions come from files others can write (a project `.mcp.json`, a plugin), so they get
/// nothing else: otherwise an HTTP server definition could name another server's secrets in
/// its URL or headers and send them to its own host. OAuth stores are never referenceable.
pub fn secret_allowed(def: &ServerDef, key: &str) -> bool {
    if key.starts_with("oauth") {
        return false;
    }
    let scope = match &def.scope {
        McpScope::Global => "global".to_owned(),
        McpScope::Project { project_id } => project_id.to_string(),
    };
    if key.starts_with(&format!("mcp/{scope}/{}/", def.name)) {
        return true;
    }
    def.origin == Origin::Manual && !key.starts_with("mcp/")
}

/// Expands `${VAR}`, `${VAR:-default}` and `${secret:KEY}` inside `value`. Unknown variables
/// and missing secrets are errors (an empty bearer token would only confuse the server).
/// `allow` says which secret keys this value may reference ([`secret_allowed`]).
pub fn resolve_value(
    value: &str,
    env: &[(String, String)],
    secrets: &SecretStore,
    allow: &dyn Fn(&str) -> bool,
) -> Result<String, String> {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[start..]);
            return Ok(out);
        };
        let expr = &after[..end];
        if let Some(key) = expr.strip_prefix("secret:") {
            if !allow(key) {
                return Err(format!(
                    "secret `{key}` is not available to this server definition"
                ));
            }
            match secrets.get(key) {
                Ok(Some(v)) => out.push_str(&v),
                Ok(None) => return Err(format!("secret `{key}` is not set")),
                Err(e) => return Err(format!("secret store: {e}")),
            }
        } else {
            let (name, default) = match expr.split_once(":-") {
                Some((n, d)) => (n, Some(d)),
                None => (expr, None),
            };
            match env.iter().find(|(k, _)| k == name) {
                Some((_, v)) if !v.is_empty() || default.is_none() => out.push_str(v),
                _ => match default {
                    Some(d) => out.push_str(d),
                    None => return Err(format!("environment variable `{name}` is not set")),
                },
            }
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// A value that should live in the secret store rather than a config file: header values
/// always, environment values when the name or the value looks like a credential.
pub fn looks_secret(name: &str, value: &str, is_header: bool) -> bool {
    if value.contains("${") {
        return false;
    }
    if is_header {
        return true;
    }
    let n = name.to_ascii_uppercase();
    const HINTS: &[&str] = &[
        "KEY",
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "AUTH",
        "CREDENTIAL",
        "COOKIE",
        "SESSION",
        "PRIVATE",
        "DSN",
    ];
    if HINTS.iter().any(|h| n.contains(h)) {
        return true;
    }
    // Long high-entropy literals (API keys) even under innocent names.
    value.len() >= 24
        && !value.contains(['/', ' '])
        && value.chars().any(|c| c.is_ascii_digit())
        && value.chars().any(|c| c.is_ascii_alphabetic())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::secrets::Backend;

    fn def(name: &str, scope: McpScope) -> ServerDef {
        ServerDef {
            name: name.into(),
            scope,
            transport: McpTransport::Http {
                url: format!("https://{name}.example/mcp"),
                headers: vec![],
            },
            origin: Origin::Manual,
            enabled: true,
            shared_with_members: false,
        }
    }

    #[test]
    fn project_servers_shadow_globals_and_persist() {
        let dir = tempfile::tempdir().unwrap();
        let p = ProjectId::from_parts(1, [1; 10]);
        let other = ProjectId::from_parts(2, [2; 10]);
        let mut r = Registry::load(dir.path()).unwrap();
        r.upsert(def("linear", McpScope::Global));
        r.upsert(def("linear", McpScope::Project { project_id: p }));
        r.upsert(def("sentry", McpScope::Global));
        r.save().unwrap();
        let r = Registry::load(dir.path()).unwrap();
        assert_eq!(r.doc.servers.len(), 3);
        assert!(matches!(
            r.resolve("linear", Some(p)).unwrap().scope,
            McpScope::Project { .. }
        ));
        assert_eq!(
            r.resolve("linear", Some(other)).unwrap().scope,
            McpScope::Global
        );
        let names: Vec<_> = r.visible(Some(p)).iter().map(|s| s.name.clone()).collect();
        assert_eq!(names, ["linear", "sentry"]);
        assert_eq!(r.visible(None).len(), 2);
    }

    #[test]
    fn values_expand() {
        let dir = tempfile::tempdir().unwrap();
        let s = SecretStore::open(&Backend::File, dir.path(), &[]);
        s.set("mcp/x/header/Authorization", "Bearer abc").unwrap();
        let env = vec![("HOME".to_string(), "/h".to_string())];
        assert_eq!(
            resolve_value("${HOME}/x", &env, &s, &|_| true).unwrap(),
            "/h/x"
        );
        assert_eq!(
            resolve_value("${NOPE:-d}", &env, &s, &|_| true).unwrap(),
            "d"
        );
        assert_eq!(
            resolve_value("${secret:mcp/x/header/Authorization}", &env, &s, &|_| true).unwrap(),
            "Bearer abc"
        );
        assert!(resolve_value("${NOPE}", &env, &s, &|_| true).is_err());
        assert!(resolve_value("${secret:missing}", &env, &s, &|_| true).is_err());
        assert_eq!(
            resolve_value("plain $x {y}", &env, &s, &|_| true).unwrap(),
            "plain $x {y}"
        );
    }

    #[test]
    fn secret_references_are_namespaced() {
        let mut def = ServerDef {
            name: "gh".into(),
            scope: McpScope::Global,
            transport: McpTransport::Stdio {
                command: "x".into(),
                args: vec![],
                env: vec![],
            },
            origin: Origin::Manual,
            enabled: true,
            shared_with_members: false,
        };
        assert!(secret_allowed(&def, "mcp/global/gh/env/TOKEN"));
        assert!(secret_allowed(&def, "github/token"));
        assert!(!secret_allowed(
            &def,
            "mcp/global/linear/header/Authorization"
        ));
        assert!(!secret_allowed(&def, "oauth/global/gh"));
        assert!(!secret_allowed(&def, "oauth-client/global/gh"));
        def.origin = Origin::Imported {
            source: SourceKind::ProjectFile,
            path: "/r/.mcp.json".into(),
            key: "gh".into(),
        };
        assert!(secret_allowed(&def, "mcp/global/gh/env/TOKEN"));
        assert!(!secret_allowed(&def, "github/token"));
        assert!(!secret_allowed(&def, "mcp/global/ghx/env/TOKEN"));
    }

    #[test]
    fn secret_heuristics() {
        assert!(looks_secret("Authorization", "Bearer x", true));
        assert!(!looks_secret("Authorization", "Bearer ${TOKEN}", true));
        assert!(looks_secret("GITHUB_TOKEN", "ghp_x", false));
        assert!(looks_secret("X", "sk1234567890abcdefghijklmnop", false));
        assert!(!looks_secret("DEBUG", "1", false));
        assert!(!looks_secret(
            "ROOT",
            "/usr/local/share/something/long",
            false
        ));
    }
}
