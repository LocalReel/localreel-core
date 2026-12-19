//! Read-only join into `media_state` (owner: `account.state`, T19).
//!
//! 18b's library is allowed to **read** `media_state` for the read models
//! (library page, series grouping, feed, works) but never writes it. Every
//! `media_state` reference in the library's production SQL goes through this
//! module, so the T19 owner can change the table behind one adapter and the
//! static write audit has a single place to whitelist.
//!
//! Frozen read contract: `account.state` / `localreel.media-state` / 1, reading
//! columns `media_id, user_id, liked, favorite, position, duration, updated_at`.
//! T19 may move the account state out of `media_state` only with a read adapter
//! here or by keeping these columns in place.

use localreel_media_contract::contracts::{DataContract, ACCOUNT_STATE_READ_CONTRACT};

/// Logical owner of `media_state` (T19).
pub const STATE_READ_OWNER: &str = "account.state";
/// Format of the read contract.
pub const STATE_READ_FORMAT: &str = "localreel.media-state";
/// Version of the read contract.
pub const STATE_READ_VERSION: u32 = 1;
/// The complete read contract triple.
pub const STATE_READ_CONTRACT: DataContract = ACCOUNT_STATE_READ_CONTRACT;
/// Every column the library reads from `media_state`.
pub const STATE_READ_COLUMNS: &[&str] = &[
    "media_id",
    "user_id",
    "liked",
    "favorite",
    "position",
    "duration",
    "updated_at",
];

/// The one `LEFT JOIN media_state` fragment used by the read models.
///
/// `alias` is the table alias (`s` in the legacy queries) and `user_param` is
/// the positional placeholder carrying the account id (`?` or `?1`). All other
/// `media_state` columns are selected from `s.<column>`.
pub fn state_left_join(alias: &str, user_param: &str) -> String {
    format!(
        "LEFT JOIN media_state {alias} ON {alias}.media_id = m.id AND {alias}.user_id = {user_param}"
    )
}

/// The projected state columns for one account, in the order the legacy
/// read-model rows read them.
pub fn state_projection(alias: &str) -> String {
    let columns: Vec<String> = STATE_READ_COLUMNS
        .iter()
        .map(|column| format!("{alias}.{column}"))
        .collect();
    columns.join(", ")
}
