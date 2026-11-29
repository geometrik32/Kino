ALTER TABLE title_state
    ADD COLUMN completed_movie_views INT NOT NULL DEFAULT 0 CHECK (completed_movie_views >= 0),
    ADD COLUMN movie_closed_at_ms BIGINT;

UPDATE title_state
SET completed_movie_views = 1
WHERE media_kind = 'movie' AND status = 'watched';

INSERT INTO title_state (user_id, media_kind, tmdb_id, status, completed_movie_views)
SELECT user_id, media_kind, tmdb_id, 'watched', 1
FROM watch_progress
WHERE media_kind = 'movie' AND season = 0 AND episode = 0 AND finished
ON CONFLICT (user_id, media_kind, tmdb_id) DO UPDATE SET completed_movie_views = 1;
