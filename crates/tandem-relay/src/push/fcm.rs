//! FCM HTTP v1 (`POST /v1/projects/<project>/messages:send`). The OAuth access token comes from
//! the runtime service account via the metadata server (Cloud Run), cached until a minute
//! before it expires; the service account needs `roles/firebasecloudmessaging.admin` on the
//! Firebase project (README).

use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::json;
use tandem_proto::relay::{PushError, PushPriority, PushRequest};

use super::TITLE;
use crate::config::FcmConfig;

#[derive(Debug)]
pub struct Fcm {
    config: FcmConfig,
    http: reqwest::Client,
    token: Mutex<Option<(String, Instant)>>,
}

#[derive(Deserialize)]
struct AccessToken {
    access_token: String,
    expires_in: u64,
}

impl Fcm {
    pub fn new(config: FcmConfig) -> anyhow::Result<Self> {
        Ok(Self {
            config,
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(15))
                .build()?,
            token: Mutex::new(None),
        })
    }

    async fn access_token(&self) -> Result<String, PushError> {
        if let Some((t, until)) = self.token.lock().as_ref()
            && Instant::now() < *until
        {
            return Ok(t.clone());
        }
        let resp = self
            .http
            .get(&self.config.token_url)
            .header("Metadata-Flavor", "Google")
            .send()
            .await
            .map_err(|_| PushError::Upstream)?;
        if !resp.status().is_success() {
            return Err(PushError::Upstream);
        }
        let t: AccessToken = resp.json().await.map_err(|_| PushError::Upstream)?;
        let until = Instant::now() + Duration::from_secs(t.expires_in.saturating_sub(60));
        *self.token.lock() = Some((t.access_token.clone(), until));
        Ok(t.access_token)
    }

    pub async fn send(&self, req: &PushRequest, alert: &str) -> Result<(), PushError> {
        if !self.config.app_ids.is_empty() && !self.config.app_ids.iter().any(|a| a == &req.app_id)
        {
            return Err(PushError::BadRequest);
        }
        let token = self.access_token().await?;
        let priority = match req.priority {
            PushPriority::High => "HIGH",
            PushPriority::Normal => "NORMAL",
        };
        let body = json!({
            "message": {
                "token": req.token,
                "notification": { "title": TITLE, "body": alert },
                "data": { "o": req.opaque },
                "android": {
                    "collapse_key": req.collapse_id,
                    "priority": priority,
                    "restricted_package_name": req.app_id,
                },
            }
        });
        let url = format!(
            "{}/v1/projects/{}/messages:send",
            self.config.send_url.trim_end_matches('/'),
            self.config.project_id
        );
        let resp = self
            .http
            .post(url)
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .map_err(|_| PushError::Upstream)?;
        let status = resp.status().as_u16();
        if status == 200 {
            return Ok(());
        }
        let code = resp
            .json::<serde_json::Value>()
            .await
            .ok()
            .and_then(|v| {
                v.pointer("/error/details/0/errorCode")
                    .or_else(|| v.pointer("/error/status"))
                    .and_then(|c| c.as_str())
                    .map(str::to_owned)
            })
            .unwrap_or_default();
        if status == 401 {
            *self.token.lock() = None;
        }
        Err(classify(status, &code))
    }
}

pub fn classify(status: u16, code: &str) -> PushError {
    match (status, code) {
        (404, _) | (_, "UNREGISTERED") => PushError::Unregistered,
        (429, _) | (_, "QUOTA_EXCEEDED") => PushError::RateLimited,
        (400, _) => PushError::BadRequest,
        _ => PushError::Upstream,
    }
}
