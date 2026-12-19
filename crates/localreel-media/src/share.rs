//! Compatibility path for the T19 share owner (`localreel-share`).
//!
//! Share-link SQL lives in the independent `localreel-share` crate. The legacy
//! `MediaService` methods keep their signatures and still check media existence
//! through the library before creating a link.

pub use localreel_share::{new_token, Share, ShareService};

use crate::service::MediaService;
use localreel_kernel::error::Result;

impl MediaService {
    pub fn create_share(
        &self,
        media_id: i64,
        created_by: Option<i64>,
        ttl_secs: Option<i64>,
        allow_download: bool,
    ) -> Result<Share> {
        if self.get_media(media_id)?.is_none() {
            return Err(localreel_kernel::error::KernelError::InvalidInput(format!(
                "media {media_id} does not exist"
            )));
        }
        self.share_owner()
            .create_share(media_id, created_by, ttl_secs, allow_download)
    }

    pub fn list_shares(&self, media_id: i64) -> Result<Vec<Share>> {
        self.share_owner().list_shares(media_id)
    }

    pub fn list_shares_for_user(
        &self,
        media_id: i64,
        user_id: i64,
        admin: bool,
    ) -> Result<Vec<Share>> {
        self.share_owner()
            .list_shares_for_user(media_id, user_id, admin)
    }

    pub fn revoke_share_for_user(&self, token: &str, user_id: i64, admin: bool) -> Result<bool> {
        self.share_owner()
            .revoke_share_for_user(token, user_id, admin)
    }

    pub fn share_by_token(&self, token: &str) -> Result<Option<Share>> {
        self.share_owner().share_by_token(token)
    }

    pub fn revoke_share(&self, token: &str) -> Result<bool> {
        self.share_owner().revoke_share(token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use localreel_kernel::db::Database;
    use localreel_kernel::migrations;
    use localreel_kernel::time::now_secs;

    fn setup() -> (tempfile::TempDir, MediaService, i64) {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path().join("share.db").to_str().unwrap(), 1).unwrap();
        migrations::apply(&db, "kernel", localreel_kernel::jobs::migrations()).unwrap();
        migrations::apply(&db, "media", crate::migrations::list()).unwrap();
        let media_id = db
            .with_write(|connection| {
                connection.execute(
                    "INSERT INTO sources (uri, created_at, updated_at) VALUES ('file:///tmp', 0, 0)",
                    [],
                )?;
                let source_id = connection.last_insert_rowid();
                connection.execute(
                    "INSERT INTO media (uid, source_id, uri, canonical_path, filename, created_at, updated_at)
                     VALUES ('test-uid', ?1, 'file:///tmp/a.mp4', '/tmp/a.mp4', 'a.mp4', 0, 0)",
                    [source_id],
                )?;
                Ok(connection.last_insert_rowid())
            })
            .unwrap();
        (dir, MediaService::new(db), media_id)
    }

    #[test]
    fn creates_and_resolves_a_token() {
        let (_dir, service, media_id) = setup();
        let share = service
            .create_share(media_id, Some(1), None, false)
            .unwrap();
        assert_eq!(share.token.len(), 32);
        assert!(share.is_active(now_secs()));
        let found = service.share_by_token(&share.token).unwrap().unwrap();
        assert_eq!(found, share);
        assert_eq!(service.list_shares(media_id).unwrap().len(), 1);
    }

    #[test]
    fn share_management_requires_creator_or_admin() {
        let (_dir, service, media_id) = setup();
        let share = service
            .create_share(media_id, Some(1), None, false)
            .unwrap();
        assert!(service
            .list_shares_for_user(media_id, 2, false)
            .unwrap()
            .is_empty());
        assert!(!service
            .revoke_share_for_user(&share.token, 2, false)
            .unwrap());
        assert_eq!(
            service
                .list_shares_for_user(media_id, 1, false)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            service
                .list_shares_for_user(media_id, 2, true)
                .unwrap()
                .len(),
            1
        );
        assert!(service
            .revoke_share_for_user(&share.token, 2, true)
            .unwrap());
        assert!(service
            .create_share(media_id, None, Some(i64::MAX), false)
            .is_err());
    }

    #[test]
    fn tokens_do_not_repeat() {
        let (_dir, service, media_id) = setup();
        let first = service.create_share(media_id, None, None, false).unwrap();
        let second = service.create_share(media_id, None, None, false).unwrap();
        assert_ne!(first.token, second.token);
        assert_eq!(service.list_shares(media_id).unwrap().len(), 2);
    }

    #[test]
    fn revoked_and_expired_links_are_inactive() {
        let (_dir, service, media_id) = setup();
        let share = service
            .create_share(media_id, None, Some(1), false)
            .unwrap();
        assert!(share.is_active(now_secs()));
        assert!(!share.is_active(now_secs() + 5));

        assert!(service.revoke_share(&share.token).unwrap());
        let revoked = service.share_by_token(&share.token).unwrap().unwrap();
        assert!(!revoked.is_active(now_secs()));
        // Revoking twice reports that nothing changed.
        assert!(!service.revoke_share(&share.token).unwrap());
    }

    #[test]
    fn refuses_a_media_item_that_does_not_exist() {
        let (_dir, service, _media_id) = setup();
        let error = service.create_share(9999, None, None, false).unwrap_err();
        assert!(error.to_string().contains("does not exist"));
    }

    #[test]
    fn refuses_a_non_positive_expiry() {
        let (_dir, service, media_id) = setup();
        assert!(service
            .create_share(media_id, None, Some(0), false)
            .is_err());
        assert!(service
            .create_share(media_id, None, Some(-5), false)
            .is_err());
    }
}
