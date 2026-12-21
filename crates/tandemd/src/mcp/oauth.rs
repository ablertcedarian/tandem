//! MCP authorization as a client (SPEC §7, R2 D.2), done once per server in the daemon.
//!
//! 1. Discovery: Protected Resource Metadata (RFC 9728) from the 401's `resource_metadata` or
//!    the well-known paths, then Authorization Server Metadata (RFC 8414 / OIDC discovery),
//!    with the 2025-03-26 defaults (`/authorize`, `/token`, `/register`) as the last resort.
//! 2. Client: a manual client id the owner stored, else tandem's Client ID Metadata Document
//!    when the AS supports it, else Dynamic Client Registration (RFC 7591).
//! 3. Authorization code with PKCE S256, `resource` (RFC 8707) and a `state` that names the
//!    daemon and a nonce.
//! 4. Redirect: `http://127.0.0.1:<gateway port>/oauth/callback`. When the browser runs on the
//!    daemon's machine, or M3 forwards the port over SSH, the callback completes the flow; else
//!    the user pastes the final URL back (works from any device).
//! 5. Refresh before expiry, single-flight per server, persisted before use (gateway).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What a token set looks like at rest (secret store, `oauth/<server>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenSet {
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    pub token_endpoint: String,
    pub issuer: String,
    pub client: ClientCreds,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
}

impl TokenSet {
    /// Due for a refresh within `slack`.
    pub fn expiring(&self, now_ms: u64, slack: Duration) -> bool {
        self.expires_at_ms
            .is_some_and(|t| t <= now_ms + slack.as_millis() as u64)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientKind {
    Manual,
    Cimd,
    Dcr,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientCreds {
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    /// `none`, `client_secret_post` or `client_secret_basic`.
    pub auth_method: String,
    pub kind: ClientKind,
}

/// Everything discovery found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthMeta {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    #[serde(default)]
    pub registration_endpoint: Option<String>,
    #[serde(default)]
    pub cimd_supported: bool,
    #[serde(default)]
    pub auth_methods: Vec<String>,
    /// Scopes to ask for (from the 401 challenge or the resource metadata).
    #[serde(default)]
    pub scope: Option<String>,
    /// RFC 8707 resource indicator.
    pub resource: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OAuthError {
    #[error("{0}")]
    Discovery(String),
    #[error("the authorization server refused: {0}")]
    Refused(String),
    /// The refresh token is no longer valid: sign in again.
    #[error("the sign-in expired")]
    InvalidGrant,
    #[error("{0}")]
    Http(String),
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// The canonical resource URI of an MCP server URL (RFC 8707 / MCP spec): no fragment, no
/// query, lowercase scheme and host, no trailing slash.
pub fn canonical_resource(url: &reqwest::Url) -> String {
    let mut u = url.clone();
    u.set_fragment(None);
    u.set_query(None);
    let s = u.to_string();
    s.strip_suffix('/').map_or_else(|| s.clone(), str::to_owned)
}

fn origin(url: &reqwest::Url) -> String {
    url.origin().ascii_serialization()
}

fn well_known(base: &reqwest::Url, name: &str) -> Vec<String> {
    let o = origin(base);
    let path = base.path().trim_end_matches('/');
    let mut v = Vec::new();
    if !path.is_empty() {
        v.push(format!("{o}/.well-known/{name}{path}"));
    }
    v.push(format!("{o}/.well-known/{name}"));
    v
}

async fn get_json(client: &reqwest::Client, url: &str) -> Option<Value> {
    let r = client
        .get(url)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .ok()?;
    if !r.status().is_success() {
        return None;
    }
    r.json().await.ok()
}

/// Discovers the authorization server for the MCP server at `server_url`.
pub async fn discover(
    client: &reqwest::Client,
    server_url: &str,
    resource_metadata: Option<&str>,
    scope_hint: Option<&str>,
) -> Result<AuthMeta, OAuthError> {
    let server = reqwest::Url::parse(server_url)
        .map_err(|e| OAuthError::Discovery(format!("bad server url: {e}")))?;
    let mut prm_urls: Vec<String> = resource_metadata.map(str::to_owned).into_iter().collect();
    prm_urls.extend(well_known(&server, "oauth-protected-resource"));
    let mut prm = None;
    for u in &prm_urls {
        if let Some(v) = get_json(client, u).await {
            prm = Some(v);
            break;
        }
    }
    let resource = prm
        .as_ref()
        .and_then(|p| p.get("resource"))
        .and_then(Value::as_str)
        .map_or_else(|| canonical_resource(&server), str::to_owned);
    // RFC 9728 §3.3: the metadata must be about this server, or a token minted for another
    // resource could be requested (and later sent) on its behalf.
    if !resource_covers(&resource, &server) {
        return Err(OAuthError::Discovery(format!(
            "the protected-resource metadata names `{resource}`, not this server"
        )));
    }
    let issuer = prm
        .as_ref()
        .and_then(|p| p.get("authorization_servers"))
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_str)
        .map_or_else(|| origin(&server), str::to_owned);
    let issuer_url = reqwest::Url::parse(&issuer)
        .map_err(|e| OAuthError::Discovery(format!("bad issuer `{issuer}`: {e}")))?;
    require_secure("issuer", &issuer_url)?;
    let scope = scope_hint.map(str::to_owned).or_else(|| {
        prm.as_ref()
            .and_then(|p| p.get("scopes_supported"))
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .filter(|s| !s.is_empty())
    });
    let mut asm_urls = well_known(&issuer_url, "oauth-authorization-server");
    asm_urls.extend(well_known(&issuer_url, "openid-configuration"));
    asm_urls.push(format!(
        "{}/.well-known/openid-configuration",
        issuer.trim_end_matches('/')
    ));
    let mut asm = None;
    for u in &asm_urls {
        if let Some(v) = get_json(client, u).await {
            asm = Some(v);
            break;
        }
    }
    let o = origin(&issuer_url);
    let s = |k: &str| {
        asm.as_ref()
            .and_then(|m| m.get(k))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    if let Some(m) = &asm {
        // MCP authorization: a client must refuse when PKCE support is not advertised.
        let s256 = m
            .get("code_challenge_methods_supported")
            .and_then(Value::as_array)
            .is_some_and(|a| a.iter().any(|m| m.as_str() == Some("S256")));
        if !s256 {
            return Err(OAuthError::Discovery(
                "the authorization server does not advertise PKCE S256".into(),
            ));
        }
        // RFC 8414 §3.3: the metadata's issuer must be the issuer it was fetched for.
        let got = m.get("issuer").and_then(Value::as_str).unwrap_or("");
        if got.trim_end_matches('/') != issuer.trim_end_matches('/') {
            return Err(OAuthError::Discovery(format!(
                "the authorization server metadata names issuer `{got}`, expected `{issuer}`"
            )));
        }
    }
    let meta = AuthMeta {
        issuer: s("issuer").unwrap_or_else(|| issuer.clone()),
        authorization_endpoint: s("authorization_endpoint")
            .unwrap_or_else(|| format!("{o}/authorize")),
        token_endpoint: s("token_endpoint").unwrap_or_else(|| format!("{o}/token")),
        registration_endpoint: if asm.is_some() {
            s("registration_endpoint")
        } else {
            Some(format!("{o}/register"))
        },
        cimd_supported: asm
            .as_ref()
            .and_then(|m| m.get("client_id_metadata_document_supported"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        auth_methods: asm
            .as_ref()
            .and_then(|m| m.get("token_endpoint_auth_methods_supported"))
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        scope,
        resource,
    };
    for (what, url) in [
        ("authorization endpoint", Some(&meta.authorization_endpoint)),
        ("token endpoint", Some(&meta.token_endpoint)),
        ("registration endpoint", meta.registration_endpoint.as_ref()),
    ] {
        if let Some(u) = url {
            let parsed = reqwest::Url::parse(u)
                .map_err(|e| OAuthError::Discovery(format!("bad {what} `{u}`: {e}")))?;
            require_secure(what, &parsed)?;
        }
    }
    Ok(meta)
}

/// OAuth endpoints carry codes, tokens and client secrets: https, or http on loopback only.
fn require_secure(what: &str, url: &reqwest::Url) -> Result<(), OAuthError> {
    if super::upstream::transport_allowed(url, false) {
        Ok(())
    } else {
        Err(OAuthError::Discovery(format!(
            "the {what} `{url}` must use https"
        )))
    }
}

/// Whether the protected resource `resource` covers `server`: same origin, and the server's
/// path is the resource's path or below it.
fn resource_covers(resource: &str, server: &reqwest::Url) -> bool {
    let Ok(r) = reqwest::Url::parse(resource) else {
        return false;
    };
    if r.origin() != server.origin() {
        return false;
    }
    let rp = r.path().trim_end_matches('/');
    let sp = server.path().trim_end_matches('/');
    sp == rp || sp.starts_with(&format!("{rp}/"))
}

/// Dynamic Client Registration (RFC 7591) as a public client.
pub async fn register(
    client: &reqwest::Client,
    endpoint: &str,
    redirect_uri: &str,
) -> Result<ClientCreds, OAuthError> {
    let body = serde_json::json!({
        "client_name": "tandem",
        "redirect_uris": [redirect_uri],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
    });
    let r = client
        .post(endpoint)
        .json(&body)
        .send()
        .await
        .map_err(|e| OAuthError::Http(format!("registration: {e}")))?;
    let status = r.status();
    let v: Value = r.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        return Err(OAuthError::Refused(format!(
            "registration failed ({status}): {}",
            v.get("error_description")
                .or_else(|| v.get("error"))
                .and_then(Value::as_str)
                .unwrap_or("")
        )));
    }
    let client_id = v
        .get("client_id")
        .and_then(Value::as_str)
        .ok_or_else(|| OAuthError::Refused("registration returned no client_id".into()))?;
    let client_secret = v
        .get("client_secret")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let auth_method = v
        .get("token_endpoint_auth_method")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if client_secret.is_some() {
                "client_secret_basic".into()
            } else {
                "none".into()
            }
        });
    Ok(ClientCreds {
        client_id: client_id.to_owned(),
        client_secret,
        auth_method,
        kind: ClientKind::Dcr,
    })
}

/// A PKCE pair (RFC 7636, S256).
#[derive(Debug, Clone)]
pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

impl Pkce {
    pub fn new() -> Self {
        Self::from_verifier(super::random_token::<32>())
    }

    pub fn from_verifier(verifier: String) -> Self {
        let challenge = data_encoding::BASE64URL_NOPAD.encode(&super::sha256(verifier.as_bytes()));
        Self {
            verifier,
            challenge,
        }
    }
}

impl Default for Pkce {
    fn default() -> Self {
        Self::new()
    }
}

pub fn authorize_url(
    meta: &AuthMeta,
    creds: &ClientCreds,
    redirect_uri: &str,
    pkce: &Pkce,
    state: &str,
) -> Result<String, OAuthError> {
    let mut u = reqwest::Url::parse(&meta.authorization_endpoint)
        .map_err(|e| OAuthError::Discovery(format!("bad authorization endpoint: {e}")))?;
    {
        let mut q = u.query_pairs_mut();
        q.append_pair("response_type", "code")
            .append_pair("client_id", &creds.client_id)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("code_challenge", &pkce.challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", state)
            .append_pair("resource", &meta.resource);
        if let Some(scope) = &meta.scope {
            q.append_pair("scope", scope);
        }
    }
    Ok(u.into())
}

fn with_client_auth(
    mut b: reqwest::RequestBuilder,
    form: &mut Vec<(&'static str, String)>,
    creds: &ClientCreds,
) -> reqwest::RequestBuilder {
    match (creds.auth_method.as_str(), &creds.client_secret) {
        ("client_secret_basic", Some(secret)) => {
            b = b.basic_auth(&creds.client_id, Some(secret));
        }
        (_, Some(secret)) => {
            form.push(("client_id", creds.client_id.clone()));
            form.push(("client_secret", secret.clone()));
        }
        (_, None) => form.push(("client_id", creds.client_id.clone())),
    }
    b
}

async fn token_request(
    client: &reqwest::Client,
    endpoint: &str,
    creds: &ClientCreds,
    mut form: Vec<(&'static str, String)>,
) -> Result<Value, OAuthError> {
    let b = with_client_auth(client.post(endpoint), &mut form, creds);
    let r = b
        .header(reqwest::header::ACCEPT, "application/json")
        .form(&form)
        .send()
        .await
        .map_err(|e| OAuthError::Http(format!("token request: {e}")))?;
    let status = r.status();
    let v: Value = r.json().await.unwrap_or(Value::Null);
    if status.is_success() && v.get("access_token").and_then(Value::as_str).is_some() {
        return Ok(v);
    }
    let error = v.get("error").and_then(Value::as_str).unwrap_or("");
    if error == "invalid_grant" {
        return Err(OAuthError::InvalidGrant);
    }
    Err(OAuthError::Refused(format!(
        "{status} {error} {}",
        v.get("error_description")
            .and_then(Value::as_str)
            .unwrap_or("")
    )))
}

fn token_set(
    v: &Value,
    meta_issuer: &str,
    endpoint: &str,
    creds: &ClientCreds,
    resource: Option<String>,
    old_refresh: Option<String>,
) -> TokenSet {
    let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
    TokenSet {
        access_token: s("access_token").unwrap_or_default(),
        refresh_token: s("refresh_token").or(old_refresh),
        expires_at_ms: v
            .get("expires_in")
            .and_then(Value::as_u64)
            .map(|secs| now_ms() + secs * 1000),
        scope: s("scope"),
        token_endpoint: endpoint.to_owned(),
        issuer: meta_issuer.to_owned(),
        client: creds.clone(),
        resource,
    }
}

/// Exchanges an authorization code.
pub async fn exchange(
    client: &reqwest::Client,
    meta: &AuthMeta,
    creds: &ClientCreds,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<TokenSet, OAuthError> {
    let form = vec![
        ("grant_type", "authorization_code".to_owned()),
        ("code", code.to_owned()),
        ("redirect_uri", redirect_uri.to_owned()),
        ("code_verifier", verifier.to_owned()),
        ("resource", meta.resource.clone()),
    ];
    let v = token_request(client, &meta.token_endpoint, creds, form).await?;
    Ok(token_set(
        &v,
        &meta.issuer,
        &meta.token_endpoint,
        creds,
        Some(meta.resource.clone()),
        None,
    ))
}

/// Uses the refresh token. The caller persists the result before using it.
pub async fn refresh(client: &reqwest::Client, t: &TokenSet) -> Result<TokenSet, OAuthError> {
    let Some(rt) = &t.refresh_token else {
        return Err(OAuthError::InvalidGrant);
    };
    let mut form = vec![
        ("grant_type", "refresh_token".to_owned()),
        ("refresh_token", rt.clone()),
    ];
    if let Some(r) = &t.resource {
        form.push(("resource", r.clone()));
    }
    let v = token_request(client, &t.token_endpoint, &t.client, form).await?;
    Ok(token_set(
        &v,
        &t.issuer,
        &t.token_endpoint,
        &t.client,
        t.resource.clone(),
        t.refresh_token.clone(),
    ))
}

/// What came back on the redirect: a full callback URL, a bare query string, or the code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Callback {
    Code {
        code: String,
        state: Option<String>,
    },
    Error {
        error: String,
        description: Option<String>,
    },
}

pub fn parse_callback(input: &str) -> Result<Callback, String> {
    let input = input.trim();
    if input.is_empty() {
        return Err("paste the URL the browser ended on".into());
    }
    let query = if let Ok(u) = reqwest::Url::parse(input) {
        u.query().unwrap_or("").to_owned()
    } else if input.contains('=') {
        input.trim_start_matches('?').to_owned()
    } else {
        // A bare code; PKCE still binds it to this flow.
        return Ok(Callback::Code {
            code: input.to_owned(),
            state: None,
        });
    };
    let pairs: Vec<(String, String)> = reqwest::Url::parse(&format!("http://x/?{query}"))
        .map(|u| u.query_pairs().into_owned().collect())
        .unwrap_or_default();
    let get = |k: &str| pairs.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    if let Some(error) = get("error") {
        return Ok(Callback::Error {
            error,
            description: get("error_description"),
        });
    }
    match get("code") {
        Some(code) => Ok(Callback::Code {
            code,
            state: get("state"),
        }),
        None => Err("the URL has no `code`; paste the address the browser ended on".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_s256_matches_rfc7636_example() {
        let p = Pkce::from_verifier("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk".into());
        assert_eq!(p.challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        assert_ne!(Pkce::new().verifier, Pkce::new().verifier);
        assert!(Pkce::new().verifier.len() >= 43);
    }

    #[test]
    fn callbacks() {
        assert_eq!(
            parse_callback("http://127.0.0.1:5/oauth/callback?code=abc&state=s1").unwrap(),
            Callback::Code {
                code: "abc".into(),
                state: Some("s1".into())
            }
        );
        assert_eq!(
            parse_callback("?code=a%2Fb").unwrap(),
            Callback::Code {
                code: "a/b".into(),
                state: None
            }
        );
        assert_eq!(
            parse_callback("rawcode").unwrap(),
            Callback::Code {
                code: "rawcode".into(),
                state: None
            }
        );
        assert!(matches!(
            parse_callback("http://x/cb?error=access_denied").unwrap(),
            Callback::Error { .. }
        ));
        assert!(parse_callback("http://x/cb?state=1").is_err());
    }

    #[test]
    fn resource_metadata_must_cover_the_server() {
        let srv = reqwest::Url::parse("https://mcp.example.com/v1/mcp").unwrap();
        assert!(resource_covers("https://mcp.example.com/v1/mcp", &srv));
        assert!(resource_covers("https://mcp.example.com/v1/", &srv));
        assert!(resource_covers("https://mcp.example.com", &srv));
        assert!(!resource_covers("https://mcp.example.com/v1/m", &srv));
        assert!(!resource_covers("https://evil.example.com/v1/mcp", &srv));
        assert!(!resource_covers("http://mcp.example.com/v1/mcp", &srv));
    }

    #[test]
    fn oauth_endpoints_need_https_off_loopback() {
        let ok = |u: &str| require_secure("x", &reqwest::Url::parse(u).unwrap()).is_ok();
        assert!(ok("https://as.example.com/token"));
        assert!(ok("http://127.0.0.1:9/token"));
        assert!(ok("http://localhost/token"));
        assert!(ok("http://[::1]:5/token"));
        assert!(!ok("http://as.example.com/token"));
        assert!(!ok("http://10.0.0.5/token"));
    }

    #[test]
    fn resources_are_canonical() {
        let u = |s: &str| canonical_resource(&reqwest::Url::parse(s).unwrap());
        assert_eq!(
            u("HTTPS://MCP.Example.com/mcp/?x=1#f"),
            "https://mcp.example.com/mcp"
        );
        assert_eq!(u("https://mcp.example.com"), "https://mcp.example.com");
    }

    #[test]
    fn authorize_url_has_pkce_and_resource() {
        let meta = AuthMeta {
            issuer: "https://as".into(),
            authorization_endpoint: "https://as/authorize".into(),
            token_endpoint: "https://as/token".into(),
            registration_endpoint: None,
            cimd_supported: false,
            auth_methods: vec![],
            scope: Some("read write".into()),
            resource: "https://mcp/x".into(),
        };
        let creds = ClientCreds {
            client_id: "cid".into(),
            client_secret: None,
            auth_method: "none".into(),
            kind: ClientKind::Dcr,
        };
        let p = Pkce::new();
        let url =
            authorize_url(&meta, &creds, "http://127.0.0.1:1/oauth/callback", &p, "st").unwrap();
        let u = reqwest::Url::parse(&url).unwrap();
        let q: std::collections::HashMap<_, _> = u.query_pairs().into_owned().collect();
        assert_eq!(q["code_challenge_method"], "S256");
        assert_eq!(q["code_challenge"], p.challenge);
        assert_eq!(q["resource"], "https://mcp/x");
        assert_eq!(q["scope"], "read write");
        assert_eq!(q["state"], "st");
    }
}
