CREATE TABLE viewing_state (
    user_id BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    media_kind TEXT NOT NULL CHECK (media_kind IN ('movie', 'tv')),
    tmdb_id BIGINT NOT NULL,
    season INT NOT NULL,
    episode INT NOT NULL,
    watched_sec DOUBLE PRECISION NOT NULL DEFAULT 0 CHECK (watched_sec >= 0),
    completed_at TIMESTAMPTZ[] NOT NULL DEFAULT '{}',
    finished BOOLEAN NOT NULL DEFAULT FALSE,
    closed_at_ms BIGINT,
    PRIMARY KEY (user_id, media_kind, tmdb_id, season, episode)
);

CREATE TABLE viewing_meter (
    user_id BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    media_kind TEXT NOT NULL,
    tmdb_id BIGINT NOT NULL,
    season INT NOT NULL,
    episode INT NOT NULL,
    playback_started_at_ms BIGINT NOT NULL,
    reported_sec DOUBLE PRECISION NOT NULL DEFAULT 0,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (user_id, media_kind, tmdb_id, season, episode, playback_started_at_ms)
);

INSERT INTO viewing_state (user_id, media_kind, tmdb_id, season, episode, completed_at, finished)
SELECT user_id, media_kind, tmdb_id, 0, 0,
       array_fill('2026-11-25 00:00:00+03'::timestamptz,
                  ARRAY[GREATEST(completed_movie_views, CASE WHEN status = 'watched' THEN 1 ELSE 0 END)]),
       COALESCE(status = 'watched', FALSE)
FROM title_state
WHERE media_kind = 'movie' AND (completed_movie_views > 0 OR status = 'watched');

INSERT INTO viewing_state (user_id, media_kind, tmdb_id, season, episode, completed_at, finished)
SELECT user_id, media_kind, tmdb_id, season, episode,
       ARRAY['2026-11-25 00:00:00+03'::timestamptz], TRUE
FROM watch_progress WHERE finished
ON CONFLICT DO NOTHING;

UPDATE title_state t
SET completed_movie_views = GREATEST(t.completed_movie_views, cardinality(v.completed_at))
FROM viewing_state v
WHERE t.user_id=v.user_id AND t.media_kind='movie' AND v.media_kind='movie'
    AND t.tmdb_id=v.tmdb_id AND v.season=0 AND v.episode=0;
