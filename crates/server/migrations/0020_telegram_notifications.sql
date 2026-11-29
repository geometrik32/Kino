CREATE TABLE telegram_notification (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    telegram_id BIGINT NOT NULL,
    media_kind TEXT NOT NULL,
    tmdb_id BIGINT NOT NULL,
    season INTEGER NOT NULL DEFAULT 0,
    episode INTEGER NOT NULL DEFAULT 0,
    infohash TEXT,
    title TEXT,
    size_bytes BIGINT,
    next_attempt_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    attempts INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX telegram_notification_due ON telegram_notification (next_attempt_at, id);

CREATE FUNCTION enqueue_ready_download_notification() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    parent preload%ROWTYPE;
    notification_season INTEGER;
    notification_episode INTEGER;
BEGIN
    IF OLD.state = 'ready' OR NEW.state <> 'ready' THEN
        RETURN NEW;
    END IF;
    IF TG_TABLE_NAME = 'preload' THEN
        IF NOT NEW.whole_torrent THEN
            RETURN NEW;
        END IF;
        parent := NEW;
        notification_season := NEW.season;
        notification_episode := 0;
    ELSE
        SELECT * INTO parent FROM preload WHERE id = NEW.preload_id;
        IF NOT FOUND OR parent.whole_torrent OR parent.state = 'deleted' THEN
            RETURN NEW;
        END IF;
        notification_season := NEW.season;
        notification_episode := NEW.episode;
    END IF;
    INSERT INTO telegram_notification (telegram_id, media_kind, tmdb_id, season, episode, infohash, title, size_bytes)
    SELECT telegram_id, parent.media_kind, parent.tmdb_id, notification_season, notification_episode,
           parent.infohash, parent.title, NEW.size_bytes
    FROM users WHERE id = parent.user_id AND telegram_id > 0;
    RETURN NEW;
END;
$$;

CREATE TRIGGER preload_ready_notification AFTER UPDATE OF state ON preload
FOR EACH ROW EXECUTE FUNCTION enqueue_ready_download_notification();

CREATE TRIGGER episode_ready_notification AFTER UPDATE OF state ON preload_episode
FOR EACH ROW EXECUTE FUNCTION enqueue_ready_download_notification();
