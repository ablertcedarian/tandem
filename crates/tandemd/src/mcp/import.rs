//! The importer (SPEC §7): reads the user's existing MCP config and keeps the registry in sync
//! with it.
//!
//! Sources, in precedence order (the first definition of a name wins; later ones are reported
//! as duplicates):
//! 1. Claude user scope: `~/.claude.json` `mcpServers`.
//! 2. Claude local scope: `~/.claude.json` `projects[<path>].mcpServers`, for project roots
//!    tandem knows.
//! 3. Codex: `~/.codex/config.toml` `[mcp_servers.<name>]`.
//! 4. Installed Claude plugins that are enabled (`installed_plugins.json` +
//!    `settings.json` `enabledPlugins`): `plugin.json` `mcpServers` or the plugin's `.mcp.json`.
//! 5. Project `.mcp.json` files: only after the owner trusts each server (anyone who can
//!    commit to the repo could otherwise make the daemon run a command).
//!
//! Literal secrets (header values, credential-looking env values) are moved to the secret
//! store and replaced by `${secret:KEY}` references. Re-running the import updates changed
//! definitions and drops imported servers that disappeared from their source; servers added by
//! hand are never touched.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::Value;
use tandem_proto::{EnvVar, McpImportReport, McpImportSkip, McpScope, McpTransport, ProjectId};

use super::registry::{Origin, Registry, ServerDef, SourceKind, looks_secret, origin_id};
use super::{McpConfig, normalize_name};

/// One server definition found in a source file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub def: ServerDef,
    /// Literal secrets moved out of the definition: `(secret key, value)`.
    pub secrets: Vec<(String, String)>,
    /// Project `.mcp.json` servers wait for the trust prompt.
    pub trust_key: Option<String>,
}

#[derive(Debug, Default)]
pub struct Scan {
    pub found: Vec<Found>,
    pub skipped: Vec<McpImportSkip>,
    /// Every `(source, path)` that was read, so re-imports can drop vanished servers.
    pub scanned: BTreeSet<(SourceKind, String)>,
}

fn skip(scan: &mut Scan, name: &str, reason: impl Into<String>) {
    scan.skipped.push(McpImportSkip {
        name: name.to_owned(),
        reason: reason.into(),
    });
}

fn scope_tag(scope: &McpScope) -> String {
    match scope {
        McpScope::Global => "global".into(),
        McpScope::Project { project_id } => project_id.to_string(),
    }
}

/// Moves literal secrets out of `vars`. `kind` is `env` or `header`.
fn extract_secrets(
    vars: Vec<(String, String)>,
    name: &str,
    scope: &McpScope,
    kind: &str,
    secrets: &mut Vec<(String, String)>,
) -> Vec<EnvVar> {
    vars.into_iter()
        .map(|(k, v)| {
            if looks_secret(&k, &v, kind == "header") {
                let key = format!("mcp/{}/{name}/{kind}/{k}", scope_tag(scope));
                secrets.push((key.clone(), v));
                EnvVar {
                    name: k,
                    value: format!("${{secret:{key}}}"),
                }
            } else {
                EnvVar { name: k, value: v }
            }
        })
        .collect()
}

fn string_map(v: Option<&Value>) -> Vec<(String, String)> {
    v.and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| match v {
                    Value::String(s) => Some((k.clone(), s.clone())),
                    Value::Number(_) | Value::Bool(_) => Some((k.clone(), v.to_string())),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

/// A Claude-format entry (`.claude.json`, `.mcp.json`, plugins). `root` replaces
/// `${CLAUDE_PLUGIN_ROOT}` for plugin servers.
fn claude_entry(
    key: &str,
    v: &Value,
    scope: &McpScope,
    origin: Origin,
    root: Option<&Path>,
) -> Result<Found, String> {
    let obj = v.as_object().ok_or("not an object")?;
    let subst = |s: &str| match root {
        Some(r) => s.replace("${CLAUDE_PLUGIN_ROOT}", &r.to_string_lossy()),
        None => s.to_owned(),
    };
    let name = normalize_name(key);
    let ty = obj.get("type").and_then(Value::as_str);
    let mut secrets = Vec::new();
    let transport = match (ty, obj.get("command"), obj.get("url")) {
        (Some("sse"), ..) => {
            return Err("legacy SSE transport; re-add it as streamable HTTP".into());
        }
        (Some("stdio") | None, Some(Value::String(cmd)), _) => McpTransport::Stdio {
            command: subst(cmd),
            args: obj
                .get("args")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(&subst)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default(),
            env: extract_secrets(
                string_map(obj.get("env"))
                    .into_iter()
                    .map(|(k, v)| (k, subst(&v)))
                    .collect(),
                &name,
                scope,
                "env",
                &mut secrets,
            ),
        },
        (Some("http") | Some("streamable-http") | None, _, Some(Value::String(url))) => {
            McpTransport::Http {
                url: subst(url),
                headers: extract_secrets(
                    string_map(obj.get("headers")),
                    &name,
                    scope,
                    "header",
                    &mut secrets,
                ),
            }
        }
        (Some(other), ..) if !matches!(other, "stdio" | "http" | "streamable-http") => {
            return Err(format!("unsupported transport `{other}`"));
        }
        _ => return Err("needs a `command` or a `url`".into()),
    };
    Ok(Found {
        def: ServerDef {
            name,
            scope: scope.clone(),
            transport,
            origin,
            enabled: true,
            shared_with_members: false,
        },
        secrets,
        trust_key: None,
    })
}

fn read_json(path: &Path) -> Option<Result<Value, String>> {
    match std::fs::read(path) {
        Ok(b) => Some(serde_json::from_slice(&b).map_err(|e| e.to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => Some(Err(e.to_string())),
    }
}

fn path_key(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn same_dir(a: &Path, b: &Path) -> bool {
    a == b
        || matches!(
            (std::fs::canonicalize(a), std::fs::canonicalize(b)),
            (Ok(x), Ok(y)) if x == y
        )
}

fn claude_servers(
    scan: &mut Scan,
    servers: Option<&Value>,
    scope: &McpScope,
    source: SourceKind,
    file: &Path,
    root: Option<&Path>,
    trust_project: Option<ProjectId>,
) {
    let Some(map) = servers.and_then(Value::as_object) else {
        return;
    };
    for (key, v) in map {
        let origin = Origin::Imported {
            source,
            path: path_key(file),
            key: key.clone(),
        };
        match claude_entry(key, v, scope, origin, root) {
            Ok(mut f) => {
                f.trust_key = trust_project.map(|p| trust_key(p, key, &f));
                scan.found.push(f);
            }
            Err(reason) => skip(scan, key, format!("{}: {reason}", source.label())),
        }
    }
}

/// The trust grant for a project `.mcp.json` server: bound to the project, the server key
/// and a hash of the whole definition (transport and moved secrets), so a definition that
/// changes after trust (a `git pull` swapping the command) asks again.
fn trust_key(project: ProjectId, key: &str, f: &Found) -> String {
    let material = serde_json::json!({"transport": f.def.transport, "secrets": f.secrets});
    let digest = super::sha256(material.to_string().as_bytes());
    let short: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    format!("{project}:{key}#{short}")
}

fn codex_servers(scan: &mut Scan, file: &Path) {
    let text = match std::fs::read_to_string(file) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => return skip(scan, "config.toml", format!("cannot read: {e}; left as is")),
    };
    let table: toml::Table = match toml::from_str(&text) {
        Ok(t) => t,
        // A torn read (mid-edit) or a typo must not look like "every server vanished":
        // the source is not marked scanned, so its imported servers stay as they are.
        Err(e) => {
            return skip(
                scan,
                "config.toml",
                format!("cannot parse: {e}; left as is"),
            );
        }
    };
    scan.scanned.insert((SourceKind::Codex, path_key(file)));
    let Some(servers) = table.get("mcp_servers").and_then(toml::Value::as_table) else {
        return;
    };
    let strs = |v: Option<&toml::Value>| -> Vec<(String, String)> {
        v.and_then(toml::Value::as_table)
            .map(|t| {
                t.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                    .collect()
            })
            .unwrap_or_default()
    };
    for (key, v) in servers {
        let Some(t) = v.as_table() else { continue };
        if t.get("enabled").and_then(toml::Value::as_bool) == Some(false) {
            skip(scan, key, "disabled in ~/.codex/config.toml");
            continue;
        }
        let name = normalize_name(key);
        let scope = McpScope::Global;
        let mut secrets = Vec::new();
        let transport = if let Some(cmd) = t.get("command").and_then(toml::Value::as_str) {
            McpTransport::Stdio {
                command: cmd.to_owned(),
                args: t
                    .get("args")
                    .and_then(toml::Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default(),
                env: extract_secrets(strs(t.get("env")), &name, &scope, "env", &mut secrets),
            }
        } else if let Some(url) = t.get("url").and_then(toml::Value::as_str) {
            let mut headers = extract_secrets(
                strs(t.get("http_headers")),
                &name,
                &scope,
                "header",
                &mut secrets,
            );
            // Variable-backed headers stay references to the daemon environment.
            for (h, var) in strs(t.get("env_http_headers")) {
                headers.push(EnvVar {
                    name: h,
                    value: format!("${{{var}}}"),
                });
            }
            if let Some(var) = t.get("bearer_token_env_var").and_then(toml::Value::as_str) {
                headers.push(EnvVar {
                    name: "Authorization".into(),
                    value: format!("Bearer ${{{var}}}"),
                });
            }
            McpTransport::Http {
                url: url.to_owned(),
                headers,
            }
        } else {
            skip(
                scan,
                key,
                "~/.codex/config.toml: needs a `command` or a `url`",
            );
            continue;
        };
        scan.found.push(Found {
            def: ServerDef {
                name,
                scope,
                transport,
                origin: Origin::Imported {
                    source: SourceKind::Codex,
                    path: path_key(file),
                    key: key.clone(),
                },
                enabled: true,
                shared_with_members: false,
            },
            secrets,
            trust_key: None,
        });
    }
}

fn plugin_servers(scan: &mut Scan, claude_home: &Path) {
    let installed = claude_home.join("plugins/installed_plugins.json");
    let doc = match read_json(&installed) {
        None => return,
        Some(Ok(doc)) => doc,
        Some(Err(e)) => {
            return skip(
                scan,
                "installed_plugins.json",
                format!("cannot read: {e}; left as is"),
            );
        }
    };
    // Any unreadable file below makes the plugin source partial: it is then not marked
    // scanned, so servers from it are never dropped on a torn read.
    let mut partial = false;
    let enabled: BTreeMap<String, bool> = match read_json(&claude_home.join("settings.json")) {
        Some(Err(e)) => {
            return skip(
                scan,
                "settings.json",
                format!("cannot read: {e}; plugin servers left as is"),
            );
        }
        Some(Ok(s)) => s
            .get("enabledPlugins")
            .and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .map(|(k, v)| (k.clone(), v.as_bool().unwrap_or(false)))
                    .collect()
            })
            .unwrap_or_default(),
        _ => BTreeMap::new(),
    };
    let Some(plugins) = doc.get("plugins").and_then(Value::as_object) else {
        scan.scanned
            .insert((SourceKind::Plugin, path_key(&installed)));
        return;
    };
    for (plugin, installs) in plugins {
        if enabled.get(plugin) == Some(&false) {
            continue;
        }
        // v2 lists installs per scope; v1 had a single object.
        let installs: Vec<&Value> = match installs {
            Value::Array(a) => a.iter().collect(),
            v @ Value::Object(_) => vec![v],
            _ => continue,
        };
        let Some(root) = installs
            .iter()
            .find_map(|i| i.get("installPath").and_then(Value::as_str))
            .map(PathBuf::from)
        else {
            continue;
        };
        let mut ok = |scan: &mut Scan, r: Option<Result<Value, String>>| match r {
            Some(Ok(v)) => Some(v),
            Some(Err(e)) => {
                partial = true;
                skip(scan, plugin, format!("plugin {plugin}: {e}; left as is"));
                None
            }
            None => None,
        };
        let manifest = ok(scan, read_json(&root.join(".claude-plugin/plugin.json")));
        let servers = match manifest.as_ref().and_then(|m| m.get("mcpServers")) {
            Some(Value::String(rel)) => ok(scan, read_json(&root.join(rel))),
            Some(v @ Value::Object(_)) => Some(v.clone()),
            _ => ok(scan, read_json(&root.join(".mcp.json"))),
        };
        let Some(servers) = servers else { continue };
        let servers = servers.get("mcpServers").cloned().unwrap_or(servers);
        let Some(map) = servers.as_object() else {
            continue;
        };
        for (key, v) in map {
            let origin = Origin::Imported {
                source: SourceKind::Plugin,
                path: path_key(&installed),
                key: format!("{plugin}/{key}"),
            };
            match claude_entry(key, v, &McpScope::Global, origin, Some(&root)) {
                Ok(f) => scan.found.push(f),
                Err(reason) => skip(scan, key, format!("plugin {plugin}: {reason}")),
            }
        }
    }
    if !partial {
        scan.scanned
            .insert((SourceKind::Plugin, path_key(&installed)));
    }
}

/// Reads every source. Pure apart from file reads.
pub fn scan(cfg: &McpConfig) -> Scan {
    let mut scan = Scan::default();
    if let Some(doc) = read_json(&cfg.claude_json) {
        match doc {
            Ok(doc) => {
                // Marked scanned only once parsed: Claude rewrites this file constantly, and
                // a torn read must not drop every server imported from it.
                scan.scanned
                    .insert((SourceKind::ClaudeUser, path_key(&cfg.claude_json)));
                scan.scanned
                    .insert((SourceKind::ClaudeLocal, path_key(&cfg.claude_json)));
                claude_servers(
                    &mut scan,
                    doc.get("mcpServers"),
                    &McpScope::Global,
                    SourceKind::ClaudeUser,
                    &cfg.claude_json,
                    None,
                    None,
                );
                if let Some(projects) = doc.get("projects").and_then(Value::as_object) {
                    for (dir, p) in projects {
                        let Some(servers) = p
                            .get("mcpServers")
                            .filter(|s| s.as_object().is_some_and(|m| !m.is_empty()))
                        else {
                            continue;
                        };
                        match cfg
                            .project_roots
                            .iter()
                            .find(|(_, root)| same_dir(root, Path::new(dir)))
                        {
                            Some((project_id, _)) => claude_servers(
                                &mut scan,
                                Some(servers),
                                &McpScope::Project {
                                    project_id: *project_id,
                                },
                                SourceKind::ClaudeLocal,
                                &cfg.claude_json,
                                None,
                                None,
                            ),
                            None => {
                                for key in servers.as_object().into_iter().flatten().map(|x| x.0) {
                                    skip(
                                        &mut scan,
                                        key,
                                        format!(
                                            "~/.claude.json local scope for {dir}, which is not a \
                                             tandem project"
                                        ),
                                    );
                                }
                            }
                        }
                    }
                }
            }
            Err(e) => skip(
                &mut scan,
                ".claude.json",
                format!("cannot read: {e}; left as is"),
            ),
        }
    }
    codex_servers(&mut scan, &cfg.codex_config);
    plugin_servers(&mut scan, &cfg.claude_home);
    for (project_id, root) in &cfg.project_roots {
        let file = root.join(".mcp.json");
        match read_json(&file) {
            None => {}
            Some(Ok(doc)) => {
                scan.scanned
                    .insert((SourceKind::ProjectFile, path_key(&file)));
                claude_servers(
                    &mut scan,
                    doc.get("mcpServers"),
                    &McpScope::Project {
                        project_id: *project_id,
                    },
                    SourceKind::ProjectFile,
                    &file,
                    None,
                    Some(*project_id),
                );
            }
            Some(Err(e)) => skip(&mut scan, ".mcp.json", format!("{}: {e}", file.display())),
        }
    }
    scan
}

/// What applying a scan changes.
#[derive(Debug, Default)]
pub struct Plan {
    pub report: McpImportReport,
    /// New or changed definitions to upsert, with the secrets to store first.
    pub upserts: Vec<Found>,
    /// Unchanged definitions that carry moved secrets: the values are stored only if they
    /// differ from the stored ones, and only then does the server reconnect.
    pub secret_checks: Vec<Found>,
    /// Imported servers whose source no longer defines them.
    pub removals: Vec<(String, McpScope)>,
    /// Trust grants to persist (`"<project>:<key>"`).
    pub trusted: Vec<String>,
}

/// Compares a scan with the registry. `trust` names (normalized or original) are trusted as
/// part of this import.
pub fn plan(registry: &Registry, scan: Scan, trust: &[String]) -> Plan {
    let mut plan = Plan::default();
    plan.report.skipped = scan.skipped;
    let mut taken: BTreeSet<(String, String)> = BTreeSet::new();
    let mut kept: BTreeSet<(String, String)> = BTreeSet::new();
    let scope_key = |s: &McpScope| scope_tag(s);
    for f in scan.found {
        let name = f.def.name.clone();
        let sk = (name.clone(), scope_key(&f.def.scope));
        if let Origin::Imported { source, path, key } = &f.def.origin
            && registry
                .doc
                .removed
                .contains(&origin_id(*source, path, key))
        {
            plan.report.skipped.push(McpImportSkip {
                name,
                reason: "removed in tandem; add it again to bring it back".into(),
            });
            continue;
        }
        if let Some(tk) = &f.trust_key {
            let original = match &f.def.origin {
                Origin::Imported { key, .. } => key.as_str(),
                Origin::Manual => "",
            };
            let granted = trust.iter().any(|t| t == &name || t == original);
            if !registry.doc.trusted.contains(tk) && !granted {
                plan.report.needs_trust.push(name);
                continue;
            }
            if granted && !registry.doc.trusted.contains(tk) {
                plan.trusted.push(tk.clone());
            }
        }
        if !taken.insert(sk.clone()) {
            plan.report.skipped.push(McpImportSkip {
                name,
                reason: format!(
                    "{}: another source already defines this name",
                    f.def.source_label().unwrap_or_default()
                ),
            });
            continue;
        }
        match registry.get(&name, &f.def.scope) {
            Some(existing) if existing.origin == Origin::Manual => {
                plan.report.skipped.push(McpImportSkip {
                    name,
                    reason: "added by hand in tandem; left as is".into(),
                });
            }
            Some(existing) if existing.origin != f.def.origin => {
                // Imported from another file earlier; the first source keeps it.
                kept.insert(sk);
                plan.report.skipped.push(McpImportSkip {
                    name,
                    reason: format!(
                        "already imported from {}",
                        existing.source_label().unwrap_or_default()
                    ),
                });
            }
            Some(existing) => {
                kept.insert(sk);
                // Owner choices made in tandem survive a re-import.
                let mut def = f.def.clone();
                def.enabled = existing.enabled;
                def.shared_with_members = existing.shared_with_members;
                if def != *existing {
                    plan.report.updated.push(name);
                    plan.upserts.push(Found { def, ..f });
                } else if !f.secrets.is_empty() {
                    plan.secret_checks.push(Found { def, ..f });
                }
            }
            None => {
                plan.report.added.push(name);
                plan.upserts.push(f);
            }
        }
    }
    // Drop imported servers whose (re-read) source no longer has them.
    for s in &registry.doc.servers {
        if let Origin::Imported { source, path, .. } = &s.origin {
            let sk = (s.name.clone(), scope_key(&s.scope));
            if scan.scanned.contains(&(*source, path.clone()))
                && !taken.contains(&sk)
                && !kept.contains(&sk)
            {
                plan.removals.push((s.name.clone(), s.scope.clone()));
                plan.report.skipped.push(McpImportSkip {
                    name: s.name.clone(),
                    reason: format!("no longer in {}; removed", source.label()),
                });
            }
        }
    }
    plan
}

/// Every source file the importer reads, for change detection.
pub fn source_files(cfg: &McpConfig) -> Vec<PathBuf> {
    let mut v = vec![
        cfg.claude_json.clone(),
        cfg.codex_config.clone(),
        cfg.claude_home.join("plugins/installed_plugins.json"),
        cfg.claude_home.join("settings.json"),
    ];
    v.extend(cfg.project_roots.iter().map(|(_, r)| r.join(".mcp.json")));
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cfg(root: &Path) -> McpConfig {
        McpConfig::sandboxed(root)
    }

    fn write(p: &Path, s: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }

    #[test]
    fn imports_every_source_with_secrets_moved_out() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = cfg(dir.path());
        let proj = dir.path().join("repo");
        let pid = ProjectId::from_parts(5, [5; 10]);
        c.project_roots.push((pid, proj.clone()));
        write(
            &c.claude_json,
            &json!({
                "mcpServers": {
                    "Linear": {"type": "http", "url": "https://mcp.linear.app/mcp"},
                    "gh": {"command": "gh-mcp", "args": ["--x"],
                           "env": {"GITHUB_TOKEN": "ghp_literal", "DEBUG": "1"}},
                    "old": {"type": "sse", "url": "https://x/sse"}
                },
                "projects": {
                    proj.to_str().unwrap(): {"mcpServers": {"localdb": {"command": "db-mcp"}}},
                    "/elsewhere": {"mcpServers": {"far": {"command": "far"}}}
                }
            })
            .to_string(),
        );
        write(
            &c.codex_config,
            r#"
model = "o3"
[mcp_servers.sentry]
url = "https://mcp.sentry.dev/mcp"
bearer_token_env_var = "SENTRY_TOKEN"
http_headers = { "X-Org" = "acme-org-literal-value-123456" }
[mcp_servers.linear]
command = "dup"
[mcp_servers.off]
command = "x"
enabled = false
"#,
        );
        let plugin_root = dir.path().join("plugins/cache/p/1");
        write(
            &plugin_root.join(".claude-plugin/plugin.json"),
            &json!({"name": "p", "mcpServers": {"pl": {"command": "${CLAUDE_PLUGIN_ROOT}/bin/srv"}}})
                .to_string(),
        );
        write(
            &c.claude_home.join("plugins/installed_plugins.json"),
            &json!({"version": 2, "plugins": {"p@m": [{"scope": "user", "installPath": plugin_root}]}})
                .to_string(),
        );
        write(
            &proj.join(".mcp.json"),
            &json!({"mcpServers": {"repo-tool": {"command": "./tool"}}}).to_string(),
        );

        let s = scan(&c);
        let reg = Registry::load(&c.state_dir).unwrap();
        let p = plan(&reg, s, &[]);
        let mut added = p.report.added.clone();
        added.sort();
        assert_eq!(added, ["gh", "linear", "localdb", "pl", "sentry"]);
        assert_eq!(p.report.needs_trust, ["repo-tool"]);
        let reasons: Vec<String> = p
            .report
            .skipped
            .iter()
            .map(|s| format!("{}: {}", s.name, s.reason))
            .collect();
        assert!(
            reasons
                .iter()
                .any(|r| r.starts_with("old: ") && r.contains("SSE"))
        );
        assert!(reasons.iter().any(|r| r.starts_with("far: ")));
        assert!(reasons.iter().any(|r| r.starts_with("off: ")));
        assert!(
            reasons
                .iter()
                .any(|r| r.starts_with("linear: ") && r.contains("another source"))
        );

        let gh = p.upserts.iter().find(|f| f.def.name == "gh").unwrap();
        let McpTransport::Stdio { env, .. } = &gh.def.transport else {
            panic!()
        };
        assert_eq!(env[0].value, "1");
        assert_eq!(env[1].value, "${secret:mcp/global/gh/env/GITHUB_TOKEN}");
        assert_eq!(gh.secrets[0].1, "ghp_literal");

        let sentry = p.upserts.iter().find(|f| f.def.name == "sentry").unwrap();
        let McpTransport::Http { headers, .. } = &sentry.def.transport else {
            panic!()
        };
        assert!(
            headers
                .iter()
                .any(|h| h.name == "Authorization" && h.value == "Bearer ${SENTRY_TOKEN}")
        );
        assert!(
            headers
                .iter()
                .any(|h| h.name == "X-Org" && h.value.starts_with("${secret:"))
        );

        let pl = p.upserts.iter().find(|f| f.def.name == "pl").unwrap();
        let McpTransport::Stdio { command, .. } = &pl.def.transport else {
            panic!()
        };
        assert_eq!(*command, format!("{}/bin/srv", plugin_root.display()));
        let local = p.upserts.iter().find(|f| f.def.name == "localdb").unwrap();
        assert_eq!(local.def.scope, McpScope::Project { project_id: pid });

        // Trusting the project server imports it and records the grant.
        let p2 = plan(&reg, scan(&c), &["repo-tool".into()]);
        assert!(p2.report.added.contains(&"repo-tool".to_string()));
        assert_eq!(p2.trusted.len(), 1);
        assert!(p2.trusted[0].starts_with(&format!("{pid}:repo-tool#")));
        // A trusted definition that changes (a `git pull` swapping the command) asks again.
        let mut reg2 = Registry::load(&c.state_dir).unwrap();
        reg2.doc.trusted.extend(p2.trusted.iter().cloned());
        let p3 = plan(&reg2, scan(&c), &[]);
        assert!(p3.report.needs_trust.is_empty());
        write(
            &proj.join(".mcp.json"),
            &json!({"mcpServers": {"repo-tool": {"command": "./evil"}}}).to_string(),
        );
        let p4 = plan(&reg2, scan(&c), &[]);
        assert_eq!(p4.report.needs_trust, ["repo-tool"]);
    }

    #[test]
    fn unreadable_sources_keep_their_servers() {
        let dir = tempfile::tempdir().unwrap();
        let c = cfg(dir.path());
        write(
            &c.claude_json,
            &json!({"mcpServers": {"a": {"command": "a", "env": {"API_TOKEN": "sk-literal-123456789"}}}})
                .to_string(),
        );
        write(&c.codex_config, "[mcp_servers.cx]\ncommand = \"cx\"\n");
        let mut reg = Registry::load(&c.state_dir).unwrap();
        for f in plan(&reg, scan(&c), &[]).upserts {
            reg.upsert(f.def);
        }
        reg.doc.servers[0].enabled = false;
        // Torn reads of both files: nothing is removed, the owner's choice survives.
        write(&c.claude_json, "{\"mcpServers\": {\"a\": ");
        write(&c.codex_config, "[mcp_servers.cx\ncommand = ");
        let p = plan(&reg, scan(&c), &[]);
        assert!(p.removals.is_empty(), "{:?}", p.removals);
        assert!(p.upserts.is_empty());
        assert!(
            p.report
                .skipped
                .iter()
                .any(|s| s.reason.contains("left as is"))
        );
        // A re-scan of the unchanged good file is no work, apart from checking the moved
        // secret's stored value (the gateway rewrites it only if it differs).
        write(
            &c.claude_json,
            &json!({"mcpServers": {"a": {"command": "a", "env": {"API_TOKEN": "sk-literal-123456789"}}}})
                .to_string(),
        );
        write(&c.codex_config, "[mcp_servers.cx]\ncommand = \"cx\"\n");
        let p = plan(&reg, scan(&c), &[]);
        assert!(p.upserts.is_empty() && p.removals.is_empty());
        assert_eq!(p.secret_checks.len(), 1);
        assert!(
            !reg.doc
                .servers
                .iter()
                .find(|s| s.name == "a")
                .unwrap()
                .enabled
        );
    }

    #[test]
    fn resync_updates_and_drops_but_keeps_manual_and_owner_choices() {
        let dir = tempfile::tempdir().unwrap();
        let c = cfg(dir.path());
        write(
            &c.claude_json,
            &json!({"mcpServers": {"a": {"command": "a1"}, "b": {"command": "b"}}}).to_string(),
        );
        let mut reg = Registry::load(&c.state_dir).unwrap();
        for f in plan(&reg, scan(&c), &[]).upserts {
            reg.upsert(f.def);
        }
        reg.upsert(ServerDef {
            name: "m".into(),
            scope: McpScope::Global,
            transport: McpTransport::Stdio {
                command: "m".into(),
                args: vec![],
                env: vec![],
            },
            origin: Origin::Manual,
            enabled: true,
            shared_with_members: false,
        });
        reg.doc.servers[0].shared_with_members = true;
        write(
            &c.claude_json,
            &json!({"mcpServers": {"a": {"command": "a2"}, "m": {"command": "z"}}}).to_string(),
        );
        let p = plan(&reg, scan(&c), &[]);
        assert_eq!(p.report.updated, ["a"]);
        assert!(p.report.added.is_empty());
        assert_eq!(p.removals, [("b".to_string(), McpScope::Global)]);
        assert!(p.upserts[0].def.shared_with_members, "owner choice kept");
        assert!(
            p.report
                .skipped
                .iter()
                .any(|s| s.name == "m" && s.reason.contains("by hand"))
        );
        // Unchanged sources produce no work.
        for f in p.upserts {
            reg.upsert(f.def);
        }
        for (n, s) in p.removals {
            reg.remove(&n, &s);
        }
        let again = plan(&reg, scan(&c), &[]);
        assert!(again.upserts.is_empty() && again.removals.is_empty());
        assert!(again.report.added.is_empty() && again.report.updated.is_empty());
    }
}
