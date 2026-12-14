//! Watch-history endpoints for the Android history extension.
//!
//! These are viewer routes: every request is scoped to the signed-in account,
//! and nothing here can write progress. Recording is opt-in on the phone; a
//! client that never calls the write endpoint produces no rows at all.

use std::sync::Arc;

use axum::extract::{Query, State};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};

use localreel_kernel::time::now_secs;
use localreel_media::{CurrentUser, HistoryEntry, HistoryQuery, RecordInput};

use crate::error::ApiError;
use crate::state::AppState;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/history", get(list))
        .route("/api/v1/history/events", post(record))
        .route("/api/v1/history/remove", post(remove))
        .route("/api/v1/history/replay", get(replay))
}

#[derive(Debug, Deserialize)]
pub struct RecordRequest {
    pub event_id: String,
    pub media_id: i64,
    #[serde(default)]
    pub work_id: Option<String>,
    #[serde(default)]
    pub episode: Option<i64>,
    #[serde(default)]
    pub position: f64,
    #[serde(default)]
    pub duration: f64,
    /// UTC seconds. The phone computes it when the frame is actually shown.
    #[serde(default)]
    pub watched_at: Option<i64>,
}

#[derive(Debug, Serialize)]
struct RecordResponse {
    event: localreel_media::WatchEvent,
}

async fn record(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    Json(body): Json<RecordRequest>,
) -> Result<Json<RecordResponse>, ApiError> {
    let event = state
        .history
        .record(
            current.user.id,
            RecordInput {
                event_id: body.event_id,
                media_id: body.media_id,
                work_id: body.work_id,
                episode: body.episode,
                position: body.position,
                duration: body.duration,
                watched_at: body.watched_at.unwrap_or_else(now_secs),
            },
        )
        .map_err(invalid)?;
    Ok(Json(RecordResponse { event }))
}

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    #[serde(default)]
    from: Option<i64>,
    #[serde(default)]
    to: Option<i64>,
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    limit: Option<i64>,
    /// `watched_at:id` from the previous page's `next_cursor`.
    #[serde(default)]
    cursor: Option<String>,
    /// `asc` for "play this day in order"; default is newest first.
    #[serde(default)]
    direction: Option<String>,
}

fn parse_cursor(raw: Option<&str>) -> Option<(i64, i64)> {
    let raw = raw?;
    let (watched_at, id) = raw.split_once(':')?;
    Some((watched_at.parse().ok()?, id.parse().ok()?))
}

#[derive(Debug, Serialize)]
struct PageResponse {
    items: Vec<HistoryEntry>,
    next_cursor: Option<String>,
    more: bool,
}

async fn list(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    Query(query): Query<ListQuery>,
) -> Result<Json<PageResponse>, ApiError> {
    if let (Some(from), Some(to)) = (query.from, query.to) {
        if from > to {
            return Err(ApiError::bad_request("from must not be after to"));
        }
    }
    let ascending = query.direction.as_deref() == Some("asc");
    let (items, more) = state
        .history
        .list(HistoryQuery {
            user_id: current.user.id,
            from: query.from,
            to: query.to,
            query: query.q,
            cursor: parse_cursor(query.cursor.as_deref()),
            limit: query.limit.unwrap_or(60),
            ascending,
        })
        .map_err(invalid)?;
    let next_cursor = items
        .last()
        .map(|entry| format!("{}:{}", entry.event.watched_at, entry.event.id));
    Ok(Json(PageResponse {
        items,
        next_cursor,
        more,
    }))
}

#[derive(Debug, Deserialize)]
pub struct ReplayQuery {
    pub from: i64,
    pub to: i64,
}

#[derive(Debug, Serialize)]
struct ReplayResponse {
    items: Vec<HistoryEntry>,
}

async fn replay(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    Query(query): Query<ReplayQuery>,
) -> Result<Json<ReplayResponse>, ApiError> {
    if query.from > query.to {
        return Err(ApiError::bad_request("from must not be after to"));
    }
    let items = state
        .history
        .replay(current.user.id, query.from, query.to)
        .map_err(invalid)?;
    Ok(Json(ReplayResponse { items }))
}

#[derive(Debug, Deserialize)]
pub struct RemoveRequest {
    pub event_ids: Vec<String>,
}

#[derive(Debug, Serialize)]
struct RemoveResponse {
    removed: usize,
}

async fn remove(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    Json(body): Json<RemoveRequest>,
) -> Result<Json<RemoveResponse>, ApiError> {
    let removed = state
        .history
        .remove(current.user.id, &body.event_ids)
        .map_err(invalid)?;
    Ok(Json(RemoveResponse { removed }))
}

fn invalid(error: localreel_kernel::error::KernelError) -> ApiError {
    match error {
        localreel_kernel::error::KernelError::InvalidInput(message) => {
            ApiError::bad_request(message)
        }
        other => ApiError::internal(other.to_string()),
    }
}
