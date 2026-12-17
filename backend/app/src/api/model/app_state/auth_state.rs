use tuliprox_repository::token_revocations::TokenRevocations;

/// Session-scoped security state: the sign-in throttle, the player rpc call windows and token
/// revocation.
///
/// Subject identities need no state: a principal's `UserId` is derived from
/// its configured username (`web:<name>` / `api:<name>`).
pub struct AuthState {
    /// Backoff for repeated failed sign-ins.
    ///
    /// `/auth/token` used to answer 401 and forget, so a password list could
    /// be worked against it as fast as argon2 allows.
    pub login_throttle: crate::auth::LoginThrottle,
    /// Revocation watermarks for already-issued tokens.
    ///
    /// The tokens this server mints are stateless, so nothing could take one
    /// back: a leak stayed valid until it expired.
    pub token_revocations: TokenRevocations,
    /// Call windows of the player plugin rpc route, per caller and plugin.
    ///
    /// Held here rather than in a process-wide static, so the window belongs to
    /// this server state and dies with it.
    pub player_rpc_windows: crate::api::model::PlayerRpcWindows,
    /// Import windows of the Spotify import route, per music state key.
    ///
    /// Held here for the same reason as the call windows above.
    pub spotify_import_limiter: super::music::import::SpotifyImportLimiter,
}

impl AuthState {
    pub fn new(token_revocations: TokenRevocations) -> Self {
        Self {
            login_throttle: crate::auth::LoginThrottle::new(),
            token_revocations,
            player_rpc_windows: crate::api::model::PlayerRpcWindows::new(),
            spotify_import_limiter: super::music::import::SpotifyImportLimiter::new(),
        }
    }

    /// An empty, unpersisted revocation list.
    #[cfg(test)]
    pub(crate) fn for_tests() -> Self { Self::new(TokenRevocations::empty(std::path::PathBuf::new())) }
}
