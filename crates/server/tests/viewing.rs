#[path = "common/mod.rs"]
mod common;

use axum::http::{Method, StatusCode};
use common::*;
use serde_json::json;
use sqlx::PgPool;

async fn elapse(pool: &PgPool) {
    sqlx::query("UPDATE viewing_meter SET updated_at=now()-interval '10 minutes'")
        .execute(pool)
        .await
        .unwrap();
}

#[sqlx::test(migrations = "./migrations")]
async fn viewing_time_counts_once_for_movies_and_episodes(pool: PgPool) {
    let app = test_app(pool.clone());
    let user = login_ok(&app, ADMIN_TG, None).await;
    for kind in ["movie", "tv"] {
        let started = chrono::Utc::now().timestamp_millis();
        let update = |position, watched| {
            json!({
                "kind": kind, "tmdb_id": 603, "season": if kind == "tv" { 1 } else { 0 },
                "episode": if kind == "tv" { 1 } else { 0 }, "position_sec": position,
                "duration_sec": 100.0, "playback_started_at_ms": started, "watched_sec": watched
            })
        };
        let send = |body| call(&app, Method::PUT, "/api/progress", Some(&user.token), Some(body));
        let (code, saved) = send(update(0.0, 0.0)).await;
        assert_eq!(code, StatusCode::OK, "{saved}");
        elapse(&pool).await;
        let (_, saved) = send(update(99.0, 2.0)).await;
        assert_eq!(saved["finished"], false, "a seek to the end must not count");
        elapse(&pool).await;
        let (_, saved) = send(update(99.0, 2.0)).await;
        assert_eq!(saved["finished"], false, "waiting or retrying adds no credit");
        elapse(&pool).await;
        let (_, saved) = send(update(40.0, 69.0)).await;
        assert_eq!(saved["finished"], false);
        elapse(&pool).await;
        let (_, saved) = send(update(41.0, 70.0)).await;
        assert_eq!(
            saved["finished"], false,
            "watching 70% without reaching the end must not mark finished"
        );
        elapse(&pool).await;
        let (a, b) = tokio::join!(send(update(95.0, 70.0)), send(update(95.0, 70.0)));
        assert_eq!(a.0, StatusCode::OK, "{:?}", a.1);
        assert_eq!(b.0, StatusCode::OK, "{:?}", b.1);
        assert_eq!(a.1["finished"], true);
        let count: i64 = sqlx::query_scalar(
            "SELECT cardinality(completed_at)::bigint FROM viewing_state WHERE media_kind=$1 AND tmdb_id=603",
        )
        .bind(kind)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 1);
        let (_, saved) = send(update(1.0, 80.0)).await;
        assert_eq!(
            saved["finished"], true,
            "late messages cannot restart a completed viewing"
        );
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn manual_mark_has_a_date_and_is_idempotent(pool: PgPool) {
    let app = test_app(pool);
    let user = login_ok(&app, ADMIN_TG, None).await;
    for kind in ["movie", "tv"] {
        let body = json!({"kind":kind,"tmdb_id":603,"season":1,"episodes":[1],"watched":true});
        for _ in 0..2 {
            let (code, response) = call(&app, Method::POST, "/api/marks", Some(&user.token), Some(body.clone())).await;
            assert_eq!(code, StatusCode::NO_CONTENT, "{response}");
        }
        let (code, state) = call(
            &app,
            Method::GET,
            &format!("/api/title/{kind}/603/state"),
            Some(&user.token),
            None,
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{state}");
        assert_eq!(state["viewings"][0]["completed_at"].as_array().unwrap().len(), 1);
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn viewing_time_survives_a_new_session_and_stays_private(pool: PgPool) {
    let app = test_app(pool.clone());
    let owner = login_ok(&app, ADMIN_TG, None).await;
    let (_, invite) = call(&app, Method::POST, "/api/invites", Some(&owner.token), None).await;
    let guest = login_ok(&app, 90210, invite["code"].as_str()).await;
    let started = chrono::Utc::now().timestamp_millis();
    for (token, watched, session) in [
        (&owner.token, 40.0, started),
        (&guest.token, 2.0, started),
        (&owner.token, 30.0, started + 1),
    ] {
        let body = |total| {
            json!({"kind":"movie","tmdb_id":603,"position_sec":99.0,
            "duration_sec":100.0,"playback_started_at_ms":session,"watched_sec":total})
        };
        call(&app, Method::PUT, "/api/progress", Some(token), Some(body(0.0))).await;
        elapse(&pool).await;
        let (code, response) = call(&app, Method::PUT, "/api/progress", Some(token), Some(body(watched))).await;
        assert_eq!(code, StatusCode::OK, "{response}");
    }
    let (_, owner_state) = call(
        &app,
        Method::GET,
        "/api/title/movie/603/state",
        Some(&owner.token),
        None,
    )
    .await;
    let (_, guest_state) = call(
        &app,
        Method::GET,
        "/api/title/movie/603/state",
        Some(&guest.token),
        None,
    )
    .await;
    assert_eq!(owner_state["completed_movie_views"], 1);
    assert_eq!(guest_state["completed_movie_views"], 0);
    assert_eq!(guest_state["status"], "watching");
}

#[sqlx::test(migrations = "./migrations")]
async fn same_day_rewatch_and_remark_do_not_add_second_view(pool: PgPool) {
    let app = test_app(pool.clone());
    let user = login_ok(&app, ADMIN_TG, None).await;
    for kind in ["movie", "tv"] {
        let mark = |watched| json!({"kind":kind,"tmdb_id":603,"season":1,"episodes":[1],"watched":watched});
        let (code, _) = call(&app, Method::POST, "/api/marks", Some(&user.token), Some(mark(true))).await;
        assert_eq!(code, StatusCode::NO_CONTENT);
        let (code, _) = call(&app, Method::POST, "/api/marks", Some(&user.token), Some(mark(false))).await;
        assert_eq!(code, StatusCode::NO_CONTENT);
        let (code, _) = call(&app, Method::POST, "/api/marks", Some(&user.token), Some(mark(true))).await;
        assert_eq!(code, StatusCode::NO_CONTENT);

        let started = chrono::Utc::now().timestamp_millis() + 100;
        let body = |watched| {
            json!({
                "kind": kind, "tmdb_id": 603, "season": if kind == "tv" { 1 } else { 0 },
                "episode": if kind == "tv" { 1 } else { 0 }, "position_sec": 95.0,
                "duration_sec": 100.0, "playback_started_at_ms": started, "watched_sec": watched
            })
        };
        call(&app, Method::PUT, "/api/progress", Some(&user.token), Some(body(0.0))).await;
        elapse(&pool).await;
        let (code, saved) = call(&app, Method::PUT, "/api/progress", Some(&user.token), Some(body(55.0))).await;
        assert_eq!(code, StatusCode::OK, "{saved}");
        assert_eq!(saved["finished"], true);

        let count: i64 = sqlx::query_scalar(
            "SELECT cardinality(completed_at)::bigint FROM viewing_state WHERE media_kind=$1 AND tmdb_id=603",
        )
        .bind(kind)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 1, "{kind} must not gain a second view on the same day");

        sqlx::query(
            "UPDATE viewing_state SET completed_at = ARRAY[now() - interval '1 day'] WHERE media_kind=$1 AND tmdb_id=603",
        )
        .bind(kind)
        .execute(&pool)
        .await
        .unwrap();

        let next_day_started = started + 1000;
        let next_body = |watched| {
            json!({
                "kind": kind, "tmdb_id": 603, "season": if kind == "tv" { 1 } else { 0 },
                "episode": if kind == "tv" { 1 } else { 0 }, "position_sec": 95.0,
                "duration_sec": 100.0, "playback_started_at_ms": next_day_started, "watched_sec": watched
            })
        };
        call(
            &app,
            Method::PUT,
            "/api/progress",
            Some(&user.token),
            Some(next_body(0.0)),
        )
        .await;
        elapse(&pool).await;
        let (code, saved) = call(
            &app,
            Method::PUT,
            "/api/progress",
            Some(&user.token),
            Some(next_body(55.0)),
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{saved}");
        assert_eq!(saved["finished"], true);

        let count: i64 = sqlx::query_scalar(
            "SELECT cardinality(completed_at)::bigint FROM viewing_state WHERE media_kind=$1 AND tmdb_id=603",
        )
        .bind(kind)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 2, "{kind} must gain a second view on a different day");
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn reopening_finished_media_at_end_keeps_finished_status(pool: PgPool) {
    let app = test_app(pool.clone());
    let user = login_ok(&app, ADMIN_TG, None).await;
    for kind in ["movie", "tv"] {
        let season = if kind == "tv" { 1 } else { 0 };
        let episode = if kind == "tv" { 1 } else { 0 };
        let started = chrono::Utc::now().timestamp_millis();
        let make = |started_ms, position, watched| {
            json!({
                "kind": kind,
                "tmdb_id": 603,
                "season": season,
                "episode": episode,
                "position_sec": position,
                "duration_sec": 100.0,
                "playback_started_at_ms": started_ms,
                "watched_sec": watched
            })
        };
        let (code, _) = call(
            &app,
            Method::PUT,
            "/api/progress",
            Some(&user.token),
            Some(make(started, 0.0, 0.0)),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        elapse(&pool).await;
        let (code, saved) = call(
            &app,
            Method::PUT,
            "/api/progress",
            Some(&user.token),
            Some(make(started, 95.0, 60.0)),
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{saved}");
        assert_eq!(saved["finished"], true);

        // New playback session opens at the end/credits and plays only 3 seconds.
        let reopen_started = chrono::Utc::now().timestamp_millis() + 50;
        let (code, _) = call(
            &app,
            Method::PUT,
            "/api/progress",
            Some(&user.token),
            Some(make(reopen_started, 99.0, 0.0)),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        elapse(&pool).await;
        let (code, reopened) = call(
            &app,
            Method::PUT,
            "/api/progress",
            Some(&user.token),
            Some(make(reopen_started, 100.0, 3.0)),
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{reopened}");
        assert_eq!(
            reopened["finished"], true,
            "{kind} must stay finished on brief reopen at credits"
        );

        let db_finished: bool = sqlx::query_scalar(
            "SELECT finished FROM viewing_state WHERE user_id = $1 AND media_kind = $2 AND tmdb_id = 603 AND season = $3 AND episode = $4",
        )
        .bind(user.me.id)
        .bind(kind)
        .bind(season)
        .bind(episode)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(db_finished, "{kind} viewing_state must stay finished");
    }
    let movie_status: String = sqlx::query_scalar(
        "SELECT status FROM title_state WHERE user_id = $1 AND media_kind = 'movie' AND tmdb_id = 603",
    )
    .bind(user.me.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(movie_status, "watched");
}
