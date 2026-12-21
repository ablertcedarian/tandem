//! Client-side `terminal/*` (SPEC §5, §8). ACP terminals run on the daemon's terminals
//! ([`crate::pty::acp::AcpTerminals`] over the daemon [`crate::pty::PtyService`]), so every
//! viewer of a session can attach to the PTY an agent's command runs in. This module keeps what
//! the driver decides before a command runs: the approved, confined request.

use std::path::PathBuf;

use serde_json::{Value, json};

/// What `terminal/create` runs, after the driver confined `cwd` and the permission check.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateSpec {
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: PathBuf,
    pub output_limit: Option<usize>,
}

impl CreateSpec {
    /// The `terminal/create` params for [`crate::pty::acp::AcpTerminals::handle`]: `base_env`
    /// (the agent's own, allowlisted) with the request's variables on top.
    pub fn into_params(self, base_env: &[(String, String)]) -> Value {
        let mut env: Vec<(String, String)> = base_env.to_vec();
        for (k, v) in self.env {
            env.retain(|(ek, _)| *ek != k);
            env.push((k, v));
        }
        let env: Vec<Value> = env
            .into_iter()
            .map(|(name, value)| json!({"name": name, "value": value}))
            .collect();
        let mut p = json!({
            "command": self.command,
            "args": self.args,
            "env": env,
            "cwd": self.cwd.display().to_string(),
        });
        if let Some(limit) = self.output_limit {
            p["outputByteLimit"] = json!(limit);
        }
        p
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_env_overrides_the_base_and_cwd_is_absolute() {
        let spec = CreateSpec {
            command: "/bin/sh".into(),
            args: vec!["-c".into(), "true".into()],
            env: vec![("A".into(), "req".into())],
            cwd: "/w".into(),
            output_limit: Some(10),
        };
        let p = spec.into_params(&[("A".into(), "base".into()), ("PATH".into(), "/bin".into())]);
        assert_eq!(
            p["env"],
            json!([{"name": "PATH", "value": "/bin"}, {"name": "A", "value": "req"}])
        );
        assert_eq!(p["cwd"], json!("/w"));
        assert_eq!(p["outputByteLimit"], json!(10));
    }
}
