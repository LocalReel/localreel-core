//! First-party T19 business service plugin.
//!
//! Runs as an ordinary HTTP `.lrplug` sidecar (`kind: "service"`). The host
//! passes the SQLite file through `[plugins.config] db_path`; this process is
//! the only writer for users/sessions/devices, media_state, watch history and
//! share links while it is active. The host keeps reading media/library data
//! and reaches the owner through the public JSON RPC envelope.

use std::io::Write;
use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use localreel_account::{AccountService, Role, UserPatch};
use localreel_business_contract::{
    error_response, ok_response, RpcRequest, RpcResponse, BUSINESS_CAPABILITY_VERSION,
    BUSINESS_RPC_PATH,
};
use localreel_history::{HistoryQuery, HistoryService, RecordInput};
use localreel_kernel::db::Database;
use localreel_kernel::error::{KernelError, Result};
use localreel_media_contract::v1::MediaState;
use localreel_share::ShareService;
use localreel_user_state::UserStateStore;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

struct Business {
    accounts: AccountService,
    history: HistoryService,
    states: UserStateStore,
    shares: ShareService,
    token: String,
    /// Held for the process lifetime; offline CLI import/restore checks this
    /// lease and refuses to become a second writer while the plugin is active.
    _owner_lock: std::fs::File,
}

fn decode<T: DeserializeOwned>(params: Value) -> Result<T> {
    serde_json::from_value(params).map_err(|error| KernelError::InvalidInput(error.to_string()))
}

async fn call(
    State(state): State<Arc<Business>>,
    headers: HeaderMap,
    Json(request): Json<RpcRequest>,
) -> Json<RpcResponse> {
    let presented = headers
        .get("x-localreel-token")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if presented != state.token {
        return Json(error_response(&KernelError::PermissionDenied(
            "invalid business plugin token".to_string(),
        )));
    }
    if request.version != BUSINESS_CAPABILITY_VERSION {
        return Json(error_response(&KernelError::InvalidInput(format!(
            "unsupported business protocol version {:?}",
            request.version
        ))));
    }
    Json(match dispatch(&state, &request.method, request.params) {
        Ok(result) => ok_response(result),
        Err(error) => error_response(&error),
    })
}

fn dispatch(state: &Business, method: &str, params: Value) -> Result<Value> {
    match method {
        "account.setup_required" => Ok(json!(state.accounts.setup_required()?)),
        "account.setup_owner" => {
            let (username, password): (String, String) = decode(params)?;
            Ok(json!(state.accounts.setup_owner(&username, &password)?))
        }
        "account.authenticate" => {
            let (username, password): (String, String) = decode(params)?;
            Ok(json!(state.accounts.authenticate(&username, &password)?))
        }
        "account.create_session" => {
            let (user_id,): (i64,) = decode(params)?;
            Ok(json!(state.accounts.create_session(user_id)?))
        }
        "account.session" => {
            let (token,): (String,) = decode(params)?;
            Ok(json!(state.accounts.session(&token)?))
        }
        "account.end_session" => {
            let (token,): (String,) = decode(params)?;
            Ok(json!(state.accounts.end_session(&token)?))
        }
        "account.create_session_with_agent" => {
            let (user_id, agent): (i64, Option<String>) = decode(params)?;
            Ok(json!(state
                .accounts
                .create_session_with_agent(user_id, agent.as_deref())?))
        }
        "account.list_sessions" => Ok(json!(state.accounts.list_sessions()?)),
        "account.revoke_session" => {
            let (public_id,): (String,) = decode(params)?;
            Ok(json!(state.accounts.revoke_session(&public_id)?))
        }
        "account.purge_expired_sessions" => Ok(json!(state.accounts.purge_expired_sessions()?)),
        "account.create_device" => {
            let (user_id, name, agent): (i64, String, Option<String>) = decode(params)?;
            Ok(json!(state.accounts.create_device(
                user_id,
                &name,
                agent.as_deref()
            )?))
        }
        "account.device" => {
            let (token,): (String,) = decode(params)?;
            Ok(json!(state.accounts.device(&token)?))
        }
        "account.list_devices" => Ok(json!(state.accounts.list_devices()?)),
        "account.revoke_device" => {
            let (public_id,): (String,) = decode(params)?;
            Ok(json!(state.accounts.revoke_device(&public_id)?))
        }
        "account.revoke_device_by_token" => {
            let (token,): (String,) = decode(params)?;
            Ok(json!(state.accounts.revoke_device_by_token(&token)?))
        }
        "account.purge_expired_devices" => Ok(json!(state.accounts.purge_expired_devices()?)),
        "account.list_users" => Ok(json!(state.accounts.list_users()?)),
        "account.user_count" => Ok(json!(state.accounts.user_count()?)),
        "account.get_user" => {
            let (id,): (i64,) = decode(params)?;
            Ok(json!(state.accounts.get_user(id)?))
        }
        "account.create_user" => {
            let (username, password, role): (String, String, Role) = decode(params)?;
            Ok(json!(state
                .accounts
                .create_user(&username, &password, role)?))
        }
        "account.create_user_without_password" => {
            let (username, role): (String, Role) = decode(params)?;
            Ok(json!(state
                .accounts
                .create_user_without_password(&username, role)?))
        }
        "account.update_user" => {
            let (id, patch): (i64, UserPatch) = decode(params)?;
            Ok(json!(state.accounts.update_user(id, patch)?))
        }
        "account.delete_user" => {
            let (id,): (i64,) = decode(params)?;
            Ok(json!(state.accounts.delete_user(id)?))
        }
        "history.record" => {
            let (user_id, input): (i64, RecordInput) = decode(params)?;
            Ok(json!(state.history.record(user_id, input)?))
        }
        "history.list" => {
            let (query,): (HistoryQuery,) = decode(params)?;
            Ok(json!(state.history.list(query)?))
        }
        "history.replay" => {
            let (user_id, from, to): (i64, i64, i64) = decode(params)?;
            Ok(json!(state.history.replay(user_id, from, to)?))
        }
        "history.remove" => {
            let (user_id, event_ids): (i64, Vec<String>) = decode(params)?;
            Ok(json!(state.history.remove(user_id, &event_ids)?))
        }
        "history.count" => {
            let (user_id,): (i64,) = decode(params)?;
            Ok(json!(state.history.count(user_id)?))
        }
        "user_state.get_state" => {
            let (user_id, media_id): (i64, i64) = decode(params)?;
            Ok(json!(state.states.get_state(user_id, media_id)?))
        }
        "user_state.save_state" => {
            let (value,): (MediaState,) = decode(params)?;
            Ok(json!(state.states.save_state(&value)?))
        }
        "user_state.patch_state" => {
            let (user_id, media_id, liked, favorite, position, duration): (
                i64,
                i64,
                Option<bool>,
                Option<bool>,
                Option<f64>,
                Option<f64>,
            ) = decode(params)?;
            Ok(json!(state.states.patch_state(
                user_id, media_id, liked, favorite, position, duration,
            )?))
        }
        "user_state.count_for_source" => {
            let (source_id,): (i64,) = decode(params)?;
            Ok(json!(state.states.count_for_source(source_id)?))
        }
        "user_state.delete_for_source" => {
            let (source_id,): (i64,) = decode(params)?;
            Ok(json!(state.states.delete_for_source(source_id)?))
        }
        "share.create_share" => {
            let (media_id, created_by, ttl_secs, allow_download): (
                i64,
                Option<i64>,
                Option<i64>,
                bool,
            ) = decode(params)?;
            Ok(json!(state.shares.create_share(
                media_id,
                created_by,
                ttl_secs,
                allow_download
            )?))
        }
        "share.list_shares" => {
            let (media_id,): (i64,) = decode(params)?;
            Ok(json!(state.shares.list_shares(media_id)?))
        }
        "share.list_shares_for_user" => {
            let (media_id, user_id, admin): (i64, i64, bool) = decode(params)?;
            Ok(json!(state
                .shares
                .list_shares_for_user(media_id, user_id, admin)?))
        }
        "share.revoke_share_for_user" => {
            let (token, user_id, admin): (String, i64, bool) = decode(params)?;
            Ok(json!(state
                .shares
                .revoke_share_for_user(&token, user_id, admin)?))
        }
        "share.share_by_token" => {
            let (token,): (String,) = decode(params)?;
            Ok(json!(state.shares.share_by_token(&token)?))
        }
        "share.revoke_share" => {
            let (token,): (String,) = decode(params)?;
            Ok(json!(state.shares.revoke_share(&token)?))
        }
        other => Err(KernelError::NotFound(format!(
            "unknown business method {other}"
        ))),
    }
}

#[tokio::main]
async fn main() {
    let raw = std::env::var("LOCALREEL_PLUGIN_CONFIG").unwrap_or_else(|_| "{}".to_string());
    let config: Value = serde_json::from_str(&raw).expect("plugin config must be JSON");
    let db_path = config
        .get("db_path")
        .and_then(Value::as_str)
        .expect("business plugin requires [plugins.config] db_path");
    // Acquire the owner lease before opening SQLite (Database::open may run
    // pragmas). The importer holds the same OS-exclusive lock for its whole
    // transaction, so startup retries/fails instead of overlapping with it.
    let canonical_db = std::fs::canonicalize(db_path).unwrap_or_else(|_| db_path.into());
    let lock_path = format!("{}.business-owner.lock", canonical_db.display());
    let owner_lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .expect("cannot open the business owner lease");
    assert!(
        fs4::fs_std::FileExt::try_lock_exclusive(&owner_lock)
            .expect("cannot acquire the business owner lease"),
        "another business service owner is already active for this database"
    );
    let db = Database::open(db_path, 1).expect("cannot open the business database");
    let token = std::env::var("LOCALREEL_PLUGIN_TOKEN").expect("plugin token is missing");
    let business = Arc::new(Business {
        accounts: AccountService::new(db.clone()),
        history: HistoryService::new(db.clone()),
        states: UserStateStore::new(db.clone()),
        shares: ShareService::new(db),
        token,
        _owner_lock: owner_lock,
    });
    let app = Router::new()
        .route("/v1/health", get(|| async { StatusCode::OK }))
        .route(BUSINESS_RPC_PATH, post(call))
        .with_state(business);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("cannot bind business plugin");
    let port = listener.local_addr().expect("listener address").port();
    println!("{{\"ready\":true,\"port\":{port}}}");
    let _ = std::io::stdout().flush();
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .expect("business plugin server failed");
}
