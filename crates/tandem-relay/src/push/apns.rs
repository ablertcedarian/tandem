//! APNs over HTTP/2 with token-based authentication: an ES256 JWT (`kid` = key id, `iss` = team
//! id, `iat`) signed with the team's `.p8` key from Secret Manager, reused for 50 minutes (APNs
//! wants it refreshed after 20 and before 60 minutes).

use std::time::{Duration, Instant};

use data_encoding::BASE64URL_NOPAD;
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use p256::pkcs8::DecodePrivateKey;
use parking_lot::Mutex;
use serde_json::json;
use tandem_proto::enums::PushEnvironment;
use tandem_proto::relay::{PushError, PushPriority, PushRequest};

use super::TITLE;
use crate::config::ApnsConfig;

const TOKEN_LIFETIME: Duration = Duration::from_secs(50 * 60);

pub fn signing_key(pem: &str) -> anyhow::Result<SigningKey> {
    SigningKey::from_pkcs8_pem(pem.trim()).map_err(|e| anyhow::anyhow!("bad APNs key: {e}"))
}

pub struct Apns {
    config: ApnsConfig,
    key: SigningKey,
    http: reqwest::Client,
    token: Mutex<Option<(String, Instant)>>,
}

impl std::fmt::Debug for Apns {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Apns")
            .field("key_id", &self.config.key_id)
            .finish_non_exhaustive()
    }
}

impl Apns {
    pub fn new(config: ApnsConfig) -> anyhow::Result<Self> {
        let key = signing_key(&config.key_pem)?;
        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .pool_idle_timeout(Duration::from_secs(600));
        // Real APNs negotiates h2 over TLS (ALPN); a plain-http endpoint is the local mock and
        // speaks h2c with prior knowledge.
        if config.production_url.starts_with("http://") && config.sandbox_url.starts_with("http://")
        {
            builder = builder.http2_prior_knowledge();
        }
        Ok(Self {
            config,
            key,
            http: builder.build()?,
            token: Mutex::new(None),
        })
    }

    /// The provider token, minted again after [`TOKEN_LIFETIME`].
    fn provider_token(&self) -> String {
        let mut slot = self.token.lock();
        if let Some((token, at)) = slot.as_ref()
            && at.elapsed() < TOKEN_LIFETIME
        {
            return token.clone();
        }
        let token = jwt(
            &self.key,
            &self.config.key_id,
            &self.config.team_id,
            crate::state::now_ms() / 1000,
        );
        *slot = Some((token.clone(), Instant::now()));
        token
    }

    pub async fn send(&self, req: &PushRequest, alert: &str) -> Result<(), PushError> {
        if !self.config.topics.is_empty() && !self.config.topics.iter().any(|t| t == &req.app_id) {
            return Err(PushError::BadRequest);
        }
        let base = match req.environment {
            PushEnvironment::Production => &self.config.production_url,
            PushEnvironment::Sandbox => &self.config.sandbox_url,
        };
        let url = format!("{}/3/device/{}", base.trim_end_matches('/'), req.token);
        let body = json!({
            "aps": {
                "alert": { "title": TITLE, "body": alert },
                "sound": "default",
            },
            "o": req.opaque,
        });
        let priority = match req.priority {
            PushPriority::High => "10",
            PushPriority::Normal => "5",
        };
        let resp = self
            .http
            .post(url)
            .bearer_auth(self.provider_token())
            .header("apns-topic", &req.app_id)
            .header("apns-push-type", "alert")
            .header("apns-priority", priority)
            .header("apns-collapse-id", &req.collapse_id)
            .header("apns-expiration", "0")
            .json(&body)
            .send()
            .await
            .map_err(|_| PushError::Upstream)?;
        let status = resp.status().as_u16();
        if status == 200 {
            return Ok(());
        }
        let reason = resp
            .json::<serde_json::Value>()
            .await
            .ok()
            .and_then(|v| v.get("reason").and_then(|r| r.as_str()).map(str::to_owned))
            .unwrap_or_default();
        if reason == "ExpiredProviderToken" || reason == "InvalidProviderToken" {
            *self.token.lock() = None;
        }
        Err(classify(status, &reason))
    }
}

/// APNs status + `reason` → what the daemon should do.
pub fn classify(status: u16, reason: &str) -> PushError {
    match (status, reason) {
        (410, _) | (400, "BadDeviceToken" | "DeviceTokenNotForTopic") => PushError::Unregistered,
        (429, _) => PushError::RateLimited,
        (400 | 413, _) => PushError::BadRequest,
        _ => PushError::Upstream,
    }
}

/// `base64url(header) "." base64url(claims) "." base64url(r || s)`.
pub fn jwt(key: &SigningKey, key_id: &str, team_id: &str, iat: u64) -> String {
    let header = json!({ "alg": "ES256", "kid": key_id });
    let claims = json!({ "iss": team_id, "iat": iat });
    let signing_input = format!(
        "{}.{}",
        BASE64URL_NOPAD.encode(header.to_string().as_bytes()),
        BASE64URL_NOPAD.encode(claims.to_string().as_bytes())
    );
    let sig: Signature = key.sign(signing_input.as_bytes());
    format!(
        "{signing_input}.{}",
        BASE64URL_NOPAD.encode(&sig.to_bytes())
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apns_errors_map_to_daemon_actions() {
        assert_eq!(classify(410, "Unregistered"), PushError::Unregistered);
        assert_eq!(classify(400, "BadDeviceToken"), PushError::Unregistered);
        assert_eq!(classify(400, "BadCollapseId"), PushError::BadRequest);
        assert_eq!(classify(429, "TooManyRequests"), PushError::RateLimited);
        assert_eq!(classify(503, ""), PushError::Upstream);
        assert_eq!(classify(403, "InvalidProviderToken"), PushError::Upstream);
    }
}
