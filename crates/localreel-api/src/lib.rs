//! LocalReel HTTP API (`/api/v1`) plus the SSE event stream.
//!
//! The API is a thin adapter over `localreel-media`: it parses/validates
//! requests, calls the domain service, and maps errors to a stable JSON
//! envelope. No SQL, no ffmpeg and no domain policy live here.

pub mod audit_guard;
pub mod auth;
pub mod capabilities;
pub mod error;
pub mod extensions;
pub mod guard;
pub mod history_api;
pub mod html;
#[allow(dead_code)]
pub mod pairing;
pub mod rate;
pub mod routes;
pub mod shares;
pub mod state;
pub mod update;
pub mod update_runtime;
pub mod web;
pub mod works_api;

pub use routes::router;
pub use state::AppState;
