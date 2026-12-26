//! Running web player sessions: one per open player, capped by `web_player.max_streams`.

use super::{PlayerSegments, TranscodeGate};
use crate::api::endpoints::me_recording_playback::RecordedTitle;
use shared::model::{Claims, PlaylistItemType};
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::time::Instant;

/// How often the page reports that it is still open.
pub const PLAYER_HEARTBEAT_SECS: u32 = 20;
/// A browser throttles timers of a hidden tab to one per minute, so the page may miss a few beats.
pub const PLAYER_SESSION_TTL: Duration = Duration::from_secs(150);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayerSession {
    pub username: String,
    /// The administrator who plays an entry of the target. All of them share the internal user, which stands in no
    /// configuration. Empty without web authentication.
    pub admin: Option<String>,
    /// The sign-in that started it. The media route has no token, so it asks whether this one still counts. Empty
    /// without web authentication.
    pub claims: Option<Arc<Claims>>,
    pub target_id: u16,
    pub title: PlayerTitle,
}

impl PlayerSession {
    fn belongs_to(&self, username: &str, admin: Option<&str>) -> bool {
        self.username == username && self.admin.as_deref() == admin
    }
}

/// What a session plays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlayerTitle {
    Playlist(PlayerItem),
    Recording(Arc<RecordedTitle>),
}

/// An entry of the playlist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayerItem {
    pub virtual_id: u32,
    pub item_type: PlaylistItemType,
    /// Extension the title is requested with, without the dot.
    pub extension: String,
    pub archive: Option<PlayerArchive>,
}

/// A past programme of a channel: its minutes and start as they stand in the address of an archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayerArchive {
    /// Start on the clock of the guide, as other players of the user write it.
    pub path: String,
    pub utc_path: String,
}

struct Entry {
    session: PlayerSession,
    last_seen: Instant,
    /// Set when this server makes the HLS of the title. Goes with the session.
    segments: Option<EndsWithSession>,
}

/// Ends the reader with the session, whoever still holds the segments.
struct EndsWithSession(Arc<PlayerSegments>);

impl Drop for EndsWithSession {
    fn drop(&mut self) { self.0.end(); }
}

/// Every place is taken.
#[derive(Debug, PartialEq, Eq)]
pub struct PlayerPlacesTaken;

#[derive(Default)]
pub struct PlayerSessions {
    entries: Mutex<HashMap<String, Entry>>,
    /// Connections the server holds for a session. They may outlive it until the source let go of them.
    connections: Mutex<HashMap<SocketAddr, String>>,
    /// Counts the running sound conversions of all sessions.
    pub conversions: Arc<TranscodeGate>,
}

impl PlayerSessions {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Entry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn connections(&self) -> MutexGuard<'_, HashMap<SocketAddr, String>> {
        self.connections.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn connection_opened(&self, addr: SocketAddr, id: &str) { self.connections().insert(addr, id.to_string()); }

    pub fn connection_closed(&self, addr: &SocketAddr) { self.connections().remove(addr); }

    pub fn is_connected(&self, id: &str) -> bool { self.connections().values().any(|session| session == id) }

    /// Takes a place for `session` and returns its id. `replaces` gives its place back in the same step when it
    /// belongs to the same user, so changing the title never fails on a full server.
    pub fn start(
        &self,
        session: PlayerSession,
        replaces: Option<&str>,
        max: usize,
    ) -> Result<String, PlayerPlacesTaken> {
        let now = Instant::now();
        let mut entries = self.lock();
        let previous = replaces.filter(|id| {
            let previous = entries.get(*id).map(|entry| &entry.session);
            previous.is_some_and(|previous| previous.belongs_to(&session.username, session.admin.as_deref()))
        });
        let running =
            entries.iter().filter(|(id, entry)| Some(id.as_str()) != previous && !entry.is_stale(now)).count();
        if running >= max {
            return Err(PlayerPlacesTaken);
        }
        if let Some(id) = previous {
            entries.remove(id);
        }
        let id = tuliprox_core::model::generate_random_id();
        entries.insert(id.clone(), Entry { session, last_seen: now, segments: None });
        Ok(id)
    }

    /// Marks a session as alive. False when it is gone or belongs to somebody else.
    pub fn touch(&self, id: &str, username: &str, admin: Option<&str>) -> bool {
        let now = Instant::now();
        let mut entries = self.lock();
        match entries.get_mut(id) {
            Some(entry) if entry.session.belongs_to(username, admin) && !entry.is_stale(now) => {
                entry.last_seen = now;
                true
            }
            _ => false,
        }
    }

    pub fn get(&self, id: &str) -> Option<PlayerSession> {
        let now = Instant::now();
        self.lock().get(id).filter(|entry| !entry.is_stale(now)).map(|entry| entry.session.clone())
    }

    /// Notes that a session plays another member of its failover group from now on.
    pub fn play_member(&self, id: &str, member_vid: u32) {
        if let Some(PlayerTitle::Playlist(item)) = self.lock().get_mut(id).map(|entry| &mut entry.session.title) {
            item.virtual_id = member_vid;
        }
    }

    /// Hands the HLS of a started title over. It ends here when the session is already gone.
    pub fn attach(&self, id: &str, segments: PlayerSegments) {
        if let Some(entry) = self.lock().get_mut(id) {
            entry.segments = Some(EndsWithSession(Arc::new(segments)));
        }
    }

    pub fn segments(&self, id: &str) -> Option<Arc<PlayerSegments>> {
        self.lock().get(id)?.segments.as_ref().map(|segments| Arc::clone(&segments.0))
    }

    /// Ends a session of `username` and returns it.
    pub fn stop(&self, id: &str, username: &str, admin: Option<&str>) -> Option<PlayerSession> {
        let mut entries = self.lock();
        if entries.get(id).is_none_or(|entry| !entry.session.belongs_to(username, admin)) {
            return None;
        }
        entries.remove(id).map(|entry| entry.session)
    }

    /// Waits until the page stopped reporting and removes the session. None when it ended another way.
    pub async fn wait_until_abandoned(self: Arc<Self>, id: String) -> Option<PlayerSession> {
        loop {
            let deadline = self.lock().get(&id)?.last_seen + PLAYER_SESSION_TTL;
            tokio::time::sleep_until(deadline).await;
            let mut entries = self.lock();
            if entries.get(&id)?.is_stale(Instant::now()) {
                return entries.remove(&id).map(|entry| entry.session);
            }
        }
    }
}

impl Entry {
    fn is_stale(&self, now: Instant) -> bool { now.duration_since(self.last_seen) >= PLAYER_SESSION_TTL }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tuliprox_core::model::{api_user_claims, ProxyUserCredentials};

    fn session(username: &str, virtual_id: u32) -> PlayerSession {
        let mut claims = api_user_claims(&ProxyUserCredentials::default());
        claims.username = username.to_string();
        PlayerSession {
            username: username.to_string(),
            admin: None,
            claims: Some(Arc::new(claims)),
            target_id: 1,
            title: PlayerTitle::Playlist(PlayerItem {
                virtual_id,
                item_type: PlaylistItemType::Video,
                extension: "mp4".to_string(),
                archive: None,
            }),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_limit_counts_every_user_and_a_stop_frees_a_place() {
        let sessions = PlayerSessions::default();
        let ann = sessions.start(session("ann", 1), None, 2).expect("first place");
        sessions.start(session("bob", 2), None, 2).expect("second place");
        assert_eq!(sessions.start(session("cid", 3), None, 2), Err(PlayerPlacesTaken));
        assert_eq!(sessions.stop(&ann, "bob", None), None, "only the owner ends a session");
        assert_eq!(sessions.stop(&ann, "ann", Some("root")), None, "an administrator has sessions of their own");
        assert_eq!(sessions.stop(&ann, "ann", None), Some(session("ann", 1)));
        assert_eq!(sessions.stop(&ann, "ann", None), None);
        sessions.start(session("cid", 3), None, 2).expect("freed place");
    }

    #[test]
    fn administrators_do_not_touch_the_sessions_of_each_other() {
        let sessions = PlayerSessions::default();
        let opened = |admin: &str| PlayerSession { admin: Some(admin.to_string()), ..session("api_user", 1) };
        let ann = sessions.start(opened("ann"), None, 1).expect("place");
        assert!(sessions.touch(&ann, "api_user", Some("ann")));
        for other in [Some("bob"), Some(""), None] {
            assert!(!sessions.touch(&ann, "api_user", other));
            assert_eq!(sessions.stop(&ann, "api_user", other), None);
        }
        assert_eq!(sessions.start(opened("bob"), Some(&ann), 1), Err(PlayerPlacesTaken));
        sessions.start(opened("ann"), Some(&ann), 1).expect("own place");
    }

    #[tokio::test(start_paused = true)]
    async fn the_next_title_takes_over_the_own_place_only() {
        let sessions = PlayerSessions::default();
        let ann = sessions.start(session("ann", 1), None, 1).expect("place");
        assert_eq!(sessions.start(session("bob", 2), Some(&ann), 1), Err(PlayerPlacesTaken));
        let next = sessions.start(session("ann", 5), Some(&ann), 1).expect("own place");
        assert_eq!(sessions.get(&ann), None);
        assert_eq!(sessions.get(&next), Some(session("ann", 5)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_start_keeps_the_running_session() {
        let sessions = PlayerSessions::default();
        let ann = sessions.start(session("ann", 1), None, 2).expect("place");
        sessions.start(session("bob", 2), None, 2).expect("place");
        // The limit was lowered while both play.
        assert_eq!(sessions.start(session("ann", 3), Some(&ann), 1), Err(PlayerPlacesTaken));
        assert_eq!(sessions.get(&ann), Some(session("ann", 1)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_page_loses_its_place() {
        let sessions = Arc::new(PlayerSessions::default());
        let id = sessions.start(session("ann", 1), None, 1).expect("place");
        let abandoned = tokio::spawn(Arc::clone(&sessions).wait_until_abandoned(id.clone()));
        tokio::time::sleep(PLAYER_SESSION_TTL / 2).await;
        assert!(sessions.touch(&id, "ann", None));
        assert!(!sessions.touch(&id, "bob", None));
        tokio::time::sleep(PLAYER_SESSION_TTL / 2 + Duration::from_secs(1)).await;
        assert!(!abandoned.is_finished(), "the beat moved the deadline");
        assert_eq!(abandoned.await.expect("watcher"), Some(session("ann", 1)));
        assert!(!sessions.touch(&id, "ann", None));
        sessions.start(session("bob", 2), None, 1).expect("freed place");
    }

    #[tokio::test(start_paused = true)]
    async fn the_watcher_ends_with_a_normal_stop() {
        let sessions = Arc::new(PlayerSessions::default());
        let id = sessions.start(session("ann", 1), None, 1).expect("place");
        let watcher = tokio::spawn(Arc::clone(&sessions).wait_until_abandoned(id.clone()));
        tokio::task::yield_now().await;
        sessions.stop(&id, "ann", None);
        assert_eq!(watcher.await.expect("watcher"), None);
    }
}
