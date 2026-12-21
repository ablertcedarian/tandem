-- M5 trust (SPEC §10.2-10.5, docs/M5-INTERFACES.md §5-7): enrolled devices, member caps and
-- quotas, invite psks, per-session share switches and the audit log. Pairings, knocks and
-- presence are in memory only (minutes-long, bound to live connections).

-- One row per enrolled Noise static key (owner device, member device or guest key). The
-- device secret is never stored: `psk` is HKDF(secret, "device", device_id), which is what the
-- Noise responder needs and nothing else.
CREATE TABLE devices (
  device_id    BLOB PRIMARY KEY,
  principal_id BLOB    NOT NULL,
  info         BLOB    NOT NULL,     -- JSON DeviceInfo
  noise_static BLOB    NOT NULL,
  psk          BLOB    NOT NULL,
  created_ms   INTEGER NOT NULL,
  last_seen_ms INTEGER,
  expires_ms   INTEGER,              -- guest keys end with their invite
  revoked_ms   INTEGER,
  invite_id    BLOB                  -- the invite that admitted a guest key (revoking it ends the key)
) STRICT;
CREATE INDEX devices_principal ON devices(principal_id);

-- Per-member turn cap and quota (JSON TurnCap / Quota; NULL = the default / unlimited).
ALTER TABLE members ADD COLUMN cap BLOB;
ALTER TABLE members ADD COLUMN quota BLOB;

-- The invite psk (HKDF(secret, "invite", invite_id)); the link secret itself is never stored.
ALTER TABLE invites ADD COLUMN psk BLOB;

-- Owner switches per session (SPEC §10.5 PTY viewing opt-in).
CREATE TABLE thread_share (
  thread_id  BLOB PRIMARY KEY,
  pty_view   INTEGER NOT NULL DEFAULT 0,
  updated_ms INTEGER NOT NULL
) STRICT, WITHOUT ROWID;

-- Every refusal and every member action (SPEC §10.3). One line of detail, never content.
CREATE TABLE audit (
  audit_seq INTEGER PRIMARY KEY,       -- rowid; audit rows are never deleted, so it only grows
  at_ms     INTEGER NOT NULL,
  actor     BLOB    NOT NULL,        -- JSON Author
  action    INTEGER NOT NULL,        -- codes in src/trust.rs
  thread_id BLOB,
  target    TEXT,
  detail    TEXT
) STRICT;
CREATE INDEX audit_thread ON audit(thread_id, audit_seq) WHERE thread_id IS NOT NULL;
