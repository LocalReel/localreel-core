//! Share-link data owner (`media_share`, T19).
//!
//! The owner stores and resolves share tokens and enforces creator/admin
//! revocation. Media existence and media reads stay with the media library:
//! `create_share_checked` takes the caller's already-checked media id.

use localreel_business_contract::BusinessEndpoint;
use localreel_kernel::db::Database;
use localreel_kernel::error::{KernelError, Result};
use localreel_kernel::time::now_secs;
use rusqlite::{params, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Share {
    pub token: String,
    pub media_id: i64,
    pub created_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<i64>,
    pub allow_download: bool,
}

impl Share {
    pub fn is_active(&self, now: i64) -> bool {
        self.revoked_at.is_none() && self.expires_at.is_none_or(|at| at > now)
    }
}

pub fn new_token() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

fn row_to_share(row: &Row<'_>) -> rusqlite::Result<Share> {
    Ok(Share {
        token: row.get(0)?,
        media_id: row.get(1)?,
        created_at: row.get(2)?,
        expires_at: row.get(3)?,
        revoked_at: row.get(4)?,
        allow_download: row.get::<_, i64>(5)? != 0,
    })
}

const COLUMNS: &str = "token, media_id, created_at, expires_at, revoked_at, allow_download";

#[derive(Clone)]
pub struct ShareService {
    db: Database,
    remote: Option<BusinessEndpoint>,
}

impl ShareService {
    pub fn new(db: Database) -> Self {
        Self { db, remote: None }
    }

    /// Share-link calls go through an installed share plugin.
    pub fn with_remote(db: Database, endpoint: BusinessEndpoint) -> Self {
        Self {
            db,
            remote: Some(endpoint),
        }
    }

    /// Create a link for one item; the caller checks media existence through
    /// the library's public read API before calling this owner.
    pub fn create_share(
        &self,
        media_id: i64,
        created_by: Option<i64>,
        ttl_secs: Option<i64>,
        allow_download: bool,
    ) -> Result<Share> {
        if let Some(remote) = &self.remote {
            return remote.call_typed(
                "share.create_share",
                json!([media_id, created_by, ttl_secs, allow_download]),
            );
        }
        let now = now_secs();
        let expires_at = match ttl_secs {
            Some(seconds) if seconds > 0 => Some(
                now.checked_add(seconds)
                    .ok_or_else(|| KernelError::InvalidInput("expiry is too large".into()))?,
            ),
            Some(_) => {
                return Err(KernelError::InvalidInput(
                    "the expiry must be positive".into(),
                ))
            }
            None => None,
        };
        let token = new_token();
        self.db.with_write(|connection| {
            connection.execute(
                "INSERT INTO media_share (media_id, token, created_by, created_at, expires_at, allow_download)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![media_id, token, created_by, now, expires_at, allow_download as i64],
            )?;
            Ok(())
        })?;
        Ok(Share {
            token,
            media_id,
            created_at: now,
            expires_at,
            revoked_at: None,
            allow_download,
        })
    }

    pub fn list_shares(&self, media_id: i64) -> Result<Vec<Share>> {
        if let Some(remote) = &self.remote {
            return remote.call_typed("share.list_shares", json!([media_id]));
        }
        self.db.with_read(|connection| {
            let mut statement = connection.prepare(&format!(
                "SELECT {COLUMNS} FROM media_share WHERE media_id = ?1 ORDER BY id DESC"
            ))?;
            let shares = statement
                .query_map([media_id], row_to_share)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(shares)
        })
    }

    pub fn list_shares_for_user(
        &self,
        media_id: i64,
        user_id: i64,
        admin: bool,
    ) -> Result<Vec<Share>> {
        if let Some(remote) = &self.remote {
            return remote.call_typed(
                "share.list_shares_for_user",
                json!([media_id, user_id, admin]),
            );
        }
        self.db.with_read(|connection| {
            let mut statement = connection.prepare(&format!(
                "SELECT {COLUMNS} FROM media_share WHERE media_id = ?1 AND (?3 OR created_by = ?2) ORDER BY id DESC"
            ))?;
            let shares = statement
                .query_map(params![media_id, user_id, admin], row_to_share)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(shares)
        })
    }

    pub fn revoke_share_for_user(&self, token: &str, user_id: i64, admin: bool) -> Result<bool> {
        if let Some(remote) = &self.remote {
            return remote.call_typed(
                "share.revoke_share_for_user",
                json!([token, user_id, admin]),
            );
        }
        self.db.with_write(|connection| {
            Ok(connection.execute(
                "UPDATE media_share SET revoked_at = ?2 WHERE token = ?1 AND revoked_at IS NULL AND (?4 OR created_by = ?3)",
                params![token, now_secs(), user_id, admin],
            )? > 0)
        })
    }

    pub fn share_by_token(&self, token: &str) -> Result<Option<Share>> {
        if let Some(remote) = &self.remote {
            return remote.call_typed("share.share_by_token", json!([token]));
        }
        self.db.with_read(|connection| {
            Ok(connection
                .query_row(
                    &format!("SELECT {COLUMNS} FROM media_share WHERE token = ?1"),
                    [token],
                    row_to_share,
                )
                .optional()?)
        })
    }

    pub fn revoke_share(&self, token: &str) -> Result<bool> {
        if let Some(remote) = &self.remote {
            return remote.call_typed("share.revoke_share", json!([token]));
        }
        let now = now_secs();
        self.db.with_write(|connection| {
            let changed = connection.execute(
                "UPDATE media_share SET revoked_at = ?2 WHERE token = ?1 AND revoked_at IS NULL",
                params![token, now],
            )?;
            Ok(changed > 0)
        })
    }
}
