//! Schema migrations, tracked in `PRAGMA user_version`. Only the daemon runs them, under its
//! flock; the CLI never opens the database.

use rusqlite::Connection;

use crate::StoreError;

/// Ordered; index + 1 is the version a migration produces. Append only.
pub const MIGRATIONS: &[&str] = &[
    include_str!("../migrations/0001_init.sql"),
    include_str!("../migrations/0002_store_indexes.sql"),
    include_str!("../migrations/0003_write_amp.sql"),
    include_str!("../migrations/0004_session_durability.sql"),
    include_str!("../migrations/0005_perf_integration.sql"),
    include_str!("../migrations/0006_session_handoff.sql"),
    include_str!("../migrations/0007_trust.sql"),
    include_str!("../migrations/0008_push.sql"),
    include_str!("../migrations/0009_fork.sql"),
    include_str!("../migrations/0010_rewind.sql"),
];

pub fn schema_version(conn: &Connection) -> Result<u32, StoreError> {
    Ok(conn.query_row("PRAGMA user_version", [], |r| r.get(0))?)
}

/// Brings the database to the latest version, one transaction per migration. Refuses a
/// database newer than this build: versions never downgrade (SPEC §4.4).
pub fn migrate(conn: &mut Connection) -> Result<u32, StoreError> {
    let current = schema_version(conn)? as usize;
    if current > MIGRATIONS.len() {
        return Err(StoreError::TooNew {
            found: current as u32,
            supported: MIGRATIONS.len() as u32,
        });
    }
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(current) {
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", (i + 1) as u32)?;
        tx.commit()?;
        tracing::info!(version = i + 1, "applied store migration");
    }
    schema_version(conn)
}
