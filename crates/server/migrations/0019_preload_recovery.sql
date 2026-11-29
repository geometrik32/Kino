CREATE TABLE preload_submission (
    user_id BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    infohash TEXT NOT NULL,
    media_kind TEXT NOT NULL,
    tmdb_id BIGINT NOT NULL,
    season INTEGER NOT NULL,
    episode INTEGER NOT NULL,
    title TEXT,
    checked_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (user_id, infohash, season, episode)
);

CREATE TABLE preload_cleanup (
    infohash TEXT PRIMARY KEY,
    preload_ids BIGINT[] NOT NULL,
    checked_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
