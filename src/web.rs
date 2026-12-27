//! Local web UI (`pb --web`).
//!
//! Serves a single-page app plus a small JSON API on localhost. The API
//! composes the same modules the CLI does: Spotify for live player state,
//! the SQLite cache for library/stats, and the lyrics client on demand.
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Context, Result};
use axum::{
    extract::{Path, Query, State},
    http::{header, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::db::{Database, TrackInfo};
use crate::lyrics::LyricsClient;
use crate::spotify::{Control, SpotifyClient};

const INDEX_HTML: &str = include_str!("../web/index.html");

#[derive(Clone)]
struct AppState {
    db: Arc<Mutex<Database>>,
    lyrics: Arc<LyricsClient>,
}

impl AppState {
    /// Run a closure against the database. Never hold this across an await.
    fn with_db<T>(&self, f: impl FnOnce(&Database) -> Result<T>) -> Result<T> {
        let db = self
            .db
            .lock()
            .map_err(|_| anyhow!("database lock poisoned"))?;
        f(&db)
    }
}

/// API error rendered as `{"error": "..."}` with a status code (500 by default).
struct AppError(StatusCode, anyhow::Error);

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": format!("{:#}", self.1) }))).into_response()
    }
}

impl<E: Into<anyhow::Error>> From<E> for AppError {
    fn from(e: E) -> Self {
        Self(StatusCode::INTERNAL_SERVER_ERROR, e.into())
    }
}

fn not_found(id: &str) -> AppError {
    AppError(StatusCode::NOT_FOUND, anyhow!("track not found: {id}"))
}

type ApiResult = std::result::Result<Json<Value>, AppError>;

/// Start the web server on `127.0.0.1:port` and serve until Ctrl-C.
pub async fn serve(db: Database, port: u16) -> Result<()> {
    let state = AppState {
        db: Arc::new(Mutex::new(db)),
        lyrics: Arc::new(LyricsClient::new()),
    };

    let addr = format!("127.0.0.1:{port}");
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .with_context(|| format!("Failed to bind {addr} (is another pb --web running?)"))?;
    println!("🌐 playbot web UI running at http://{addr}  (Ctrl-C to stop)");

    axum::serve(listener, router(state))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/api/now", get(now_playing))
        .route("/api/control/{action}", post(control))
        .route("/api/tracks", get(tracks))
        .route("/api/track/{id}", get(track))
        .route("/api/track/{id}/lyrics", post(fetch_lyrics))
        .route("/api/stats", get(stats))
        .with_state(state)
}

async fn index() -> impl IntoResponse {
    (
        [(header::CACHE_CONTROL, "no-cache")],
        Html(INDEX_HTML.to_string()),
    )
}

/// Live player state merged with whatever the cache knows about the track.
///
/// A track seen for the first time is cached (without lyrics) so the UI can
/// then request lyrics via `/api/track/{id}/lyrics`.
async fn now_playing(State(st): State<AppState>) -> ApiResult {
    let player = match SpotifyClient::new()?.get_player_state().await {
        Ok(p) => p,
        Err(e) => return Ok(Json(json!({ "state": "error", "error": format!("{e:#}") }))),
    };

    let mut v = serde_json::to_value(&player)?;
    if let Some(track) = &player.track {
        let (cached, play_count) = st.with_db(|db| {
            let cached = match db.get_track_info(&track.track_id)? {
                Some(t) => t,
                None => {
                    db.insert_track_info(track)?;
                    track.clone()
                }
            };
            Ok((cached, db.get_play_count(&track.track_id).unwrap_or(0)))
        })?;
        v["track"] = serde_json::to_value(&cached)?;
        v["track"]["play_count"] = json!(play_count);
    }
    Ok(Json(v))
}

async fn control(Path(action): Path<String>) -> ApiResult {
    let action = Control::parse(&action)
        .ok_or_else(|| AppError(StatusCode::BAD_REQUEST, anyhow!("unknown action: {action}")))?;
    SpotifyClient::new()?.control(action).await?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct TracksQuery {
    q: Option<String>,
    sort: Option<String>,
}

/// Library listing: search when `q` is set, else all tracks (`sort=recent`
/// for cache order, default alphabetical by artist). Lyrics are omitted to
/// keep the payload small; fetch `/api/track/{id}` for the full record.
async fn tracks(State(st): State<AppState>, Query(q): Query<TracksQuery>) -> ApiResult {
    let (tracks, total) = st.with_db(|db| {
        let tracks = match q.q.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(query) => db.search_tracks(query)?,
            None if q.sort.as_deref() == Some("recent") => {
                db.get_recent_tracks(i64::MAX as usize)?
            }
            None => db.get_all_tracks()?,
        };
        Ok((tracks, db.count_tracks()?))
    })?;

    let items: Vec<Value> = tracks
        .iter()
        .map(|t| {
            json!({
                "track_id": t.track_id,
                "track_name": t.track_name,
                "artist_name": t.artist_name,
                "album_name": t.album_name,
                "duration_ms": t.duration_ms,
                "has_lyrics": t.lyrics.is_some(),
            })
        })
        .collect();
    Ok(Json(json!({ "total": total, "tracks": items })))
}

async fn track(State(st): State<AppState>, Path(id): Path<String>) -> ApiResult {
    let (t, play_count) =
        st.with_db(|db| Ok((db.get_track_info(&id)?, db.get_play_count(&id).unwrap_or(0))))?;
    let t = t.ok_or_else(|| not_found(&id))?;
    let mut v = serde_json::to_value(&t)?;
    v["play_count"] = json!(play_count);
    Ok(Json(v))
}

/// Fetch (or re-fetch) lyrics for a cached track and store them.
async fn fetch_lyrics(State(st): State<AppState>, Path(id): Path<String>) -> ApiResult {
    let t: TrackInfo = st
        .with_db(|db| db.get_track_info(&id))?
        .ok_or_else(|| not_found(&id))?;

    let lyrics = st.lyrics.get_lyrics(&t).await?;
    let updated = TrackInfo {
        lyrics: Some(lyrics),
        ..t
    };
    st.with_db(|db| db.insert_track_info(&updated))?;
    Ok(Json(serde_json::to_value(&updated)?))
}

#[derive(Deserialize)]
struct StatsQuery {
    days: Option<usize>,
}

async fn stats(State(st): State<AppState>, Query(q): Query<StatsQuery>) -> ApiResult {
    let days = q.days.unwrap_or(30);
    let stats = st.with_db(|db| db.get_stats(days))?;
    Ok(Json(serde_json::to_value(&stats)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    fn test_state() -> AppState {
        let db = Database::new(":memory:").unwrap();
        db.init().unwrap();
        db.insert_track_info(&TrackInfo {
            track_id: "spotify:track:1".into(),
            track_name: "Bohemian Rhapsody".into(),
            artist_name: "Queen".into(),
            album_name: "A Night at the Opera".into(),
            release_date: String::new(),
            duration_ms: 354_000,
            popularity: 0,
            genres: String::new(),
            lyrics: Some("Is this the real life?".into()),
            producers: String::new(),
            writers: String::new(),
        })
        .unwrap();
        AppState {
            db: Arc::new(Mutex::new(db)),
            lyrics: Arc::new(LyricsClient::new()),
        }
    }

    async fn get_json(uri: &str) -> (StatusCode, Value) {
        let res = router(test_state())
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn tracks_lists_and_searches() {
        let (s, v) = get_json("/api/tracks").await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["total"], 1);
        assert_eq!(v["tracks"][0]["has_lyrics"], true);

        let (_, v) = get_json("/api/tracks?q=queen").await;
        assert_eq!(v["tracks"].as_array().unwrap().len(), 1);
        let (s, v) = get_json("/api/tracks?sort=recent").await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["tracks"].as_array().unwrap().len(), 1);

        let (_, v) = get_json("/api/tracks?q=nomatch").await;
        assert!(v["tracks"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn track_detail_and_missing() {
        let (s, v) = get_json("/api/track/spotify%3Atrack%3A1").await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["lyrics"], "Is this the real life?");
        assert_eq!(v["play_count"], 0);

        let (s, v) = get_json("/api/track/spotify%3Atrack%3Anope").await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        assert!(v["error"].as_str().unwrap().contains("not found"));
    }

    #[tokio::test]
    async fn stats_and_index() {
        let (s, v) = get_json("/api/stats?days=7").await;
        assert_eq!(s, StatusCode::OK);
        assert!(v["top_tracks"].as_array().unwrap().is_empty());

        let res = router(test_state())
            .oneshot(Request::get("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }
}
