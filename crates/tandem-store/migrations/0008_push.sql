-- M5 relay (docs/M5-INTERFACES.md §3.5): one push token per enrolled device, registered by the
-- phone over its end-to-end session (`push.register`). The token is the only thing the relay
-- needs to address the device; notifications carry a phase and an opaque id, never content.
CREATE TABLE push_tokens (
  device_id     BLOB PRIMARY KEY,
  platform      BLOB    NOT NULL,     -- JSON PushPlatform
  token         TEXT    NOT NULL,
  environment   BLOB    NOT NULL,     -- JSON PushEnvironment
  app_id        TEXT    NOT NULL,
  registered_ms INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
