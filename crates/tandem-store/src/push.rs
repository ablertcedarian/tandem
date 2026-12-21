//! M5 push tokens (`migrations/0008_push.sql`): one per enrolled device, written through
//! [`ProjectionOp::Push`](crate::ProjectionOp::Push) and read once at startup
//! ([`Store::push_tokens_blocking`]) into the daemon's push registry, which keeps them in memory.

use rusqlite::{Connection, params};
use tandem_proto::*;

use crate::rows::{from_json, id_col, json, ms, u64_col};
use crate::{Store, StoreError};

/// A device's push registration (`push.register`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushTokenRow {
    pub device_id: DeviceId,
    pub platform: PushPlatform,
    pub token: String,
    pub environment: PushEnvironment,
    pub app_id: String,
    pub registered_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushOp {
    /// Registers (or replaces) a device's token.
    Upsert(PushTokenRow),
    /// `push.unregister`, `device.revoke`, or the relay said the token is dead.
    Forget { device_id: DeviceId },
}

pub(crate) fn apply(conn: &Connection, op: &PushOp) -> Result<(), StoreError> {
    match op {
        PushOp::Upsert(r) => {
            conn.prepare_cached(
                "INSERT INTO push_tokens(device_id, platform, token, environment, app_id, \
                 registered_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
                 ON CONFLICT(device_id) DO UPDATE SET platform = excluded.platform, \
                 token = excluded.token, environment = excluded.environment, \
                 app_id = excluded.app_id, registered_ms = excluded.registered_ms",
            )?
            .execute(params![
                r.device_id.to_bytes(),
                json(&r.platform)?,
                r.token,
                json(&r.environment)?,
                r.app_id,
                ms(r.registered_ms),
            ])?;
        }
        PushOp::Forget { device_id } => {
            conn.prepare_cached("DELETE FROM push_tokens WHERE device_id = ?1")?
                .execute([device_id.to_bytes()])?;
        }
    }
    Ok(())
}

fn load(conn: &Connection) -> Result<Vec<PushTokenRow>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT device_id, platform, token, environment, app_id, registered_ms FROM push_tokens",
    )?;
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(PushTokenRow {
            device_id: id_col(row, 0, DeviceId::from_bytes)?,
            platform: from_json(&row.get::<_, Vec<u8>>(1)?)?,
            token: row.get(2)?,
            environment: from_json(&row.get::<_, Vec<u8>>(3)?)?,
            app_id: row.get(4)?,
            registered_ms: u64_col(row, 5)?,
        });
    }
    Ok(out)
}

impl Store {
    /// Every registered push token, read synchronously on a fresh read-only connection (once,
    /// while the daemon starts).
    pub fn push_tokens_blocking(&self) -> Result<Vec<PushTokenRow>, StoreError> {
        let conn = crate::reader::connect(self.path(), self.options())?;
        load(&conn)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CommitBatch, ProjectionOp, StoreOptions};

    #[tokio::test]
    async fn push_tokens_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("db"), StoreOptions::default()).unwrap();
        let row = PushTokenRow {
            device_id: DeviceId::new(),
            platform: PushPlatform::Apns,
            token: "abc".into(),
            environment: PushEnvironment::Sandbox,
            app_id: "dev.tandem.app".into(),
            registered_ms: 5,
        };
        let commit = |op| {
            store.commit(CommitBatch {
                projection_ops: vec![ProjectionOp::Push(op)],
                ..CommitBatch::default()
            })
        };
        commit(PushOp::Upsert(row.clone())).await.unwrap().unwrap();
        assert_eq!(store.push_tokens_blocking().unwrap(), vec![row.clone()]);
        let mut newer = row.clone();
        newer.token = "def".into();
        commit(PushOp::Upsert(newer.clone()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(store.push_tokens_blocking().unwrap(), vec![newer]);
        commit(PushOp::Forget {
            device_id: row.device_id,
        })
        .await
        .unwrap()
        .unwrap();
        assert!(store.push_tokens_blocking().unwrap().is_empty());
    }
}
