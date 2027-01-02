use super::{
    super::subsonic::user::{
        scrobble as ss_scrobble, set_rating as ss_set_rating, star as ss_star, unstar as ss_unstar,
    },
    access::{
        bad_request, json_body, jwt_subsonic_request, not_found, now_ms, resolve_access, store_error_response,
        subsonic_error_response, subsonic_params, WEB_PLAYER_CLIENT_NAME,
    },
};
use crate::api::{
    auth_middleware::ApiUserContext,
    model::{web_playback_id, AppState, SubsonicUserState, WebPlayAdmission},
};
use axum::{
    extract::{rejection::JsonRejection, Path, State},
    response::{IntoResponse, Response},
    Json,
};
use shared::model::{
    MusicNowPlayingResponseDto, MusicPlaybackRefreshRequestDto, MusicRatingRequestDto, MusicScrobbleRequestDto,
    MusicScrobbleResponseDto,
};
use std::sync::Arc;

pub(super) async fn put_star(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Path((kind, id)): Path<(String, String)>,
) -> Response {
    set_star_kind(state, api_user, &kind, &id, true).await
}

pub(super) async fn delete_star(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Path((kind, id)): Path<(String, String)>,
) -> Response {
    set_star_kind(state, api_user, &kind, &id, false).await
}

/// Stars or unstars one visible track, album or artist through the
/// Subsonic star handler, so the commit fences match `/rest`.
pub(super) async fn set_star_kind(
    state: Arc<AppState>,
    api_user: ApiUserContext,
    kind: &str,
    id: &str,
    star: bool,
) -> Response {
    let param_name = match kind {
        "track" => "id",
        "album" => "albumId",
        "artist" => "artistId",
        _ => return bad_request("invalid_kind"),
    };
    let access = match resolve_access(&state, &api_user).await {
        Ok(access) => access,
        Err(response) => return response,
    };
    let params = subsonic_params(&[(param_name, id)]);
    let request = jwt_subsonic_request(state, &access, &api_user, params);
    let result = if star { ss_star(request).await } else { ss_unstar(request).await };
    match result {
        Ok(_) => Json(serde_json::json!({ "id": id, "kind": kind, "starred": star })).into_response(),
        Err(err) => subsonic_error_response(err),
    }
}

pub(super) async fn put_rating(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Path(id): Path<String>,
    body: Result<Json<MusicRatingRequestDto>, JsonRejection>,
) -> Response {
    let body = match json_body(body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    if !(0..=5).contains(&body.rating) {
        return bad_request("invalid_rating");
    }
    let access = match resolve_access(&state, &api_user).await {
        Ok(access) => access,
        Err(response) => return response,
    };
    let rating = body.rating.to_string();
    let params = subsonic_params(&[("id", id.as_str()), ("rating", rating.as_str())]);
    let request = jwt_subsonic_request(state, &access, &api_user, params);
    match ss_set_rating(request).await {
        Ok(_) => Json(serde_json::json!({ "id": id, "rating": body.rating })).into_response(),
        Err(err) => subsonic_error_response(err),
    }
}

/// Owns one admitted named submission claim. Dropping it without
/// a confirm releases the claim, so a handler future dropped in
/// the scrobble await (a client disconnect) frees the attempt for
/// its retry; a landed play confirms instead, so no retry can
/// count it twice. The claim token binds the guard to the exact
/// claim admission took: a successor claim under a recreated
/// key never settles through this guard.
pub(super) struct PlaybackClaimGuard {
    store: Arc<SubsonicUserState>,
    key: String,
    track_id: String,
    playback_id: String,
    claim_token: u64,
    armed: bool,
}

impl PlaybackClaimGuard {
    pub(super) fn new(
        store: Arc<SubsonicUserState>,
        key: &str,
        track_id: &str,
        playback_id: String,
        claim_token: u64,
    ) -> Self {
        Self { store, key: key.to_string(), track_id: track_id.to_string(), playback_id, claim_token, armed: true }
    }

    pub(super) fn confirm(mut self) {
        self.store.confirm_web_playback_recorded(&self.key, &self.track_id, Some(&self.playback_id), self.claim_token);
        self.armed = false;
    }
}

impl Drop for PlaybackClaimGuard {
    fn drop(&mut self) {
        if self.armed {
            self.store.release_web_playback_recording(
                &self.key,
                &self.track_id,
                Some(&self.playback_id),
                self.claim_token,
            );
        }
    }
}

pub(super) async fn post_now_playing(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Path(id): Path<String>,
    body: Result<Json<MusicScrobbleRequestDto>, JsonRejection>,
) -> Response {
    report_play(state, api_user, &id, body, false).await
}

/// Renews the evidence of one named playback attempt for a
/// retained retry. It never publishes now playing: the now
/// playing row and the provider hook stay with the track that is
/// playing now. Answers the renewed attempt id, or an empty
/// object when the budget is spent or the id is bound to another
/// track's live attempt.
pub(super) async fn post_playback_refresh(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    body: Result<Json<MusicPlaybackRefreshRequestDto>, JsonRejection>,
) -> Response {
    let body = match json_body(body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let access = match resolve_access(&state, &api_user).await {
        Ok(access) => access,
        Err(response) => return response,
    };
    if !access.view.track_visible(&body.track_id) {
        return not_found();
    }
    let Some(playback_id) = web_playback_id(Some(&body.playback_id)) else {
        return Json(serde_json::json!({})).into_response();
    };
    let now = now_ms();
    if !state.subsonic_users.spend_web_report_budget(&access.key) {
        return Json(serde_json::json!({})).into_response();
    }
    let duration = access.view.track_by_id(&body.track_id).and_then(|track| track.duration_secs);
    if state.subsonic_users.refresh_web_playback(&access.key, &body.track_id, &playback_id, duration, now) {
        Json(MusicNowPlayingResponseDto { playback_id: Some(playback_id) }).into_response()
    } else {
        Json(serde_json::json!({})).into_response()
    }
}

pub(super) async fn post_scrobble(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Path(id): Path<String>,
    body: Result<Json<MusicScrobbleRequestDto>, JsonRejection>,
) -> Response {
    report_play(state, api_user, &id, body, true).await
}

/// One play report through the Subsonic scrobble handler: a
/// submission counts the play, a now-playing note does not.
pub(super) async fn report_play(
    state: Arc<AppState>,
    api_user: ApiUserContext,
    id: &str,
    body: Result<Json<MusicScrobbleRequestDto>, JsonRejection>,
    submission: bool,
) -> Response {
    let body = match json_body(body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let access = match resolve_access(&state, &api_user).await {
        Ok(access) => access,
        Err(response) => return response,
    };
    // Web reports pass the per-user admission bound before they
    // can touch the shared provider queues: a submission needs
    // live evidence of the same user and track, bound to its
    // playback attempt when one is named, and every admitted
    // report spends from the per-minute budget. A dropped
    // submission answers recorded false and enqueues nothing,
    // so its caller can refresh the evidence and retry. A retry
    // naming an attempt whose play already landed answers
    // recorded true and enqueues nothing, so a lost response
    // cannot count or forward the play twice; the recorded
    // history carries the playback id, so that answer holds
    // after the live evidence expired, was evicted, or the
    // process restarted, for as long as the play sits in the
    // bounded history. A dropped now-playing note answers empty
    // and registers no attempt. An invisible track skips
    // admission so the handler below keeps its not-found answer.
    let visible = access.view.track_visible(id);
    let now = now_ms();
    let named_id = web_playback_id(body.playback_id.as_deref());
    if submission && visible {
        if let Some(playback_id) = &named_id {
            match state.subsonic_users.has_recorded_web_playback(&access.key, access.epoch, id, playback_id).await {
                Ok(true) => return Json(MusicScrobbleResponseDto { recorded: true }).into_response(),
                Ok(false) => {}
                Err(err) => return store_error_response(err),
            }
        }
    }
    let mut admission = WebPlayAdmission::Dropped;
    let mut admission_claim_token = 0_u64;
    if visible {
        (admission, admission_claim_token) = state.subsonic_users.admit_web_play_report_with_claim(
            &access.key,
            id,
            submission,
            named_id.as_deref(),
            now,
        );
        match admission {
            WebPlayAdmission::AlreadyRecorded => {
                return Json(MusicScrobbleResponseDto { recorded: true }).into_response();
            }
            WebPlayAdmission::Dropped => {
                return if submission {
                    Json(MusicScrobbleResponseDto { recorded: false }).into_response()
                } else {
                    Json(serde_json::json!({})).into_response()
                };
            }
            WebPlayAdmission::Admitted => {}
        }
    }
    // An admitted now-playing note registers or refreshes its
    // playback attempt, so a resume after a long pause evidences
    // again before the qualifying submission. A live id bound to
    // another track registers nothing and publishes nothing.
    let attempt_id = if visible && !submission {
        let duration = access.view.track_by_id(id).and_then(|track| track.duration_secs);
        Some(state.subsonic_users.register_web_playback(&access.key, id, body.playback_id.as_deref(), duration, now))
    } else {
        None
    };
    if attempt_id.as_deref() == Some("") {
        return Json(serde_json::json!({})).into_response();
    }
    let submission_value = if submission { "true" } else { "false" };
    let time = body.time_ms.map(|time_ms| time_ms.to_string());
    let mut pairs: Vec<(&str, &str)> =
        vec![("id", id), ("submission", submission_value), ("c", WEB_PLAYER_CLIENT_NAME)];
    if let Some(time) = &time {
        pairs.push(("time", time.as_str()));
    }
    if submission {
        if let Some(playback_id) = &named_id {
            pairs.push(("playback_id", playback_id.as_str()));
        }
    }
    let params = subsonic_params(&pairs);
    let request = jwt_subsonic_request(Arc::clone(&state), &access, &api_user, params);
    // The guard releases the claim when this handler stops before
    // the play lands; a landed play confirms it below.
    let mut claim_guard = if submission && admission == WebPlayAdmission::Admitted {
        named_id.as_ref().map(|playback_id| {
            PlaybackClaimGuard::new(
                Arc::clone(&state.subsonic_users),
                &access.key,
                id,
                playback_id.clone(),
                admission_claim_token,
            )
        })
    } else {
        None
    };
    match ss_scrobble(request).await {
        Ok(_) => {
            if submission {
                // Consume the claimed attempt only after its play
                // landed, so a failed submission stays retryable
                // and a landed one answers recorded on every retry.
                if let Some(guard) = claim_guard.take() {
                    guard.confirm();
                }
                Json(MusicScrobbleResponseDto { recorded: true }).into_response()
            } else {
                Json(MusicNowPlayingResponseDto { playback_id: attempt_id }).into_response()
            }
        }
        Err(err) => subsonic_error_response(err),
    }
}
