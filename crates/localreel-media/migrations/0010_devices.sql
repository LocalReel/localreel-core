-- Native clients: long-lived device tokens.
--
-- The browser signs in with an HttpOnly session cookie and echoes a CSRF token.
-- A native app cannot use either safely: it has no browser cookie jar shared
-- with its media player, and there is no same-origin page to protect. A device
-- token is therefore a separate credential:
--
--   * opaque, high entropy, returned exactly once when the app signs in;
--   * stored only as a SHA-256 hash, so a database copy cannot be replayed;
--   * sent as `Authorization: Bearer ...`, never as a cookie, so no browser
--     sends it automatically and CSRF does not apply;
--   * revocable from the console and ended by a password change.

CREATE TABLE devices (
    id           TEXT PRIMARY KEY,
    token_hash   TEXT NOT NULL UNIQUE,
    user_id      INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name         TEXT NOT NULL,
    created_at   INTEGER NOT NULL,
    last_used_at INTEGER NOT NULL,
    expires_at   INTEGER NOT NULL,
    user_agent   TEXT
);

CREATE INDEX idx_devices_user ON devices(user_id);
CREATE INDEX idx_devices_expires ON devices(expires_at);
