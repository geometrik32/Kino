-- Cache of movie release verification results shared between kino-server and kino-bot.
CREATE TABLE IF NOT EXISTS verified_movie (
    tmdb_id BIGINT PRIMARY KEY,
    has_release BOOLEAN NOT NULL,
    checked_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
