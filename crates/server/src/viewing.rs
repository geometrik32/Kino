use chrono::Utc;
use kino_core::ProgressUpdate;
use sqlx::Row;

pub struct ViewingSave {
    pub accepted: bool,
    pub finished: bool,
    pub newly_finished: bool,
}

/// The caller holds the title lock, serializing devices, manual marks and meter retries.
pub async fn record(
    conn: &mut sqlx::PgConnection,
    user_id: i64,
    update: &ProgressUpdate,
    season: i32,
    episode: i32,
) -> Result<ViewingSave, sqlx::Error> {
    sqlx::query(
        "INSERT INTO viewing_state (user_id, media_kind, tmdb_id, season, episode)
         VALUES ($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING",
    )
    .bind(user_id)
    .bind(update.kind.as_str())
    .bind(update.tmdb_id)
    .bind(season)
    .bind(episode)
    .execute(&mut *conn)
    .await?;
    let row = sqlx::query(
        "SELECT watched_sec, finished, closed_at_ms
         FROM viewing_state WHERE user_id=$1 AND media_kind=$2 AND tmdb_id=$3 AND season=$4 AND episode=$5
         FOR UPDATE",
    )
    .bind(user_id)
    .bind(update.kind.as_str())
    .bind(update.tmdb_id)
    .bind(season)
    .bind(episode)
    .fetch_one(&mut *conn)
    .await?;
    let was_finished: bool = row.try_get("finished")?;
    let closed_at: Option<i64> = row.try_get("closed_at_ms")?;
    let started = update.playback_started_at_ms;
    let stale = closed_at.is_some_and(|closed| started.is_none_or(|started| started <= closed));
    let mut accumulated: f64 = row.try_get("watched_sec")?;
    let mut delta = 0.0;
    if !stale {
        if let (Some(started), Some(total)) = (started, update.watched_sec.filter(|n| n.is_finite() && *n >= 0.0)) {
            let previous: Option<(f64, chrono::DateTime<Utc>)> = sqlx::query_as(
                "SELECT reported_sec, updated_at FROM viewing_meter WHERE user_id=$1 AND media_kind=$2
                 AND tmdb_id=$3 AND season=$4 AND episode=$5 AND playback_started_at_ms=$6",
            )
            .bind(user_id)
            .bind(update.kind.as_str())
            .bind(update.tmdb_id)
            .bind(season)
            .bind(episode)
            .bind(started)
            .fetch_optional(&mut *conn)
            .await?;
            let (reported, since) = previous.unwrap_or((
                0.0,
                chrono::DateTime::from_timestamp_millis(started).unwrap_or_else(Utc::now),
            ));
            // Bound credit by wall time at the highest supported speed, for this playback.
            let elapsed = (Utc::now() - since).num_milliseconds().max(0) as f64 / 1000.0;
            delta = (total - reported).max(0.0).min(elapsed * 4.0);
            sqlx::query(
                "INSERT INTO viewing_meter
                 (user_id,media_kind,tmdb_id,season,episode,playback_started_at_ms,reported_sec)
                 VALUES ($1,$2,$3,$4,$5,$6,$7)
                 ON CONFLICT (user_id,media_kind,tmdb_id,season,episode,playback_started_at_ms)
                 DO UPDATE SET updated_at=CASE WHEN EXCLUDED.reported_sec > viewing_meter.reported_sec
                     THEN now() ELSE viewing_meter.updated_at END,
                     reported_sec=GREATEST(viewing_meter.reported_sec,EXCLUDED.reported_sec)",
            )
            .bind(user_id)
            .bind(update.kind.as_str())
            .bind(update.tmdb_id)
            .bind(season)
            .bind(episode)
            .bind(started)
            .bind(total)
            .execute(&mut *conn)
            .await?;
        }
    }
    let accepted = !stale && (!was_finished || delta > 0.0);
    if !accepted {
        return Ok(ViewingSave {
            accepted,
            finished: was_finished,
            newly_finished: false,
        });
    }
    accumulated += delta;
    let at_end = kino_core::is_finished(update.position_sec, update.duration_sec);
    let finished = update.duration_sec > 0.0 && accumulated >= update.duration_sec * 0.5 && at_end;
    if was_finished && at_end && !finished {
        // Reopening already-finished media near the end/credits must not flip it back to unfinished.
        return Ok(ViewingSave {
            accepted: false,
            finished: true,
            newly_finished: false,
        });
    }
    sqlx::query(
        "UPDATE viewing_state SET watched_sec=CASE WHEN $6 THEN 0 ELSE $7 END,
             finished=$6,
             completed_at=CASE WHEN $6 AND NOT EXISTS (
                 SELECT 1 FROM unnest(completed_at) AS d
                 WHERE (d AT TIME ZONE 'Europe/Moscow')::date = (now() AT TIME ZONE 'Europe/Moscow')::date
             ) THEN array_append(completed_at, now()) ELSE completed_at END,
             closed_at_ms=CASE WHEN $6 THEN $8 ELSE closed_at_ms END
         WHERE user_id=$1 AND media_kind=$2 AND tmdb_id=$3 AND season=$4 AND episode=$5",
    )
    .bind(user_id)
    .bind(update.kind.as_str())
    .bind(update.tmdb_id)
    .bind(season)
    .bind(episode)
    .bind(finished)
    .bind(accumulated)
    .bind(Utc::now().timestamp_millis())
    .execute(&mut *conn)
    .await?;
    if finished {
        sqlx::query(
            "DELETE FROM viewing_meter WHERE user_id=$1 AND media_kind=$2 AND tmdb_id=$3 AND season=$4 AND episode=$5",
        )
        .bind(user_id)
        .bind(update.kind.as_str())
        .bind(update.tmdb_id)
        .bind(season)
        .bind(episode)
        .execute(conn)
        .await?;
    }
    Ok(ViewingSave {
        accepted,
        finished,
        newly_finished: finished,
    })
}
