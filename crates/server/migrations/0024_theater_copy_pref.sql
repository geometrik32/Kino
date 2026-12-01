-- Exclude theater copies (TS / CamRip / Screener) by default for all users.
ALTER TABLE user_prefs
    ADD COLUMN IF NOT EXISTS theater_copy BOOLEAN;

INSERT INTO user_prefs (user_id, language, max_bitrate_mbps, theater_copy)
SELECT id, 'Русский', 30, FALSE
FROM users
ON CONFLICT (user_id) DO UPDATE SET
    theater_copy = COALESCE(user_prefs.theater_copy, FALSE);
