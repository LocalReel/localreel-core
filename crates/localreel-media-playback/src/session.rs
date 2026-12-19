//! Pure, clock-injected playback session lifecycle.
//!
//! A session is opened for a media item, survives repeated touches, can own at
//! most one current processing job (and the target/strategy that produced it),
//! and is removed exactly once by an explicit `close` or by idle expiry. The
//! manager owns no jobs or permits itself: expiry/close return what was removed
//! so the compatibility gate can cancel the job and release its resources.

use std::collections::HashMap;

/// Snapshot of a live playback session. `opened_at_ms` and `last_activity_ms`
/// are on the caller's monotonic millisecond clock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaybackSession {
    pub media_id: i64,
    pub kind: String,
    pub job_id: Option<String>,
    /// Negotiated processing target for this session, when it has one.
    pub target: Option<String>,
    /// Strategy/provider version that selected the session mode, when known.
    pub strategy_version: Option<String>,
    pub opened_at_ms: u64,
    pub last_activity_ms: u64,
}

/// The job that was displaced when a new job attached to a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplacedJob {
    pub kind: String,
    pub job_id: String,
}

/// Pure session state machine; callers wrap it in a Mutex and supply `now_ms`.
#[derive(Debug, Clone)]
pub struct PlaybackSessionManager {
    idle_timeout_ms: u64,
    sessions: HashMap<i64, PlaybackSession>,
}

impl PlaybackSessionManager {
    pub fn new(idle_timeout_ms: u64) -> Self {
        Self {
            idle_timeout_ms,
            sessions: HashMap::new(),
        }
    }

    pub fn idle_timeout_ms(&self) -> u64 {
        self.idle_timeout_ms
    }

    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    pub fn get(&self, media_id: i64) -> Option<&PlaybackSession> {
        self.sessions.get(&media_id)
    }

    /// Snapshot ordered by media id for deterministic health and tests.
    pub fn sessions(&self) -> Vec<PlaybackSession> {
        let mut sessions: Vec<PlaybackSession> = self.sessions.values().cloned().collect();
        sessions.sort_by_key(|session| session.media_id);
        sessions
    }

    /// Open a session, or refresh the existing one without clearing its job.
    pub fn open(&mut self, media_id: i64, now_ms: u64) -> &PlaybackSession {
        self.open_mut(media_id, now_ms)
    }

    fn open_mut(&mut self, media_id: i64, now_ms: u64) -> &mut PlaybackSession {
        let session = self
            .sessions
            .entry(media_id)
            .or_insert_with(|| PlaybackSession {
                media_id,
                kind: "playback".to_string(),
                job_id: None,
                target: None,
                strategy_version: None,
                opened_at_ms: now_ms,
                last_activity_ms: now_ms,
            });
        session.last_activity_ms = session.last_activity_ms.max(now_ms);
        session
    }

    /// Record playback activity for an item. Alias of [`Self::open`].
    pub fn touch(&mut self, media_id: i64, now_ms: u64) {
        self.open_mut(media_id, now_ms);
    }

    /// Attach a job to the session (creating it if absent), refreshing activity.
    /// Replacing a different job returns that displaced job; reattaching the same
    /// job is a refresh and returns `None`.
    pub fn attach_job(
        &mut self,
        media_id: i64,
        kind: &str,
        job_id: &str,
        now_ms: u64,
    ) -> Option<DisplacedJob> {
        self.attach_job_with(media_id, kind, job_id, None, None, now_ms)
    }

    /// Target-aware attach used by newer callers/harness. The old simple
    /// `attach_job` preserves any target/version already recorded for the
    /// session instead of clearing it.
    pub fn attach_job_with(
        &mut self,
        media_id: i64,
        kind: &str,
        job_id: &str,
        target: Option<&str>,
        strategy_version: Option<&str>,
        now_ms: u64,
    ) -> Option<DisplacedJob> {
        let session = self.open_mut(media_id, now_ms);
        let previous = session.job_id.as_deref().and_then(|previous| {
            if previous == job_id {
                None
            } else {
                Some(DisplacedJob {
                    kind: session.kind.clone(),
                    job_id: previous.to_string(),
                })
            }
        });
        session.kind = kind.to_string();
        session.job_id = Some(job_id.to_string());
        if let Some(target) = target {
            session.target = Some(target.to_string());
        }
        if let Some(version) = strategy_version {
            session.strategy_version = Some(version.to_string());
        }
        session.last_activity_ms = now_ms;
        previous
    }

    /// Close a session. Idempotent: the second close returns `None`.
    pub fn close(&mut self, media_id: i64) -> Option<PlaybackSession> {
        self.sessions.remove(&media_id)
    }

    /// Remove every session whose last activity is at least the idle timeout
    /// old, in ascending media-id order so cancellation order is deterministic.
    pub fn expire_idle(&mut self, now_ms: u64) -> Vec<PlaybackSession> {
        let mut expired: Vec<i64> = self
            .sessions
            .values()
            .filter(|session| {
                now_ms.saturating_sub(session.last_activity_ms) >= self.idle_timeout_ms
            })
            .map(|session| session.media_id)
            .collect();
        expired.sort_unstable();
        expired
            .into_iter()
            .filter_map(|media_id| self.sessions.remove(&media_id))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn touch_reuses_one_session_and_keeps_its_job() {
        let mut manager = PlaybackSessionManager::new(1_000);
        let opened = manager.open(7, 100).clone();
        assert_eq!(opened.opened_at_ms, 100);
        assert_eq!(opened.kind, "playback");
        assert_eq!(opened.job_id, None);

        assert_eq!(
            manager.attach_job(7, "transcode", "job-1", 200),
            None,
            "first job attaches without displacing anything"
        );
        manager.touch(7, 900);
        let session = manager.get(7).unwrap();
        assert_eq!(
            session.opened_at_ms, 100,
            "touch does not restart the session"
        );
        assert_eq!(session.last_activity_ms, 900);
        assert_eq!(session.job_id.as_deref(), Some("job-1"));
        assert_eq!(session.kind, "transcode");
        assert_eq!(manager.session_count(), 1);
    }

    #[test]
    fn replacing_a_job_reports_the_displaced_job_once() {
        let mut manager = PlaybackSessionManager::new(1_000);
        manager.attach_job(3, "transcode", "job-a", 10);
        assert_eq!(manager.attach_job(3, "transcode", "job-a", 20), None);
        assert_eq!(
            manager.attach_job(3, "hls_package", "job-b", 30),
            Some(DisplacedJob {
                kind: "transcode".to_string(),
                job_id: "job-a".to_string(),
            })
        );
        assert_eq!(manager.get(3).unwrap().job_id.as_deref(), Some("job-b"));
        assert_eq!(manager.get(3).unwrap().kind, "hls_package");
    }

    #[test]
    fn target_and_strategy_version_survive_plain_job_attach() {
        let mut manager = PlaybackSessionManager::new(1_000);
        manager.attach_job_with(
            11,
            "transcode",
            "job-1",
            Some("mp4:h264:aac"),
            Some("1.0.0"),
            100,
        );
        manager.attach_job(11, "transcode", "job-2", 150);
        let session = manager.get(11).unwrap();
        assert_eq!(session.target.as_deref(), Some("mp4:h264:aac"));
        assert_eq!(session.strategy_version.as_deref(), Some("1.0.0"));
        assert_eq!(session.job_id.as_deref(), Some("job-2"));
    }

    #[test]
    fn close_is_idempotent_and_a_later_open_is_fresh() {
        let mut manager = PlaybackSessionManager::new(1_000);
        manager.attach_job(4, "transcode", "job-4", 10);
        let closed = manager.close(4).unwrap();
        assert_eq!(closed.job_id.as_deref(), Some("job-4"));
        assert_eq!(manager.close(4), None);
        assert!(manager.is_empty());

        let reopened = manager.open(4, 500).clone();
        assert_eq!(reopened.opened_at_ms, 500);
        assert_eq!(reopened.job_id, None);
        assert_eq!(reopened.kind, "playback");
    }

    #[test]
    fn idle_expiry_is_boundary_exact_sorted_and_single_shot() {
        let mut manager = PlaybackSessionManager::new(100);
        manager.attach_job(9, "transcode", "job-9", 10);
        manager.touch(2, 10);
        manager.touch(5, 50);

        assert!(manager.expire_idle(109).is_empty(), "99 ms is still live");

        let expired = manager.expire_idle(110);
        assert_eq!(
            expired
                .iter()
                .map(|session| session.media_id)
                .collect::<Vec<_>>(),
            vec![2, 9],
            "the 100 ms boundary expires both older sessions in media-id order"
        );
        assert_eq!(expired[1].job_id.as_deref(), Some("job-9"));
        assert_eq!(manager.session_count(), 1, "the 60 ms fresh session stays");

        assert!(manager.expire_idle(149).is_empty());
        let expired = manager.expire_idle(150);
        assert_eq!(
            expired
                .iter()
                .map(|session| session.media_id)
                .collect::<Vec<_>>(),
            vec![5]
        );
        assert!(manager.is_empty());
        assert!(manager.expire_idle(10_000).is_empty());
    }
}
