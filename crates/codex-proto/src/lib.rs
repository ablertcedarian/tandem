//! Codex app-server protocol types (SPEC §5, R3 §4.2).
//!
//! Types are generated from each supported Codex version's own `codex app-server
//! generate-json-schema --experimental` bundle (committed under `schema/<version>/`) by
//! [`generator`] — never from the unpublished `codex-app-server-protocol` crate (R3 §0). Every
//! type decodes tolerantly (see [`generator`]): Codex ships weekly and an unknown field or
//! variant must never fail a connection.
//!
//! Version policy (SPEC §5): tandem runs the user's installed CLI. [`MIN_VERSION`] is the floor;
//! a newer CLI uses the nearest lower generated module ([`module_for`]), which tolerant decoding
//! makes safe.

pub mod generator;

/// Generated from Codex 0.173.0.
#[rustfmt::skip]
#[allow(
    clippy::all,
    clippy::pedantic,
    missing_docs,
    non_camel_case_types,
    unused_imports,
    dead_code
)]
pub mod v0_173 {
    include!("gen/v0_173.rs");
}

/// The newest generated module.
pub use v0_173 as latest;

/// Oldest Codex tandem drives: below it compaction drops `additionalContext` and several
/// fields the driver relies on are missing (R3 §2.1, T3 `CodexAdapterV2.ts:2389-2393`).
pub const MIN_VERSION: Version = Version(0, 171, 0);

/// Codex versions with a generated module, oldest first.
pub const GENERATED: &[Version] = &[Version(0, 173, 0)];

/// A Codex version `major.minor.patch` (pre-release suffixes ignored).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version(pub u32, pub u32, pub u32);

impl Version {
    /// `0.173.0`, `0.175.0-alpha.26` → `(0,175,0)`.
    pub fn parse(s: &str) -> Option<Self> {
        let core = s.trim().split(['-', '+', ' ']).next()?;
        let mut it = core.split('.');
        let a = it.next()?.parse().ok()?;
        let b = it.next()?.parse().ok()?;
        let c = it.next().map_or(Some(0), |p| p.parse().ok())?;
        Some(Self(a, b, c))
    }

    /// The version inside an `initialize` `userAgent`, e.g.
    /// `codex_cli_rs/0.173.0 (Ubuntu 24.4.0; x86_64) xterm` (T3 parses `/\/(\S+)/`).
    pub fn from_user_agent(ua: &str) -> Option<Self> {
        let after = ua.split_once('/')?.1;
        Self::parse(after.split_whitespace().next()?)
    }

    /// `codex --version` output: `codex-cli 0.173.0`.
    pub fn from_cli_output(out: &str) -> Option<Self> {
        out.split_whitespace().find_map(Self::parse)
    }

    pub fn meets_floor(self) -> bool {
        self >= MIN_VERSION
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// The generated module version to decode `v` with: the nearest generated version at or
/// below it, else the oldest (SPEC §5: fall back rather than refuse).
pub fn module_for(v: Version) -> Version {
    GENERATED
        .iter()
        .rev()
        .find(|g| **g <= v)
        .copied()
        .unwrap_or(GENERATED[0])
}

/// JSON-RPC request id (number or string).
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    Num(i64),
    Str(String),
}

impl Default for RequestId {
    fn default() -> Self {
        Self::Num(0)
    }
}

impl std::fmt::Display for RequestId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Num(n) => write!(f, "{n}"),
            Self::Str(s) => f.write_str(s),
        }
    }
}

/// Serde helpers the generated code uses.
pub mod de {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use serde_json::Value;

    /// A required field that arrives `null` takes its default instead of failing the message.
    pub fn null_as_default<'de, D, T>(d: D) -> Result<T, D::Error>
    where
        D: Deserializer<'de>,
        T: Deserialize<'de> + Default,
    {
        Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
    }

    /// A string, or any other JSON rendered as text (an enum that changed shape still decodes,
    /// as `Unknown`).
    pub fn lenient_string<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        Ok(match Value::deserialize(d)? {
            Value::String(s) => s,
            other => other.to_string(),
        })
    }

    /// Serializes `body` with `tag: value` added (internally tagged union).
    pub fn serialize_tagged<S: Serializer, T: Serialize>(
        s: S,
        tag: &str,
        value: &str,
        body: &T,
    ) -> Result<S::Ok, S::Error> {
        let mut v = serde_json::to_value(body).map_err(serde::ser::Error::custom)?;
        if let Value::Object(map) = &mut v {
            map.insert(tag.to_owned(), Value::String(value.to_owned()));
        }
        v.serialize(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(Version::parse("0.173.0"), Some(Version(0, 173, 0)));
        assert_eq!(Version::parse("0.175.0-alpha.26"), Some(Version(0, 175, 0)));
        assert_eq!(
            Version::from_user_agent("codex_cli_rs/0.166.0 (Ubuntu 24.4.0; x86_64) xterm"),
            Some(Version(0, 166, 0))
        );
        assert_eq!(
            Version::from_cli_output("codex-cli 0.173.0\n"),
            Some(Version(0, 173, 0))
        );
        assert!(!Version(0, 166, 0).meets_floor());
        assert!(Version(0, 171, 0).meets_floor());
        assert_eq!(module_for(Version(0, 180, 2)), Version(0, 173, 0));
        assert_eq!(module_for(Version(0, 171, 0)), Version(0, 173, 0));
    }
}
