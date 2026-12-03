//! `host-v1-2::request-playlist-update`: ask the host to run a playlist update.

use crate::sys;

/// Requests a playlist update for `targets`; an empty list means every target
/// that has a managed-channel binding of this plugin, or whose inputs have one.
/// Returns the run id.
///
/// Errors: `busy`, `rate-limited`, `forbidden`, `unknown-target:<name>` and
/// `unavailable`. The host allows at most one accepted request per plugin per
/// 60 s.
pub fn request_update<S: AsRef<str>>(targets: &[S]) -> Result<String, String> {
    let targets: Vec<String> = targets.iter().map(|target| target.as_ref().to_string()).collect();
    sys::request_playlist_update(&targets)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock;

    #[test]
    fn request_update_passes_targets_and_returns_the_mock_run() {
        mock::reset();
        assert_eq!(request_update(&["TV", "Radio"]), Ok("mock-run-1".to_string()));
        assert_eq!(request_update::<&str>(&[]), Ok("mock-run-2".to_string()));
        assert_eq!(mock::playlist_update_requests(), vec![vec!["TV".to_string(), "Radio".to_string()], vec![]]);

        mock::set_playlist_update_result(Err("busy"));
        assert_eq!(request_update(&["TV"]), Err("busy".to_string()));
    }
}
