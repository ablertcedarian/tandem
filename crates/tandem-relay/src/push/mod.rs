//! Content-free push (SPEC §10.7, `M5-INTERFACES.md` §3.5). The daemon sends a
//! [`PushRequest`]; the relay validates it, applies the per-daemon and per-device-token rate
//! limits, and sends a fixed alert for the phase with only the opaque id as custom data.
//! Nothing here names a thread, a model or any content, and nothing is logged but counts.

pub mod apns;
pub mod fcm;

use sha2::{Digest, Sha256};
use tandem_proto::enums::{PushPhase, PushPlatform};
use tandem_proto::relay::{PushError, PushRequest};

use crate::config::Config;
use crate::ratelimit::KeyedLimiter;

/// The fixed, generic text for each phase that sends a push. Other phases are refused.
pub fn alert_for(phase: PushPhase) -> Option<&'static str> {
    match phase {
        PushPhase::WaitingForApproval => Some("Approval needed"),
        PushPhase::WaitingForInput => Some("Input needed"),
        PushPhase::Completed => Some("Turn finished"),
        PushPhase::Failed => Some("Turn failed"),
        PushPhase::Starting | PushPhase::Running | PushPhase::Stale => None,
    }
}

/// Title of every notification.
pub const TITLE: &str = "tandem";

#[derive(Debug)]
pub struct PushSender {
    apns: Option<apns::Apns>,
    fcm: Option<fcm::Fcm>,
    per_daemon: KeyedLimiter<String>,
    per_token: KeyedLimiter<[u8; 32]>,
}

impl PushSender {
    pub fn new(config: &Config) -> anyhow::Result<Self> {
        Ok(Self {
            apns: config.push.apns.clone().map(apns::Apns::new).transpose()?,
            fcm: config.push.fcm.clone().map(fcm::Fcm::new).transpose()?,
            per_daemon: KeyedLimiter::new(config.limits.push_per_daemon_per_min),
            per_token: KeyedLimiter::new(config.limits.push_per_token_per_min),
        })
    }

    pub fn configured(&self) -> bool {
        self.apns.is_some() || self.fcm.is_some()
    }

    pub async fn send(&self, daemon_id: &str, req: &PushRequest) -> Result<(), PushError> {
        let alert = alert_for(req.phase).ok_or(PushError::BadRequest)?;
        validate(req)?;
        match req.platform {
            PushPlatform::Apns if self.apns.is_none() => return Err(PushError::NotConfigured),
            PushPlatform::Fcm if self.fcm.is_none() => return Err(PushError::NotConfigured),
            _ => {}
        }
        if !self.per_daemon.allow(&daemon_id.to_owned()) {
            return Err(PushError::RateLimited);
        }
        let token_key: [u8; 32] = Sha256::digest(req.token.as_bytes()).into();
        if !self.per_token.allow(&token_key) {
            return Err(PushError::RateLimited);
        }
        let started = std::time::Instant::now();
        let result = match req.platform {
            PushPlatform::Apns => match &self.apns {
                Some(a) => a.send(req, alert).await,
                None => Err(PushError::NotConfigured),
            },
            PushPlatform::Fcm => match &self.fcm {
                Some(f) => f.send(req, alert).await,
                None => Err(PushError::NotConfigured),
            },
        };
        tracing::info!(
            platform = ?req.platform,
            ok = result.is_ok(),
            error = ?result.as_ref().err(),
            ms = started.elapsed().as_millis() as u64,
            "push"
        );
        result
    }
}

fn opaque_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn validate(req: &PushRequest) -> Result<(), PushError> {
    let app_ok = !req.app_id.is_empty()
        && req.app_id.len() <= 255
        && req
            .app_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    let token_ok = match req.platform {
        PushPlatform::Apns => {
            !req.token.is_empty()
                && req.token.len() <= 200
                && req.token.bytes().all(|b| b.is_ascii_hexdigit())
        }
        PushPlatform::Fcm => {
            !req.token.is_empty()
                && req.token.len() <= 4096
                && req
                    .token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_:.".contains(&b))
        }
    };
    if app_ok && token_ok && opaque_ok(&req.opaque) && opaque_ok(&req.collapse_id) {
        Ok(())
    } else {
        Err(PushError::BadRequest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tandem_proto::enums::PushEnvironment;
    use tandem_proto::relay::PushPriority;

    fn req() -> PushRequest {
        PushRequest {
            id: 1,
            platform: PushPlatform::Apns,
            token: "ab".repeat(32),
            environment: PushEnvironment::Sandbox,
            app_id: "dev.tandem.app".into(),
            phase: PushPhase::WaitingForApproval,
            opaque: "o_123".into(),
            collapse_id: "c-1".into(),
            priority: PushPriority::High,
        }
    }

    #[test]
    fn validation_rejects_anything_that_could_carry_content() {
        assert_eq!(validate(&req()), Ok(()));
        for bad in [
            PushRequest {
                opaque: "a thread title".into(),
                ..req()
            },
            PushRequest {
                opaque: "x".repeat(65),
                ..req()
            },
            PushRequest {
                collapse_id: String::new(),
                ..req()
            },
            PushRequest {
                token: "not hex".into(),
                ..req()
            },
            PushRequest {
                app_id: "a/b".into(),
                ..req()
            },
        ] {
            assert_eq!(validate(&bad), Err(PushError::BadRequest));
        }
        assert!(alert_for(PushPhase::Running).is_none());
    }

    #[tokio::test]
    async fn unconfigured_platforms_answer_not_configured() {
        let s = PushSender::new(&Config::local(Default::default())).unwrap();
        assert!(!s.configured());
        assert_eq!(s.send("D", &req()).await, Err(PushError::NotConfigured));
        let running = PushRequest {
            phase: PushPhase::Running,
            ..req()
        };
        assert_eq!(s.send("D", &running).await, Err(PushError::BadRequest));
    }
}
