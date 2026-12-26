use crate::{
    error::Error,
    services::{get_base_href, request_get, request_raw},
};
use gloo_net::http::Request;
use shared::{
    model::{WatchProgressDto, WatchProgressKind, WatchProgressUpdateDto},
    utils::concat_path_leading_slash,
};
use std::fmt::Write;
use web_sys::AbortController;

const PROGRESS_BASE: &str = "api/v1/me/progress";

/// Takes a request back when nobody waits for its answer any more.
struct AbortOnDrop(Option<AbortController>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(controller) = &self.0 {
            controller.abort();
        }
    }
}

/// Result of saving playback progress to `/api/v1/me/progress/{kind}/{item_id}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveProgressOutcome {
    Saved,
    Forbidden,
    Failed,
}

pub const fn progress_kind_segment(kind: WatchProgressKind) -> &'static str {
    match kind {
        WatchProgressKind::Movie => "movie",
        WatchProgressKind::Episode => "episode",
        WatchProgressKind::Recording => "recording",
    }
}

pub fn progress_item_path(base_href: &str, kind: WatchProgressKind, item_id: u32) -> String {
    let base = concat_path_leading_slash(base_href, PROGRESS_BASE);
    format!("{base}/{}/{item_id}", progress_kind_segment(kind))
}

pub fn progress_list_path(base_href: &str, kind: Option<WatchProgressKind>, limit: usize) -> String {
    let base = concat_path_leading_slash(base_href, PROGRESS_BASE);
    let mut url = format!("{base}?limit={limit}");
    if let Some(kind) = kind {
        let _ = write!(url, "&kind={}", progress_kind_segment(kind));
    }
    url
}

/// Reads and writes watch progress under `/api/v1/me/progress`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebProgressService {
    base_href: String,
}

impl Default for WebProgressService {
    fn default() -> Self { Self::new() }
}

impl WebProgressService {
    pub fn new() -> Self { Self { base_href: get_base_href() } }

    #[cfg(test)]
    fn with_base(base_href: &str) -> Self { Self { base_href: base_href.to_string() } }

    pub fn item_path(&self, kind: WatchProgressKind, item_id: u32) -> String {
        progress_item_path(&self.base_href, kind, item_id)
    }

    pub async fn get_one(&self, kind: WatchProgressKind, item_id: u32) -> Result<Option<WatchProgressDto>, Error> {
        let url = self.item_path(kind, item_id);
        match request_get::<WatchProgressDto>(&url, None, None).await {
            Ok(dto) => Ok(dto),
            Err(Error::NotFound) => Ok(None),
            Err(err) => Err(err),
        }
    }

    pub async fn list(&self, kind: Option<WatchProgressKind>, limit: usize) -> Result<Vec<WatchProgressDto>, Error> {
        let url = progress_list_path(&self.base_href, kind, limit);
        request_get::<Vec<WatchProgressDto>>(&url, None, None).await.map(Option::unwrap_or_default)
    }

    /// Dropping the future takes the request back.
    pub async fn save(
        &self,
        kind: WatchProgressKind,
        item_id: u32,
        update: &WatchProgressUpdateDto,
    ) -> SaveProgressOutcome {
        let Ok(body) = serde_json::to_string(update) else {
            return SaveProgressOutcome::Failed;
        };
        let request = AbortOnDrop(AbortController::new().ok());
        let signal = request.0.as_ref().map(AbortController::signal);
        let put = Request::put(&self.item_path(kind, item_id)).abort_signal(signal.as_ref());
        match request_raw(put, Some(body)).await {
            Ok(resp) if (200..300).contains(&resp.status) => SaveProgressOutcome::Saved,
            Ok(resp) if resp.status == 403 => SaveProgressOutcome::Forbidden,
            Ok(_) | Err(_) => SaveProgressOutcome::Failed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_paths_respect_base_href_and_kind() {
        let service = WebProgressService::with_base("/tp");
        assert_eq!(service.item_path(WatchProgressKind::Movie, 42), "/tp/api/v1/me/progress/movie/42");
        assert_eq!(progress_item_path("", WatchProgressKind::Episode, 77), "/api/v1/me/progress/episode/77");
        assert_eq!(
            progress_list_path("/tp/", Some(WatchProgressKind::Episode), 200),
            "/tp/api/v1/me/progress?limit=200&kind=episode"
        );
        assert_eq!(progress_list_path("", None, 50), "/api/v1/me/progress?limit=50");
    }
}
