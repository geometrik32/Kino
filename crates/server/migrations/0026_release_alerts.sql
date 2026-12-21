CREATE TABLE IF NOT EXISTS release_alert (
    user_id BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    media_kind TEXT NOT NULL,
    tmdb_id BIGINT NOT NULL,
    season INTEGER NOT NULL DEFAULT 0,
    episode INTEGER NOT NULL DEFAULT 0,
    badge TEXT NOT NULL,
    release_meta TEXT,
    infohash TEXT,
    dismissed BOOLEAN NOT NULL DEFAULT FALSE,
    detected_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (user_id, media_kind, tmdb_id, season, episode)
);

CREATE INDEX IF NOT EXISTS release_alert_active_idx
    ON release_alert (user_id, detected_at DESC)
    WHERE NOT dismissed;
