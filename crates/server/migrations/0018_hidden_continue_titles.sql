CREATE TABLE hidden_continue_titles (
    user_id BIGINT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    media_kind TEXT NOT NULL CHECK (media_kind IN ('movie', 'tv')),
    tmdb_id BIGINT NOT NULL,
    hidden_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (user_id, media_kind, tmdb_id)
);
