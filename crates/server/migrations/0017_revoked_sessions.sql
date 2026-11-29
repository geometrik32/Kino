CREATE TABLE revoked_session (
    fingerprint BYTEA PRIMARY KEY,
    expires_at TIMESTAMPTZ NOT NULL
);

CREATE INDEX revoked_session_expiry ON revoked_session (expires_at);
