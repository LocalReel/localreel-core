//! Works and discovery endpoints.
//!
//! The immersive package needs a stable sequence of works and the episode list of
//! one work. Both are answered here from the media domain; the phone never pulls
//! the whole library into memory to shuffle it.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::routing::get;
use axum::{Extension, Json, Router};
use serde::Deserialize;
use serde_json::json;

use localreel_media::{CurrentUser, DiscoveryQuery, Work};

use crate::error::ApiError;
use crate::state::AppState;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/works", get(list))
        .route("/api/v1/works/continue", get(continue_page))
        .route("/api/v1/works/discovery", get(discovery))
        .route("/api/v1/works/:work_id/episodes", get(episodes))
}

#[derive(Deserialize)]
struct ContinueQuery {
    grouped: Option<bool>,
    folder: Option<String>,
    cursor: Option<String>,
    limit: Option<i64>,
}

async fn continue_page(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    Query(query): Query<ContinueQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let before = query
        .cursor
        .as_deref()
        .map(|value| {
            value
                .split_once(':')
                .and_then(|(time, id)| Some((time.parse::<i64>().ok()?, id.parse::<i64>().ok()?)))
                .ok_or_else(|| ApiError::bad_request("invalid continuation cursor"))
        })
        .transpose()?;
    let (items, next) = state
        .works
        .continue_scoped(
            current.user.id,
            query.folder.as_deref(),
            before,
            query.limit.unwrap_or(12),
            query.grouped.unwrap_or(true),
        )
        .map_err(invalid)?;
    Ok(Json(
        json!({"items": items, "next_cursor": next.map(|(time,id)| format!("{time}:{id}")), "exhausted":next.is_none()}),
    ))
}

#[derive(Debug, Deserialize)]
pub struct WorksQuery {
    #[serde(default)]
    folder: Option<String>,
}

async fn list(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    Query(query): Query<WorksQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let items = state
        .works
        .list_works(current.user.id, query.folder.as_deref())
        .map_err(invalid)?;
    Ok(Json(json!({ "items": items, "total": items.len() })))
}

#[derive(Debug, Deserialize)]
pub struct DiscoveryParams {
    grouped: Option<bool>,
    shuffle: Option<bool>,
    #[serde(default)]
    seed: Option<u64>,
    #[serde(default)]
    offset: Option<i64>,
    #[serde(default)]
    limit: Option<i64>,
    #[serde(default)]
    folder: Option<String>,
}

/// A deterministic page of works.
///
/// `seed` names the session: the same seed and offset return the same page, and
/// the ordering is a permutation of every visible work rather than a shuffle of
/// the first two hundred. A client that reaches the end simply stops.
async fn discovery(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    Query(query): Query<DiscoveryParams>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let seed = query.seed.unwrap_or_else(|| {
        // No seed is a one-off browse, not a session: the person asked for a
        // page, not for an order they will page through.
        localreel_kernel::time::now_secs() as u64
    });
    let offset = query.offset.unwrap_or(0).max(0);
    let limit = query.limit.unwrap_or(12).clamp(1, 60);
    let (items, more) = state
        .works
        .discover(
            DiscoveryQuery {
                user_id: current.user.id,
                seed,
                offset,
                limit,
                folder: query.folder,
            },
            query.grouped.unwrap_or(true),
            query.shuffle.unwrap_or(true),
        )
        .map_err(invalid)?;
    Ok(Json(json!({
        "seed": seed,
        "offset": offset,
        "items": items,
        "next_cursor": if more { Some(offset + items.len() as i64) } else { None },
        "exhausted": !more,
    })))
}

async fn episodes(
    State(state): State<Arc<AppState>>,
    Extension(_current): Extension<CurrentUser>,
    Path(work_id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if work_id.len() > 512 {
        return Err(ApiError::bad_request("work id is too long"));
    }
    let items = state.works.episodes(&work_id).map_err(invalid)?;
    if items.is_empty() {
        return Err(ApiError::not_found(format!("work {work_id}")));
    }
    let count = items.len();
    Ok(Json(
        json!({ "work_id": work_id, "items": items, "count": count }),
    ))
}

fn invalid(error: localreel_kernel::error::KernelError) -> ApiError {
    match error {
        localreel_kernel::error::KernelError::InvalidInput(message) => {
            ApiError::bad_request(message)
        }
        other => ApiError::internal(other.to_string()),
    }
}

/// The shape one discovery item carries to the phone.
pub fn summary(work: &Work) -> serde_json::Value {
    json!({
        "work_id": work.work_id,
        "media_id": work.media_id,
        "title": work.title,
        "filename": work.filename,
        "series_title": work.series_title,
        "series_id": work.series_id,
        "episode": work.episode,
        "episode_count": work.episode_count,
        "thumbnail_path": work.thumbnail_path,
        "duration": work.duration,
        "width": work.width,
        "height": work.height,
        "position": work.position,
        "finished": work.finished,
    })
}
