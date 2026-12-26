//! Playback of the web player: `POST /api/v1/me/player/sessions` picks a way the browser can play the title and
//! takes one of the places of the server, the page keeps it alive and gives it back.

use crate::{
    api::{
        api_utils::{
            create_api_proxy_user, kick_stream, running_group_member, terminate_session_token, tv_channel_id_for,
        },
        auth_middleware::{still_permits, ApiUserContext, VerifiedClaims},
        endpoints::{
            hls_api::user_allows_playlist_filter,
            m3u_api::m3u_api_stream,
            me_events_api::sign_in_counts,
            me_playback_repack::{can_repack, open_repacked, RepackRequest},
            me_playback_source::{source_headers, OwnConnection},
            me_recording_playback::{allowed_conversions, RecordedTitle},
            stream_failover_api::build_user_failover_members_dto,
            xtream_api::{m3u_timeshift_resolves_to_hls, xtream_player_api_stream, ApiStreamContext, ApiStreamRequest},
        },
        main_api::is_web_auth_enabled,
        model::{
            AppState, Pace, PlayerArchive, PlayerItem, PlayerSegments, PlayerSession, PlayerTitle, SoundConversion,
            UserApiRequest, FIRST_SEGMENT_PATIENCE, PLAYER_HEARTBEAT_SECS,
        },
    },
    auth::Fingerprint,
    model::{ConfigTarget, InputAliasMap, ProxyUserCredentials, WebPlayerConfig},
};
use axum::{
    body::Body,
    extract::{Extension, Path, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use log::debug;
use shared::{
    defaults::HLS_EXT,
    model::{
        archive_info, permission::Permission, Claims, PlaylistItem, PlaylistItemType, PlaylistPlayerStartDto,
        ProxyType, StreamEndedReason, StreamProperties, TargetType, UserFailoverMemberDto, VirtualId,
        WebPlayerArchiveDto, WebPlayerClientDto, WebPlayerErrorDto, WebPlayerModeDto, WebPlayerPartDto,
        WebPlayerRefusalDto, WebPlayerSessionDto, WebPlayerStartDto, WebPlayerTitleDto, XtreamCluster,
        XtreamPlaylistItem,
    },
    utils::{concat_path_leading_slash, extract_extension_from_url},
};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::{sync::oneshot, time::timeout};
use tuliprox_core::utils::epg_parser::{format_archive_start, parse_timeshift, EpgTimeShift};
use tuliprox_mpegts::codecs::TsCodecs;
use tuliprox_repository::{
    load_stream_codecs, load_target_playlist_item, store_stream_codecs,
    target_stream_item::{classify_virtual_id, member_to_xtream_item, ResolvedStreamTarget},
    FailoverGroupRecord, ObservedCodecs,
};

const PLAYER_STREAM_PATH: &str = "/api/v1/player/stream";
const RETRY_AFTER_SECS: HeaderValue = HeaderValue::from_static("30");

/// How long the start of a film waits for its length, when the source did not name it.
const LENGTH_PATIENCE: Duration = Duration::from_secs(10);

/// Registers the session routes below `/api/v1/me`.
pub(super) fn me_playback_api_router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/player/sessions", post(start_session))
        .route("/player/sessions/{id}", delete(stop_session))
        .route("/player/sessions/{id}/heartbeat", post(keep_session))
}

/// The media route. A video element cannot send the sign-in token, so the random session id is the key.
pub fn player_stream_api_register(web_ui_path: &str) -> Router<Arc<AppState>> {
    Router::new()
        .route(&concat_path_leading_slash(web_ui_path, &format!("{PLAYER_STREAM_PATH}/{{id}}/{{file}}")), get(play))
}

fn refuse(refusal: WebPlayerRefusalDto) -> Response {
    let status = match refusal {
        WebPlayerRefusalDto::FeatureDisabled => StatusCode::FORBIDDEN,
        WebPlayerRefusalDto::NotFound => StatusCode::NOT_FOUND,
        WebPlayerRefusalDto::PlacesTaken => StatusCode::SERVICE_UNAVAILABLE,
        WebPlayerRefusalDto::UnsupportedContainer
        | WebPlayerRefusalDto::UnsupportedVideo
        | WebPlayerRefusalDto::UnsupportedAudio => StatusCode::UNPROCESSABLE_ENTITY,
        WebPlayerRefusalDto::SourceFailed => StatusCode::BAD_GATEWAY,
    };
    let mut response = (status, Json(WebPlayerErrorDto { error: refusal })).into_response();
    if refusal == WebPlayerRefusalDto::PlacesTaken {
        response.headers_mut().insert(header::RETRY_AFTER, RETRY_AFTER_SECS);
    }
    response
}

/// What is known about a title without asking the provider.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct TitleFacts {
    is_live: bool,
    /// The source delivers HLS and no transport stream.
    has_hls: bool,
    container: Option<String>,
    video: Option<String>,
    audio: Option<String>,
    /// When a probe of the live channel last succeeded, seconds since 1970. A failed one leaves the codecs as they were.
    probed_ts: Option<i64>,
    duration_secs: Option<u32>,
}

fn codec_name(probed: Option<&Arc<str>>) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(probed?).ok()?;
    value.get("codec_name")?.as_str().filter(|name| !name.is_empty()).map(str::to_ascii_lowercase)
}

fn probed_codecs(properties: Option<&StreamProperties>) -> (Option<String>, Option<String>) {
    let (video, audio) = match properties {
        Some(StreamProperties::Live(live)) => (live.video.as_ref(), live.audio.as_ref()),
        Some(StreamProperties::Video(video)) => {
            video.details.as_ref().map_or((None, None), |details| (details.video.as_ref(), details.audio.as_ref()))
        }
        Some(StreamProperties::Episode(episode)) => (episode.video.as_ref(), episode.audio.as_ref()),
        Some(StreamProperties::Series(_)) | None => (None, None),
    };
    (codec_name(video), codec_name(audio))
}

/// Length of a film as the source names it.
fn stored_duration(properties: Option<&StreamProperties>) -> Option<u32> {
    match properties? {
        StreamProperties::Video(video) => video.details.as_ref()?.duration_secs.as_deref()?.trim().parse().ok(),
        StreamProperties::Episode(_) | StreamProperties::Live(_) | StreamProperties::Series(_) => None,
    }
    .filter(|secs| *secs > 0)
}

fn title_facts(app_state: &AppState, item: &PlaylistItem) -> TitleFacts {
    let header = &item.header;
    let from_url = extract_extension_from_url(&header.url).map(|ext| ext.trim_start_matches('.').to_ascii_lowercase());
    let is_live = header.item_type.is_live();
    let (video, audio) = probed_codecs(header.additional_properties.as_ref());
    let has_hls = header.item_type == PlaylistItemType::LiveHls
        || from_url.as_deref() == Some("m3u8")
        || (is_live
            && app_state
                .app_config
                .get_input_by_name(&header.input_name)
                .is_some_and(|input| tv_channel_id_for(&input, &header.url).is_some()));
    let container = header
        .additional_properties
        .as_ref()
        .and_then(StreamProperties::get_container_extension)
        .map(|ext| ext.trim_start_matches('.').to_ascii_lowercase())
        .or(from_url);
    let duration_secs = stored_duration(header.additional_properties.as_ref());
    let probed_ts = match header.additional_properties.as_ref() {
        Some(StreamProperties::Live(live)) => live.last_success_timestamp,
        _ => None,
    };
    TitleFacts { is_live, has_hls, container, video, audio, probed_ts, duration_secs }
}

/// The facts of a group member with the stored codecs of the channel in place of the probed ones, when those were
/// seen later than the probe (or there is no probe). A probe at the same second counts as the newer one.
fn effective_facts(facts: &TitleFacts, stored: Option<&ObservedCodecs>) -> TitleFacts {
    let Some(stored) = stored else { return facts.clone() };
    let probed_newer = facts.probed_ts.and_then(|ts| u64::try_from(ts).ok()).is_some_and(|ts| ts >= stored.seen_at);
    if probed_newer {
        return facts.clone();
    }
    TitleFacts { video: stored.video.first().cloned(), audio: stored.audio.first().cloned(), ..facts.clone() }
}

fn supports(list: &[String], name: Option<&str>) -> bool {
    // An unknown codec is tried: the browser says itself when it cannot decode it.
    name.is_none_or(|name| list.iter().any(|entry| entry.eq_ignore_ascii_case(name)))
}

/// The container family a browser reports for a file extension.
fn container_family(extension: &str) -> &str {
    match extension {
        "m4v" | "mov" => "mp4",
        other => other,
    }
}

/// How the title reaches the browser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Way {
    Direct,
    /// The HLS of the source, through the HLS proxy.
    SourceHls,
    /// HLS made here from the live transport stream.
    Segments,
    /// HLS made here from a film in a container or with a sound the browser does not know.
    Repack,
}

fn decide(facts: &TitleFacts, client: &WebPlayerClientDto) -> Result<Way, WebPlayerRefusalDto> {
    let way = match (facts.has_hls, facts.is_live) {
        (true, _) => Way::SourceHls,
        (false, true) => Way::Segments,
        (false, false) => Way::Direct,
    };
    let fits = match way {
        Way::SourceHls | Way::Segments | Way::Repack => client.hls,
        Way::Direct => {
            facts.container.as_deref().is_some_and(|ext| supports(&client.containers, Some(container_family(ext))))
        }
    };
    let repack = way == Way::Direct && client.hls && can_repack(facts.video.as_deref());
    if !fits && !repack {
        return Err(WebPlayerRefusalDto::UnsupportedContainer);
    }
    if !supports(&client.video, facts.video.as_deref()) {
        return Err(WebPlayerRefusalDto::UnsupportedVideo);
    }
    // The sound of a transport stream is looked at when it runs, and converted if need be.
    let sound_fits = way == Way::Segments || supports(&client.audio, facts.audio.as_deref());
    match (fits && sound_fits, repack) {
        (true, _) => Ok(way),
        (false, true) => Ok(Way::Repack),
        (false, false) => Err(WebPlayerRefusalDto::UnsupportedAudio),
    }
}

struct VisibleTitle {
    item: PlaylistItem,
    /// What the user chose: a member goes by the name of its group.
    name: String,
    resolved: ResolvedStreamTarget,
}

async fn load_playlist_item(app_state: &AppState, target: &ConfigTarget, virtual_id: u32) -> Option<PlaylistItem> {
    load_target_playlist_item(virtual_id, &app_state.app_config, &app_state.playlists, target, None)
        .await
        .map(|item| item.to_playlist_item())
}

fn allows_playlist_item(user: &ProxyUserCredentials, item: &PlaylistItem) -> bool {
    !matches!(item.header.item_type, PlaylistItemType::SeriesInfo | PlaylistItemType::LocalSeriesInfo)
        && user.allows_item_type(item.header.item_type)
}

async fn resolve_visible_title(
    app_state: &Arc<AppState>,
    user: &ProxyUserCredentials,
    target: &ConfigTarget,
    virtual_id: u32,
) -> Option<VisibleTitle> {
    let resolved =
        classify_virtual_id(&app_state.app_config, &app_state.playlists, target, VirtualId::new(virtual_id)).await;
    let item = match &resolved {
        ResolvedStreamTarget::Member { group, index } => {
            if *index >= group.members.len() {
                return None;
            }
            // Members live only in the failover store; visibility is governed by the parent group entry.
            let group_item = load_playlist_item(app_state, target, group.group_vid.get()).await?;
            if !allows_playlist_item(user, &group_item) || !user_allows_playlist_filter(user, &group_item) {
                return None;
            }
            let member_item = PlaylistItem::from(&member_to_xtream_item(group, *index));
            if !allows_playlist_item(user, &member_item) {
                return None;
            }
            let name = group_item.header.title.to_string();
            return Some(VisibleTitle { item: member_item, name, resolved });
        }
        ResolvedStreamTarget::Group(_) | ResolvedStreamTarget::Item => {
            let item = load_playlist_item(app_state, target, virtual_id).await?;
            if !allows_playlist_item(user, &item) || !user_allows_playlist_filter(user, &item) {
                return None;
            }
            item
        }
    };
    let name = item.header.title.to_string();
    Some(VisibleTitle { item, name, resolved })
}

/// The playlist entry behind `virtual_id` when the user may play it.
async fn visible_title(
    app_state: &Arc<AppState>,
    user: &ProxyUserCredentials,
    target: &ConfigTarget,
    virtual_id: u32,
) -> Option<PlaylistItem> {
    resolve_visible_title(app_state, user, target, virtual_id).await.map(|visible| visible.item)
}

fn web_player_config(app_state: &AppState) -> WebPlayerConfig {
    app_state.app_config.config.load().web_player.clone().unwrap_or_default()
}

fn max_streams(app_state: &AppState) -> usize { usize::from(web_player_config(app_state).max_streams) }

/// Longest part of an archive that is played at once.
const MAX_ARCHIVE_SECS: u32 = 24 * 60 * 60;

/// Minutes and start as they stand in the address of an archive. `None` when there is nothing to show yet.
fn archive_part(archive: &WebPlayerArchiveDto, now: i64, shift: &EpgTimeShift) -> Option<PlayerArchive> {
    let WebPlayerArchiveDto { start_ts, duration_secs, .. } = *archive;
    if !(0..now).contains(&start_ts) || !(1..=MAX_ARCHIVE_SECS).contains(&duration_secs) {
        return None;
    }
    // The address has no seconds: the part begins with the minute and still reaches the end.
    let into_minute = u32::try_from(start_ts % 60).ok()?;
    let minutes = (into_minute + duration_secs).div_ceil(60);
    let path = |shift| Some(format!("{minutes}/{}", format_archive_start(start_ts, shift)?));
    Some(PlayerArchive { path: path(shift)?, utc_path: path(&EpgTimeShift::None)? })
}

/// Whose codecs a cut live stream tells the store. The input name is the parent input, so an alias shares the
/// entry of its input; the stream id is the provider id of the channel, empty means nothing is recorded.
#[derive(Clone)]
enum CodecRecording {
    Key {
        input: String,
        stream_id: String,
    },
    /// The group plays as such and only names its member while the stream runs.
    Group {
        target_id: u16,
        group: Arc<FailoverGroupRecord>,
    },
}

fn aliases_of(app_state: &AppState) -> InputAliasMap {
    InputAliasMap::from_inputs(&app_state.app_config.sources.load().inputs)
}

fn codec_input_name(aliases: &InputAliasMap, input_name: &str) -> String {
    aliases.parent_of(input_name).map_or_else(|| input_name.to_string(), ToString::to_string)
}

fn usable_stream_id(stream_id: &str) -> Option<String> {
    let stream_id = stream_id.trim();
    (!stream_id.is_empty()).then(|| stream_id.to_string())
}

fn stream_codec_key(aliases: &InputAliasMap, input_name: &str, stream_id: &str) -> Option<(String, String)> {
    usable_stream_id(stream_id).map(|stream_id| (codec_input_name(aliases, input_name), stream_id))
}

fn codec_recording(aliases: &InputAliasMap, input_name: &str, stream_id: &str) -> Option<CodecRecording> {
    stream_codec_key(aliases, input_name, stream_id).map(|(input, stream_id)| CodecRecording::Key { input, stream_id })
}

fn unix_now() -> u64 { u64::try_from(chrono::Utc::now().timestamp()).unwrap_or(0) }

/// Tells the codecs seen in a cut stream to the store, detached, so recording never delays or fails playback.
fn codec_observer(
    app_state: Arc<AppState>,
    recording: Option<CodecRecording>,
) -> Option<Arc<dyn Fn(TsCodecs) + Send + Sync>> {
    recording.map(|recording| {
        let observer: Arc<dyn Fn(TsCodecs) + Send + Sync> = Arc::new(move |codecs| {
            let app_state = Arc::clone(&app_state);
            let recording = recording.clone();
            tokio::spawn(async move { record_stream_codecs(&app_state, &recording, codecs).await });
        });
        observer
    })
}

async fn record_stream_codecs(app_state: &AppState, recording: &CodecRecording, codecs: TsCodecs) {
    let aliases = aliases_of(app_state);
    let key = match recording {
        CodecRecording::Key { input, stream_id } => Some((input.clone(), stream_id.clone())),
        CodecRecording::Group { target_id, group } => {
            running_group_member(app_state, *target_id, group.group_vid.get())
                .await
                .and_then(|member_vid| group.members.iter().find(|member| member.member_vid.get() == member_vid))
                .and_then(|member| stream_codec_key(&aliases, &member.input_name, &member.input_stream_id))
        }
    };
    let Some((input, stream_id)) = key else { return };
    store_stream_codecs(
        &app_state.app_config,
        &input,
        &stream_id,
        codecs.video.iter().map(ToString::to_string).collect(),
        codecs.audio.iter().map(ToString::to_string).collect(),
        unix_now(),
    )
    .await;
}

/// How a title is going to be played.
struct Planned {
    title: PlayerTitle,
    mode: WebPlayerModeDto,
    /// File of the session the browser asks for first.
    file: String,
    name: String,
    is_live: bool,
    /// Set when this server makes the HLS.
    made: Option<Made>,
    source: Option<u32>,
    sources: Vec<UserFailoverMemberDto>,
    fixed_source: bool,
    /// The live channel whose codecs the cutter of this title reports, when it is one.
    record_codecs: Option<CodecRecording>,
}

/// HLS made on this server.
enum Made {
    /// The transport stream of the source is cut.
    Cut(PlayerItem),
    Repacked {
        item: PlayerItem,
        audio: Option<String>,
        duration_secs: Option<u32>,
    },
}

struct ChosenSource {
    /// The group itself, or the member that is asked for.
    played_vid: u32,
    /// The member that plays for sure, `None` while the group still picks one.
    member_vid: Option<u32>,
    item: PlaylistItem,
    facts: TitleFacts,
    way: Way,
}

/// Why a group plan found nothing playable, and whether the stored codecs or the avoided members alone left it so.
struct GroupPlanError {
    refusal: WebPlayerRefusalDto,
    only_excluded: bool,
}

/// The stored codecs of the members of `group`, read once per input before the members are judged.
async fn stored_codecs_of_group(
    app_state: &AppState,
    group: &FailoverGroupRecord,
) -> HashMap<(String, String), ObservedCodecs> {
    let aliases = aliases_of(app_state);
    let mut keys_by_input: HashMap<String, Vec<String>> = HashMap::new();
    for member in &group.members {
        if let Some(stream_id) = usable_stream_id(&member.input_stream_id) {
            keys_by_input.entry(codec_input_name(&aliases, &member.input_name)).or_default().push(stream_id);
        }
    }
    let mut stored = HashMap::new();
    for (input, keys) in &keys_by_input {
        for (stream_id, entry) in load_stream_codecs(&app_state.app_config, input, keys, unix_now()).await {
            stored.insert((input.clone(), stream_id), entry);
        }
    }
    stored
}

/// The group plays as such while every member it may pick fits the browser, so it keeps its shared stream and its
/// order by quality. Otherwise the first member the browser can play is asked for by its own id. A member counts
/// only when the codecs that count for it (the newer of probe and stored ones) fit, and avoided members are skipped.
async fn plan_group_live(
    app_state: &AppState,
    target_id: u16,
    group: &FailoverGroupRecord,
    client: &WebPlayerClientDto,
    failed_sources: &[u32],
    avoid_sources: &[u32],
) -> Result<ChosenSource, WebPlayerRefusalDto> {
    let stored = stored_codecs_of_group(app_state, group).await;
    match plan_group_members(app_state, target_id, group, client, failed_sources, avoid_sources, &stored).await {
        Ok(chosen) => Ok(chosen),
        Err(err) if err.only_excluded && failed_sources.is_empty() => {
            // Nothing plays only because of what was remembered: plan again without it, as a first start.
            plan_group_members(app_state, target_id, group, client, failed_sources, &[], &HashMap::new())
                .await
                .map_err(|err| err.refusal)
        }
        Err(err) => Err(err.refusal),
    }
}

async fn plan_group_members(
    app_state: &AppState,
    target_id: u16,
    group: &FailoverGroupRecord,
    client: &WebPlayerClientDto,
    failed_sources: &[u32],
    avoid_sources: &[u32],
    stored: &HashMap<(String, String), ObservedCodecs>,
) -> Result<ChosenSource, GroupPlanError> {
    let aliases = (!stored.is_empty()).then(|| aliases_of(app_state));
    let mut first_refusal = None;
    let mut only_excluded = false;
    let mut playable = Vec::with_capacity(group.members.len());
    for (index, member) in group.members.iter().enumerate() {
        let member_vid = member.member_vid.get();
        if failed_sources.contains(&member_vid) {
            continue;
        }
        if avoid_sources.contains(&member_vid) {
            only_excluded = true;
            continue;
        }
        let item = PlaylistItem::from(&member_to_xtream_item(group, index));
        let facts = title_facts(app_state, &item);
        let stored_entry = aliases.as_ref().and_then(|aliases| {
            stream_codec_key(aliases, &member.input_name, &member.input_stream_id).and_then(|key| stored.get(&key))
        });
        let effective = effective_facts(&facts, stored_entry);
        match decide(&effective, client) {
            Ok(way) => {
                playable.push(ChosenSource {
                    played_vid: member_vid,
                    member_vid: Some(member_vid),
                    item,
                    facts: effective,
                    way,
                });
            }
            Err(refusal) => {
                first_refusal = first_refusal.or(Some(refusal));
                if stored_entry.is_some() && decide(&facts, client).is_ok() {
                    only_excluded = true;
                }
            }
        }
    }
    let group_vid = group.group_vid.get();
    let starts_new = failed_sources.is_empty();
    let running = if starts_new { running_group_member(app_state, target_id, group_vid).await } else { None };
    if playable.is_empty() {
        // Without a refusal every member has failed before, which a later try may change.
        return Err(GroupPlanError {
            refusal: first_refusal.unwrap_or(WebPlayerRefusalDto::SourceFailed),
            only_excluded,
        });
    }
    // The failover of the group may pick any member, also while one plays already.
    let as_group = starts_new
        && playable.len() == group.members.len()
        && playable.iter().all(|source| source.way == playable[0].way);
    let first = playable.iter().position(|source| running.is_some() && source.member_vid == running);
    let chosen = playable.swap_remove(first.unwrap_or_default());
    Ok(if as_group { ChosenSource { played_vid: group_vid, member_vid: running, ..chosen } } else { chosen })
}

fn group_sources(
    app_state: &AppState,
    user: &ProxyUserCredentials,
    target: &ConfigTarget,
    group: &FailoverGroupRecord,
    member_vid: Option<u32>,
    group_name: &str,
) -> Vec<UserFailoverMemberDto> {
    if !user.player_features.source_switch || group.members.len() <= 1 {
        return Vec::new();
    }
    build_user_failover_members_dto(
        group,
        member_vid,
        group_name,
        &target.name,
        &app_state.member_health,
        std::time::Instant::now(),
    )
    .members
}

/// Whose codecs a group title reports: the member that plays, or the group that names it while the stream runs.
fn group_recording(
    aliases: &InputAliasMap,
    target_id: u16,
    group: &Arc<FailoverGroupRecord>,
    played_vid: u32,
) -> Option<CodecRecording> {
    if played_vid == group.group_vid.get() {
        return Some(CodecRecording::Group { target_id, group: Arc::clone(group) });
    }
    group
        .members
        .iter()
        .find(|member| member.member_vid.get() == played_vid)
        .and_then(|member| codec_recording(aliases, &member.input_name, &member.input_stream_id))
}

/// Whether the archive of `item` leads to a playlist instead of a transport stream the cutter can cut.
fn archive_resolves_to_playlist(app_state: &AppState, item: &PlaylistItem, archive: &PlayerArchive) -> bool {
    let xtream_item = XtreamPlaylistItem::from(item);
    app_state
        .app_config
        .get_input_by_name(&item.header.input_name)
        .is_some_and(|input| m3u_timeshift_resolves_to_hls(&input, &xtream_item, &archive.utc_path))
}

/// The part of an archive to play, when the request names one and the target can serve it.
fn planned_archive(
    target: &ConfigTarget,
    item: &PlaylistItem,
    user: &ProxyUserCredentials,
    archive: Option<&WebPlayerArchiveDto>,
) -> Result<Option<PlayerArchive>, WebPlayerRefusalDto> {
    let Some(archive) = archive else { return Ok(None) };
    let has_archive = target.has_output(TargetType::Xtream)
        && archive_info(item.header.additional_properties.as_ref(), &item.header.time_shift).0;
    let shift = parse_timeshift(user.epg_timeshift.as_deref());
    let part = archive_part(archive, chrono::Utc::now().timestamp(), &shift).filter(|_| has_archive);
    part.ok_or(WebPlayerRefusalDto::NotFound).map(Some)
}

/// How `way` reaches the browser for `played_vid`: the mode, the extension of its file and the file to ask for first.
fn mode_file_extension(way: Way, facts: &TitleFacts, played_vid: u32) -> (WebPlayerModeDto, String, String) {
    let (mode, extension) = match way {
        Way::Direct => (WebPlayerModeDto::Direct, facts.container.clone().unwrap_or_default()),
        Way::Repack => (WebPlayerModeDto::Hls, facts.container.clone().unwrap_or_default()),
        Way::SourceHls => (WebPlayerModeDto::Hls, HLS_EXT.trim_start_matches('.').to_string()),
        Way::Segments => (WebPlayerModeDto::Hls, "ts".to_string()),
    };
    let file = match mode {
        WebPlayerModeDto::Hls => format!("{played_vid}{HLS_EXT}"),
        WebPlayerModeDto::Direct => format!("{played_vid}.{extension}"),
    };
    (mode, extension, file)
}

/// The members a start leaves out: the ones that failed in this wish, and the ones avoided from earlier sessions.
struct SkippedSources<'a> {
    failed: &'a [u32],
    avoid: &'a [u32],
}

async fn plan_item(
    app_state: &Arc<AppState>,
    user: &ProxyUserCredentials,
    target: &ConfigTarget,
    virtual_id: u32,
    archive: Option<&WebPlayerArchiveDto>,
    client: &WebPlayerClientDto,
    skipped: &SkippedSources<'_>,
) -> Result<Planned, WebPlayerRefusalDto> {
    let (failed_sources, avoid_sources) = (skipped.failed, skipped.avoid);
    let VisibleTitle { item, name, resolved } =
        resolve_visible_title(app_state, user, target, virtual_id).await.ok_or(WebPlayerRefusalDto::NotFound)?;
    let archive = planned_archive(target, &item, user, archive)?;
    let is_live_without_archive = item.header.item_type.is_live() && archive.is_none();
    let aliases = aliases_of(app_state);
    let (played_vid, source, sources, facts, way, item_type, fixed_source, record_codecs) =
        match (&resolved, is_live_without_archive) {
            (ResolvedStreamTarget::Member { group, index }, true)
                if group
                    .members
                    .get(*index)
                    .is_some_and(|member| !failed_sources.contains(&member.member_vid.get())) =>
            {
                let facts = title_facts(app_state, &item);
                let way = decide(&facts, client)?;
                let sources = group_sources(app_state, user, target, group, Some(virtual_id), &name);
                let recording = group_recording(&aliases, target.id, group, virtual_id);
                (
                    virtual_id,
                    Some(virtual_id),
                    sources,
                    facts,
                    way,
                    item.header.item_type,
                    group.members.len() > 1,
                    recording,
                )
            }
            (ResolvedStreamTarget::Group(group) | ResolvedStreamTarget::Member { group, .. }, true) => {
                let chosen =
                    plan_group_live(app_state, target.id, group, client, failed_sources, avoid_sources).await?;
                let sources = group_sources(app_state, user, target, group, chosen.member_vid, &name);
                let recording = group_recording(&aliases, target.id, group, chosen.played_vid);
                (
                    chosen.played_vid,
                    Some(chosen.played_vid),
                    sources,
                    chosen.facts,
                    chosen.way,
                    chosen.item.header.item_type,
                    chosen.played_vid != group.group_vid.get() && group.members.len() > 1,
                    recording,
                )
            }
            _ => {
                let facts = title_facts(app_state, &item);
                let way = decide(&facts, client)?;
                let recording = is_live_without_archive
                    .then(|| item.header.get_input_stream_id())
                    .flatten()
                    .and_then(|stream_id| codec_recording(&aliases, &item.header.input_name, &stream_id));
                (virtual_id, None, Vec::new(), facts, way, item.header.item_type, false, recording)
            }
        };
    // The cutter needs a transport stream: an archive template that leads to a playlist
    // can be refused here, before a running session is replaced.
    if way == Way::Segments
        && archive
            .as_ref()
            .is_some_and(|part| resolved.group().is_none() && archive_resolves_to_playlist(app_state, &item, part))
    {
        return Err(WebPlayerRefusalDto::UnsupportedContainer);
    }
    let (mode, extension, file) = mode_file_extension(way, &facts, played_vid);
    let is_live = facts.is_live && archive.is_none();
    let player_item = PlayerItem { virtual_id: played_vid, item_type, extension, archive };
    Ok(Planned {
        made: match way {
            Way::Segments => Some(Made::Cut(player_item.clone())),
            Way::Repack => Some(Made::Repacked {
                item: player_item.clone(),
                audio: facts.audio,
                duration_secs: facts.duration_secs,
            }),
            Way::Direct | Way::SourceHls => None,
        },
        title: PlayerTitle::Playlist(player_item),
        mode,
        file,
        name,
        is_live,
        source,
        sources,
        fixed_source,
        record_codecs,
    })
}

/// The last seconds of a film show nothing any more, so a wish behind them begins at the start.
fn first_second(wanted: Option<u32>, duration_secs: Option<u32>) -> u32 {
    wanted.filter(|secs| duration_secs.is_none_or(|duration| *secs < duration)).unwrap_or_default()
}

/// Sound that a transport stream can carry and the browser plays goes along unchanged.
fn copies_sound(audio: Option<&str>, client: &WebPlayerClientDto) -> bool {
    audio.is_some_and(|name| matches!(name, "aac" | "ac3" | "eac3") && supports(&client.audio, Some(name)))
}

async fn plan_recording(
    app_state: &AppState,
    claims: Claims,
    id: &str,
    client: &WebPlayerClientDto,
) -> Result<Planned, WebPlayerRefusalDto> {
    let recording = RecordedTitle::open(app_state, claims, id, client).await?;
    Ok(Planned {
        mode: if recording.is_hls() { WebPlayerModeDto::Hls } else { WebPlayerModeDto::Direct },
        file: recording.entry_file(),
        name: recording.title().to_string(),
        is_live: false,
        made: None,
        title: PlayerTitle::Recording(Arc::new(recording)),
        source: None,
        sources: Vec::new(),
        fixed_source: false,
        record_codecs: None,
    })
}

async fn start_session(
    fingerprint: Fingerprint,
    State(app_state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    headers: HeaderMap,
    Json(request): Json<WebPlayerStartDto>,
) -> Response {
    if !api_user.user.player_features.web_player {
        return refuse(WebPlayerRefusalDto::FeatureDisabled);
    }
    let viewer =
        Viewer { user: &api_user.user, target: &api_user.target, claims: Some(api_user.claims.clone()), admin: None };
    start_for(&app_state, viewer, fingerprint, headers, request).await
}

/// The second a repacked film really starts at: a keyframe, often some seconds before the asked one.
async fn real_start(app_state: &Arc<AppState>, session_id: &str, asked: u32) -> u32 {
    let Some(segments) = app_state.player_sessions.segments(session_id).filter(|_| asked > 0) else {
        return asked;
    };
    // The page waits for this segment anyway. A failure reaches it with the playlist.
    let _ = timeout(FIRST_SEGMENT_PATIENCE, segments.ready()).await;
    segments
        .start_clock()
        .and_then(|clock| u32::try_from((clock + Duration::from_millis(500)).as_secs()).ok())
        .unwrap_or(asked)
}

/// The name in the token, empty without web authentication.
fn admin_name(admin: Option<&Extension<VerifiedClaims>>) -> String {
    admin.map(|Extension(VerifiedClaims(claims))| claims.username.clone()).unwrap_or_default()
}

/// Whether an administrator could open the lists an entry is played from right now.
async fn may_read_playlists(app_state: &Arc<AppState>, claims: Option<&Claims>) -> bool {
    match claims {
        Some(claims) => still_permits(app_state, claims, Permission::PlaylistRead).await,
        None => !is_web_auth_enabled(&app_state.app_config.config.load(), true),
    }
}

/// Plays an entry of a target for an administrator, who needs no user of that target.
pub(super) async fn start_playlist_session(
    fingerprint: Fingerprint,
    State(app_state): State<Arc<AppState>>,
    admin: Option<Extension<VerifiedClaims>>,
    headers: HeaderMap,
    Json(request): Json<PlaylistPlayerStartDto>,
) -> Response {
    let Some(target) = app_state.app_config.get_target_by_id(request.target_id) else {
        return refuse(WebPlayerRefusalDto::NotFound);
    };
    let viewer = Viewer {
        user: &create_api_proxy_user(&app_state),
        target: &target,
        admin: Some(admin_name(admin.as_ref())),
        claims: admin.map(|Extension(VerifiedClaims(claims))| claims),
    };
    start_for(&app_state, viewer, fingerprint, headers, request.start).await
}

/// Who a session is started for.
struct Viewer<'a> {
    user: &'a ProxyUserCredentials,
    target: &'a ConfigTarget,
    /// The sign-in, empty without web authentication.
    claims: Option<Claims>,
    /// Set when an administrator plays an entry of the target, see [`PlayerSession::admin`].
    admin: Option<String>,
}

#[allow(clippy::too_many_lines)]
async fn start_for(
    app_state: &Arc<AppState>,
    viewer: Viewer<'_>,
    fingerprint: Fingerprint,
    headers: HeaderMap,
    request: WebPlayerStartDto,
) -> Response {
    let Viewer { user, target, claims, admin } = viewer;
    let planned = match &request.title {
        WebPlayerTitleDto::VirtualId(virtual_id) => {
            plan_item(
                app_state,
                user,
                target,
                *virtual_id,
                None,
                &request.client,
                &SkippedSources { failed: &request.failed_sources, avoid: &request.avoid_sources },
            )
            .await
        }
        WebPlayerTitleDto::Archive(archive) => {
            plan_item(
                app_state,
                user,
                target,
                archive.virtual_id,
                Some(archive),
                &request.client,
                &SkippedSources { failed: &[], avoid: &[] },
            )
            .await
        }
        // An administrator plays entries of the playlist only.
        WebPlayerTitleDto::RecordingId(id) => match &claims {
            Some(claims) if admin.is_none() => plan_recording(app_state, claims.clone(), id, &request.client).await,
            _ => Err(WebPlayerRefusalDto::NotFound),
        },
    };
    let Planned { title, mode, file, name, is_live, made, source, sources, fixed_source, record_codecs } = match planned
    {
        Ok(planned) => planned,
        Err(refusal) => return refuse(refusal),
    };
    let session = PlayerSession {
        username: user.username.clone(),
        admin,
        claims: claims.map(Arc::new),
        target_id: target.id,
        title,
    };
    let replaces = request.replaces.as_deref();
    let Ok(session_id) = app_state.player_sessions.start(session, replaces, max_streams(app_state)) else {
        return refuse(WebPlayerRefusalDto::PlacesTaken);
    };
    // First of all, because a client that leaves now ends this function at the next await.
    watch_session(app_state, user.username.clone(), session_id.clone());
    if let Some(previous) = replaces.filter(|id| app_state.player_sessions.get(id).is_none()) {
        close_streams(app_state, &user.username, previous).await;
    }
    let mut part = None;
    match made {
        Some(Made::Cut(item)) => {
            let pace = if is_live { Pace::Live } else { Pace::Viewer };
            let source = open_stream(Arc::clone(app_state), session_id.clone(), item, fingerprint, headers);
            let on_codecs = codec_observer(Arc::clone(app_state), record_codecs);
            let segments = PlayerSegments::start(source, request.client, pace, FIRST_SEGMENT_PATIENCE, on_codecs);
            app_state.player_sessions.attach(&session_id, segments);
        }
        Some(Made::Repacked { item, audio, duration_secs }) => {
            let offset_secs = first_second(request.start_secs, duration_secs);
            let (length, told_length) = oneshot::channel();
            let source = open_repacked(RepackRequest {
                app_state: Arc::clone(app_state),
                session_id: session_id.clone(),
                item,
                fingerprint,
                headers,
                offset_secs,
                copies_sound: copies_sound(audio.as_deref(), &request.client),
                length,
            });
            let segments = PlayerSegments::start(source, request.client, Pace::Viewer, FIRST_SEGMENT_PATIENCE, None);
            app_state.player_sessions.attach(&session_id, segments);
            let duration_secs = match duration_secs {
                Some(known) => Some(known),
                None => timeout(LENGTH_PATIENCE, told_length).await.ok().and_then(Result::ok),
            };
            let offset_secs = real_start(app_state, &session_id, offset_secs).await;
            part = Some(WebPlayerPartDto { offset_secs, duration_secs });
        }
        None => {}
    }

    let config = app_state.app_config.config.load();
    let web_ui_path = config.web_ui.as_ref().and_then(|web_ui| web_ui.path.as_deref()).unwrap_or_default();
    let mut response = Json(WebPlayerSessionDto {
        url: concat_path_leading_slash(web_ui_path, &format!("{PLAYER_STREAM_PATH}/{session_id}/{file}")),
        session_id,
        mode,
        title: name,
        is_live,
        heartbeat_secs: PLAYER_HEARTBEAT_SECS,
        part,
        source,
        sources,
        fixed_source,
    })
    .into_response();
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    response
}

/// Opens the stream of the title for the cutter.
async fn open_stream(
    app_state: Arc<AppState>,
    session_id: String,
    item: PlayerItem,
    fingerprint: Fingerprint,
    headers: HeaderMap,
) -> Result<(Body, SoundConversion), WebPlayerRefusalDto> {
    let session = app_state.player_sessions.get(&session_id).ok_or(WebPlayerRefusalDto::SourceFailed)?;
    let connection = OwnConnection::open(&app_state.connection_manager, &app_state.player_sessions, &session_id).await;
    let fingerprint = connection.identify(fingerprint);
    let response = open_title(&app_state, &session_id, &session, &item, fingerprint, &headers, false)
        .await
        .map_err(|_| WebPlayerRefusalDto::SourceFailed)?;
    if !response.status().is_success() {
        debug!("Web player got status {} for {}", response.status(), item.virtual_id);
        return Err(WebPlayerRefusalDto::SourceFailed);
    }
    let max = allowed_conversions(&app_state).await;
    let gate = Arc::clone(&app_state.player_sessions.conversions);
    Ok((connection.carry(response.into_body()), SoundConversion { gate, max }))
}

/// Frees the place and the provider connection of a page that vanished without a stop. After a stop it closes what a
/// request that was still opening left behind.
fn watch_session(app_state: &Arc<AppState>, username: String, session_id: String) {
    let app_state = Arc::clone(app_state);
    tokio::spawn(async move {
        let sessions = Arc::clone(&app_state.player_sessions);
        if sessions.wait_until_abandoned(session_id.clone()).await.is_some() {
            debug!("Web player of {username} stopped reporting, its stream ends");
        }
        close_streams(&app_state, &username, &session_id).await;
    });
}

/// Ends every stream and playback session opened under the session id, which is the identity of its connections.
async fn close_streams(app_state: &AppState, username: &str, session_id: &str) {
    // Archives put their kind in front of the identity.
    let identities = ["", "catchup|", "m3u-catchup|"].map(|kind| format!("{kind}tp:{session_id}"));
    for stream in app_state.active_users.user_streams(username).await {
        if stream
            .session_token
            .as_deref()
            .is_some_and(|token| identities.iter().any(|identity| token.starts_with(identity)))
        {
            kick_stream(app_state, &stream, 0, StreamEndedReason::Stopped).await;
        }
    }
    for identity in &identities {
        for token in app_state.active_users.session_tokens_with_prefix(username, identity).await {
            terminate_session_token(app_state, username, &token).await;
        }
    }
    OwnConnection::wait_until_closed(&app_state.player_sessions, session_id).await;
}

async fn keep_session(
    State(app_state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Path(id): Path<String>,
) -> StatusCode {
    keep_for(&app_state, &api_user.user.username, None, &id).await
}

pub(super) async fn keep_playlist_session(
    State(app_state): State<Arc<AppState>>,
    admin: Option<Extension<VerifiedClaims>>,
    Path(id): Path<String>,
) -> StatusCode {
    keep_for(&app_state, &create_api_proxy_user(&app_state).username, Some(&admin_name(admin.as_ref())), &id).await
}

async fn keep_for(app_state: &Arc<AppState>, username: &str, admin: Option<&str>, id: &str) -> StatusCode {
    if !app_state.player_sessions.touch(id, username, admin) {
        return StatusCode::NOT_FOUND;
    }
    let Some(session) = app_state.player_sessions.get(id) else {
        return StatusCode::NOT_FOUND;
    };
    // The rights of the user or the playlist may have changed since the start.
    let allowed = match (&session.title, session_owner(app_state, &session).await) {
        (PlayerTitle::Playlist(item), Some((user, target))) => {
            visible_title(app_state, &user, &target, item.virtual_id).await.is_some()
        }
        (PlayerTitle::Recording(recording), Some(_)) => recording.may_be_watched(app_state).await,
        (_, None) => false,
    };
    if allowed {
        return StatusCode::NO_CONTENT;
    }
    if app_state.player_sessions.stop(id, username, admin).is_some() {
        close_streams(app_state, username, id).await;
    }
    StatusCode::NOT_FOUND
}

async fn stop_session(
    State(app_state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Path(id): Path<String>,
) -> StatusCode {
    stop_for(&app_state, &api_user.user.username, None, &id).await
}

pub(super) async fn stop_playlist_session(
    State(app_state): State<Arc<AppState>>,
    admin: Option<Extension<VerifiedClaims>>,
    Path(id): Path<String>,
) -> StatusCode {
    stop_for(&app_state, &create_api_proxy_user(&app_state).username, Some(&admin_name(admin.as_ref())), &id).await
}

async fn stop_for(app_state: &Arc<AppState>, username: &str, admin: Option<&str>, id: &str) -> StatusCode {
    if app_state.player_sessions.stop(id, username, admin).is_some() {
        close_streams(app_state, username, id).await;
    }
    StatusCode::NO_CONTENT
}

/// The user and target of a session as they are configured now. `None` when the sign-in behind it no longer counts.
async fn session_owner(
    app_state: &Arc<AppState>,
    session: &PlayerSession,
) -> Option<(Arc<ProxyUserCredentials>, Arc<ConfigTarget>)> {
    if session.admin.is_some() {
        if !may_read_playlists(app_state, session.claims.as_deref()).await {
            return None;
        }
        let target = app_state.app_config.get_target_by_id(session.target_id)?;
        return Some((Arc::new(create_api_proxy_user(app_state)), without_redirect(target)));
    }
    if !sign_in_counts(app_state, session.claims.as_deref()?).await {
        return None;
    }
    let (user, target) = app_state.app_config.get_target_for_username(&session.username)?;
    if target.id != session.target_id
        || !user.player_features.web_player
        || user.permission_denied(&app_state.app_config)
    {
        return None;
    }
    // The browser cannot follow a redirect to the provider, whatever the user or the target asks for.
    let mut player_user = ProxyUserCredentials::clone(&user);
    player_user.proxy = ProxyType::Reverse(None);
    player_user.proxy_by_network.clear();
    Some((Arc::new(player_user), without_redirect(target)))
}

/// The target as the web player uses it, where every title goes through the server.
fn without_redirect(mut target: Arc<ConfigTarget>) -> Arc<ConfigTarget> {
    if target.options.as_ref().is_some_and(|options| options.force_redirect.is_some()) {
        if let Some(options) = Arc::make_mut(&mut target).options.as_mut() {
            options.force_redirect = None;
        }
    }
    target
}

fn stream_context(item_type: PlaylistItemType) -> ApiStreamContext {
    match XtreamCluster::from(item_type) {
        XtreamCluster::Video => ApiStreamContext::Movie,
        XtreamCluster::Series => ApiStreamContext::Series,
        XtreamCluster::Live => ApiStreamContext::Live,
    }
}

/// Requests the title like a player of the user would, under the identity of the session.
pub(super) async fn open_title(
    app_state: &Arc<AppState>,
    session_id: &str,
    session: &PlayerSession,
    item: &PlayerItem,
    fingerprint: Fingerprint,
    headers: &HeaderMap,
    is_head: bool,
) -> Result<Response, StatusCode> {
    let (user, target) = session_owner(app_state, session).await.ok_or(StatusCode::FORBIDDEN)?;
    let user = app_state.check_network_access(&user, &fingerprint).map_err(|_| StatusCode::FORBIDDEN)?;
    let fingerprint = fingerprint.with_tp_session_id(Some(Arc::from(session_id)));
    let stream_id = format!("{}.{}", item.virtual_id, item.extension);
    let (context, action_path) = match &item.archive {
        Some(archive) => (ApiStreamContext::Timeshift, archive.path.as_str()),
        None => (stream_context(item.item_type), ""),
    };
    let mut request = ApiStreamRequest::from(context, "", "", &stream_id, action_path);
    request.own_archive = item.archive.as_ref().map(|archive| archive.utc_path.as_str());
    let headers = &source_headers(headers);
    Ok(if target.has_output(TargetType::Xtream) {
        xtream_player_api_stream(
            &fingerprint,
            headers,
            app_state,
            &UserApiRequest::default(),
            request,
            Some((user, target)),
            is_head,
        )
        .await
        .into_response()
    } else {
        m3u_api_stream(user, target, &fingerprint, headers, app_state, request, None, is_head).await.into_response()
    })
}

/// Whether the session title is one member of a group with more than one member, without an archive.
async fn session_is_fixed_member(app_state: &Arc<AppState>, session: &PlayerSession) -> bool {
    let PlayerTitle::Playlist(item) = &session.title else { return false };
    if item.archive.is_some() {
        return false;
    }
    let Some(target) = app_state.app_config.get_target_by_id(session.target_id) else { return false };
    matches!(
        classify_virtual_id(&app_state.app_config, &app_state.playlists, &target, VirtualId::new(item.virtual_id))
            .await,
        ResolvedStreamTarget::Member { group, index }
            if group.members.len() > 1
                && group.members.get(index).is_some_and(|member| member.member_vid.get() == item.virtual_id)
    )
}

/// The first playlist waits for a segment. Its error is that of a refused start.
async fn segment_response(segments: &PlayerSegments, file: &str, is_head: bool) -> Response {
    let private = (header::CACHE_CONTROL, "private, no-store");
    if file.ends_with(HLS_EXT) {
        if let Err(refusal) = segments.ready().await {
            return refuse(refusal);
        }
        return ([(header::CONTENT_TYPE, "application/vnd.apple.mpegurl"), private], segments.playlist())
            .into_response();
    }
    if is_head {
        // A HEAD request hands no data out, so it must not count as taken.
        return segments.peek_segment(file).map_or_else(
            || StatusCode::NOT_FOUND.into_response(),
            |data| {
                let mut response = Body::empty().into_response();
                response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("video/mp2t"));
                response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
                if let Ok(length) = HeaderValue::from_str(&data.len().to_string()) {
                    response.headers_mut().insert(header::CONTENT_LENGTH, length);
                }
                response
            },
        );
    }
    segments.segment(file).map_or_else(
        || StatusCode::NOT_FOUND.into_response(),
        |data| ([(header::CONTENT_TYPE, "video/mp2t"), private], data).into_response(),
    )
}

async fn play(
    fingerprint: Fingerprint,
    method: Method,
    State(app_state): State<Arc<AppState>>,
    Path((id, file)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some(session) = app_state.player_sessions.get(&id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let is_head = method == Method::HEAD;
    let mut response = match (&session.title, app_state.player_sessions.segments(&id)) {
        (PlayerTitle::Playlist(item), None) => {
            let fixed_member = session_is_fixed_member(&app_state, &session).await;
            match open_title(&app_state, &id, &session, item, fingerprint, &headers, is_head).await {
                // A stop that came while the source was opened found nothing to close.
                Ok(response) if app_state.player_sessions.get(&id).is_none() => {
                    drop(response);
                    close_streams(&app_state, &session.username, &id).await;
                    StatusCode::NOT_FOUND.into_response()
                }
                Ok(response) if fixed_member && !response.status().is_success() => {
                    refuse(WebPlayerRefusalDto::SourceFailed)
                }
                Ok(response) => response,
                Err(status) => status.into_response(),
            }
        }
        (title, segments) => {
            let allowed = session_owner(&app_state, &session)
                .await
                .is_some_and(|(user, _)| app_state.check_network_access(&user, &fingerprint).is_ok());
            if !allowed {
                return StatusCode::FORBIDDEN.into_response();
            }
            match (title, segments) {
                (_, Some(segments)) => segment_response(&segments, &file, is_head).await,
                (PlayerTitle::Recording(recording), None) => {
                    if !recording.may_be_watched(&app_state).await {
                        return StatusCode::NOT_FOUND.into_response();
                    }
                    recording.respond(&app_state, &file, &headers, is_head).await
                }
                (PlayerTitle::Playlist(_), None) => StatusCode::NOT_FOUND.into_response(),
            }
        }
    };
    response.headers_mut().insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_redirecting_target_does_not_redirect_the_web_player() {
        let options = shared::model::ConfigTargetOptions {
            force_redirect: Some(shared::model::ClusterFlags::all()),
            ..Default::default()
        };
        let mut target = ConfigTarget::from(&shared::model::ConfigTargetDto::default());
        target.options = Some(options);
        let target = Arc::new(target);
        assert!(target.is_force_redirect(PlaylistItemType::Live));
        assert!(!without_redirect(Arc::clone(&target)).is_force_redirect(PlaylistItemType::Live));
        assert!(target.is_force_redirect(PlaylistItemType::Live));
    }

    fn client() -> WebPlayerClientDto {
        let list = |names: &[&str]| names.iter().map(ToString::to_string).collect();
        WebPlayerClientDto {
            hls: true,
            containers: list(&["mp4", "webm"]),
            video: list(&["h264"]),
            audio: list(&["aac"]),
        }
    }

    fn movie(container: &str, video: Option<&str>, audio: Option<&str>) -> TitleFacts {
        TitleFacts {
            container: Some(container.to_string()),
            video: video.map(str::to_string),
            audio: audio.map(str::to_string),
            ..TitleFacts::default()
        }
    }

    #[test]
    fn a_file_plays_directly_when_container_and_codecs_fit() {
        for container in ["mp4", "m4v", "mov", "webm"] {
            assert_eq!(decide(&movie(container, None, None), &client()), Ok(Way::Direct), "{container}");
        }
        assert_eq!(decide(&movie("mp4", Some("h264"), Some("aac")), &client()), Ok(Way::Direct));
        let refused = |facts| decide(&facts, &client()).expect_err("refused");
        assert_eq!(refused(movie("mp4", Some("hevc"), None)), WebPlayerRefusalDto::UnsupportedVideo);
        assert_eq!(refused(movie("mkv", Some("hevc"), None)), WebPlayerRefusalDto::UnsupportedVideo);
    }

    #[test]
    fn a_film_the_browser_cannot_open_is_repacked() {
        for (container, video, audio) in [
            ("mkv", None, None),
            ("mkv", Some("h264"), Some("dts")),
            ("avi", Some("h264"), Some("aac")),
            ("mp4", Some("h264"), Some("eac3")),
        ] {
            assert_eq!(decide(&movie(container, video, audio), &client()), Ok(Way::Repack), "{container} {audio:?}");
        }
        assert_eq!(decide(&TitleFacts::default(), &client()), Ok(Way::Repack), "nothing is known");

        let refused = |facts, client: &WebPlayerClientDto| decide(&facts, client).expect_err("refused");
        let without_hls = WebPlayerClientDto { hls: false, ..client() };
        assert_eq!(refused(movie("mkv", None, None), &without_hls), WebPlayerRefusalDto::UnsupportedContainer);
        assert_eq!(
            refused(movie("mp4", Some("h264"), Some("eac3")), &without_hls),
            WebPlayerRefusalDto::UnsupportedAudio
        );
        let old_picture = WebPlayerClientDto { video: vec!["mpeg4".to_string()], ..client() };
        assert_eq!(
            refused(movie("avi", Some("mpeg4"), None), &old_picture),
            WebPlayerRefusalDto::UnsupportedContainer,
            "a transport stream does not carry it"
        );
    }

    #[test]
    fn a_film_begins_inside_its_length() {
        assert_eq!(first_second(None, Some(100)), 0);
        assert_eq!(first_second(Some(99), Some(100)), 99);
        assert_eq!(first_second(Some(100), Some(100)), 0);
        assert_eq!(first_second(Some(100), None), 100);
    }

    #[test]
    fn sound_goes_along_when_the_browser_takes_it() {
        let list = |names: &[&str]| names.iter().map(ToString::to_string).collect();
        let client = WebPlayerClientDto { audio: list(&["aac", "ac3", "flac"]), ..client() };
        assert!(copies_sound(Some("aac"), &client));
        assert!(copies_sound(Some("ac3"), &client));
        assert!(!copies_sound(Some("eac3"), &client), "not played");
        assert!(!copies_sound(Some("flac"), &client), "not carried by a transport stream");
        assert!(!copies_sound(None, &client), "unknown");
    }

    #[test]
    fn a_channel_needs_a_browser_with_hls() {
        let without = WebPlayerClientDto { hls: false, ..client() };
        for (has_hls, way) in [(true, Way::SourceHls), (false, Way::Segments)] {
            let channel = TitleFacts { is_live: true, has_hls, ..TitleFacts::default() };
            assert_eq!(decide(&channel, &client()), Ok(way));
            assert_eq!(decide(&channel, &without), Err(WebPlayerRefusalDto::UnsupportedContainer));
        }
    }

    #[test]
    fn only_the_sound_of_a_transport_stream_can_be_converted() {
        let channel =
            |has_hls, video: &str| TitleFacts { is_live: true, has_hls, ..movie("ts", Some(video), Some("ac3")) };
        assert_eq!(decide(&channel(false, "h264"), &client()), Ok(Way::Segments));
        assert_eq!(decide(&channel(true, "h264"), &client()), Err(WebPlayerRefusalDto::UnsupportedAudio));
        assert_eq!(decide(&channel(false, "hevc"), &client()), Err(WebPlayerRefusalDto::UnsupportedVideo));
    }

    #[test]
    fn an_archive_is_asked_for_in_full_minutes() {
        let start = 1_700_000_000; // 2023-11-14 22:13:20 UTC
        let now = start + 7200;
        let path = |start_ts, duration_secs, shift: &str| {
            let archive = WebPlayerArchiveDto { virtual_id: 7, start_ts, duration_secs };
            archive_part(&archive, now, &parse_timeshift(Some(shift))).map(|part| part.path)
        };
        assert_eq!(path(start, 3600, "").as_deref(), Some("61/2023-11-14:22-13"), "reaches the last second");
        assert_eq!(path(start - 20, 3600, "").as_deref(), Some("60/2023-11-14:22-13"));
        assert_eq!(path(start - 20, 1, "").as_deref(), Some("1/2023-11-14:22-13"));
        assert_eq!(path(start, 3600, "+1:00").as_deref(), Some("61/2023-11-14:23-13"), "as in the guide");
        let ahead = WebPlayerArchiveDto { virtual_id: 7, start_ts: start, duration_secs: 3600 };
        let part = archive_part(&ahead, now, &parse_timeshift(Some("+1:00"))).expect("over");
        assert_eq!(part.utc_path, "61/2023-11-14:22-13", "the moment itself does not move");
        assert_eq!(path(now, 60, ""), None, "not shown yet");
        assert_eq!(path(-1, 60, ""), None);
        assert_eq!(path(start, 0, ""), None);
        assert_eq!(path(start, MAX_ARCHIVE_SECS + 1, ""), None);
    }

    #[test]
    fn codec_names_come_from_the_stored_probe() {
        let probed: Arc<str> = Arc::from(r#"{"codec_name":"H264","width":1280}"#);
        assert_eq!(codec_name(Some(&probed)), Some("h264".to_string()));
        for unusable in ["", "[]", r#"{"codec_name":""}"#, "h264"] {
            assert_eq!(codec_name(Some(&Arc::from(unusable))), None, "{unusable}");
        }
        assert_eq!(codec_name(None), None);
    }

    #[tokio::test]
    async fn a_recording_session_carries_the_recording_title() {
        use crate::{
            api::model::{create_test_app_state, RecordingTask},
            model::{Config, RecordingConfig, VideoConfig},
        };
        use shared::model::{
            Permission, RecordingConfigDto, RecordingKind, RecordingMetadata, RecordingOwner, RecordingSource,
            RecordingVisibility, RoleSet, UserId, CURRENT_PERMISSION_SCHEMA_VERSION,
        };

        let dir = tempfile::TempDir::new().unwrap();
        let recording = RecordingConfig::from(&RecordingConfigDto {
            enabled: true,
            directory: Some(dir.path().to_str().unwrap().to_string()),
            ..Default::default()
        });
        let make_task = |id: &str, program_title: Option<&str>| {
            let mut metadata = RecordingMetadata::new_live(
                RecordingOwner::User(UserId::from("ann")),
                RecordingVisibility::Private,
                RecordingSource::new("target", "42", "provider"),
                1000,
                2000,
                0,
                0,
            );
            metadata.program_title = program_title.map(str::to_string);
            let mut task = RecordingTask::new(
                RecordingKind::Live,
                "https://example.com/live",
                id,
                &recording,
                Some(Arc::from("provider")),
                recording.priority,
                metadata,
            )
            .expect("valid task");
            task.uuid = id.to_string();
            task.recording.relative_path = Some(id.to_string());
            task
        };

        let tasks = [make_task("news.mp4", Some("  Evening News  ")), make_task("film.mp4", Some("   "))];
        let state = create_test_app_state(Config {
            video: Some(VideoConfig { extensions: Vec::new(), web_search: None, recording: Some(recording) }),
            ..Config::default()
        });
        state.recording.queue.finished.write().await.extend(tasks);
        tokio::fs::write(dir.path().join("news.mp4"), b"0123456789").await.unwrap();
        tokio::fs::write(dir.path().join("film.mp4"), b"0123456789").await.unwrap();

        let claims = Claims {
            username: "ann".to_string(),
            iss: "tuliprox".to_string(),
            iat: 0,
            exp: 0,
            roles: RoleSet::new(),
            permissions: Permission::RecordingRead.into(),
            pwd_version: 0,
            subject_id: Some(UserId::from("ann")),
            permission_schema_version: CURRENT_PERMISSION_SCHEMA_VERSION,
            opened_by: None,
        };

        let titled = plan_recording(&state, claims.clone(), "news.mp4", &client()).await.expect("planned");
        assert_eq!(titled.name, "Evening News");

        let fallback = plan_recording(&state, claims, "film.mp4", &client()).await.expect("planned");
        assert_eq!(fallback.name, "film.mp4");
    }

    fn group_member(
        vid: u32,
        input: &str,
        stream_id: &str,
        video: Option<&str>,
        probed_ts: Option<i64>,
    ) -> tuliprox_repository::GroupMember {
        use shared::model::{LiveStreamProperties, StreamProperties};
        tuliprox_repository::GroupMember {
            member_vid: VirtualId::new(vid),
            input_name: Arc::from(input),
            provider_id: vid,
            input_stream_id: Arc::from(stream_id),
            url: Arc::from(format!("http://{input}/live/{stream_id}.m3u8")),
            item_type: PlaylistItemType::LiveHls,
            cluster: XtreamCluster::Live,
            title: Arc::from("ZDF HD"),
            archive: None,
            epg_channel_id: None,
            additional_properties: video.map(|video| {
                StreamProperties::Live(Box::new(LiveStreamProperties {
                    video: Some(Arc::from(format!(r#"{{"codec_name":"{video}"}}"#))),
                    audio: Some(Arc::from(r#"{"codec_name":"aac"}"#)),
                    last_probed_timestamp: probed_ts.map(|ts| ts + 1_000_000),
                    last_success_timestamp: probed_ts,
                    ..LiveStreamProperties::default()
                }))
            }),
            input_url: Arc::from(""),
            upstream_user_agent: None,
            group: None,
        }
    }

    fn group_of(members: Vec<tuliprox_repository::GroupMember>) -> FailoverGroupRecord {
        FailoverGroupRecord {
            group_vid: VirtualId::new(100),
            key: Arc::from("zdf hd"),
            origin: shared::model::FailoverGroupOrigin::Auto,
            policy: shared::model::FailoverGroupPolicy::Priority,
            members,
            orphaned: Vec::new(),
        }
    }

    fn codec_state(dir: &std::path::Path) -> Arc<AppState> {
        use crate::{api::model::create_test_app_state, model::Config};
        create_test_app_state(Config { storage_dir: dir.to_string_lossy().into_owned(), ..Config::default() })
    }

    async fn remember(state: &AppState, input: &str, stream_id: &str, video: &str, audio: &str, seen_at: u64) {
        tuliprox_repository::store_stream_codecs(
            &state.app_config,
            input,
            stream_id,
            vec![video.to_string()],
            vec![audio.to_string()],
            seen_at,
        )
        .await;
    }

    async fn planned_group(
        state: &AppState,
        group: &FailoverGroupRecord,
        client: &WebPlayerClientDto,
        failed: &[u32],
        avoid: &[u32],
    ) -> Result<(u32, Option<u32>), WebPlayerRefusalDto> {
        plan_group_live(state, 1, group, client, failed, avoid)
            .await
            .map(|chosen| (chosen.played_vid, chosen.member_vid))
    }

    #[tokio::test]
    async fn a_stored_hevc_member_is_skipped_for_a_client_without_hevc() {
        let dir = tempfile::TempDir::new().unwrap();
        let state = codec_state(dir.path());
        let group =
            group_of(vec![group_member(101, "solis", "1", None, None), group_member(102, "xandar", "2", None, None)]);
        remember(&state, "solis", "1", "hevc", "aac", unix_now()).await;

        assert_eq!(planned_group(&state, &group, &client(), &[], &[]).await, Ok((102, Some(102))));
    }

    #[tokio::test]
    async fn a_stored_hevc_member_plays_as_today_for_a_client_with_hevc() {
        let dir = tempfile::TempDir::new().unwrap();
        let state = codec_state(dir.path());
        let group =
            group_of(vec![group_member(101, "solis", "1", None, None), group_member(102, "xandar", "2", None, None)]);
        remember(&state, "solis", "1", "hevc", "aac", unix_now()).await;
        let hevc_client = WebPlayerClientDto { video: vec!["h264".to_string(), "hevc".to_string()], ..client() };

        assert_eq!(planned_group(&state, &group, &hevc_client, &[], &[]).await, Ok((100, None)));
    }

    #[tokio::test]
    async fn a_newer_probe_beats_stored_codecs_and_a_newer_stored_entry_beats_the_probe() {
        let dir = tempfile::TempDir::new().unwrap();
        let state = codec_state(dir.path());
        let now = unix_now();
        let now_i64 = i64::try_from(now).expect("timestamp");
        // Probe (h264, now) is newer than the stored entry (hevc, an hour ago): the group plays as such.
        let group = group_of(vec![
            group_member(101, "solis", "1", Some("h264"), Some(now_i64)),
            group_member(102, "xandar", "2", None, None),
        ]);
        remember(&state, "solis", "1", "hevc", "aac", now - 3600).await;
        assert_eq!(planned_group(&state, &group, &client(), &[], &[]).await, Ok((100, None)));

        // Stored entry (h264, now) is newer than the probe (hevc, an hour ago): the group plays as such too.
        let group = group_of(vec![
            group_member(101, "solis", "1", Some("hevc"), Some(now_i64 - 3600)),
            group_member(102, "xandar", "2", None, None),
        ]);
        remember(&state, "solis", "1", "h264", "aac", now).await;
        assert_eq!(planned_group(&state, &group, &client(), &[], &[]).await, Ok((100, None)));
    }

    #[tokio::test]
    async fn all_members_excluded_by_stored_codecs_replans_without_failed_sources_only() {
        let dir = tempfile::TempDir::new().unwrap();
        let state = codec_state(dir.path());
        let group =
            group_of(vec![group_member(101, "solis", "1", None, None), group_member(102, "xandar", "2", None, None)]);
        let now = unix_now();
        remember(&state, "solis", "1", "hevc", "aac", now).await;
        remember(&state, "xandar", "2", "hevc", "aac", now).await;

        // A new start tries again without the remembered codecs, as before.
        assert_eq!(planned_group(&state, &group, &client(), &[], &[]).await, Ok((100, None)));
        // With a failed source the refusal stands.
        assert_eq!(
            planned_group(&state, &group, &client(), &[102], &[]).await,
            Err(WebPlayerRefusalDto::UnsupportedVideo)
        );
    }

    #[tokio::test]
    async fn avoid_sources_skip_members_like_stored_codecs_without_counting_as_failed() {
        let dir = tempfile::TempDir::new().unwrap();
        let state = codec_state(dir.path());
        let group =
            group_of(vec![group_member(101, "solis", "1", None, None), group_member(102, "xandar", "2", None, None)]);

        assert_eq!(planned_group(&state, &group, &client(), &[], &[101]).await, Ok((102, Some(102))));
        assert_eq!(planned_group(&state, &group, &client(), &[], &[101, 102]).await, Ok((100, None)));
        assert_eq!(
            planned_group(&state, &group, &client(), &[102], &[101]).await,
            Err(WebPlayerRefusalDto::SourceFailed)
        );
    }

    #[tokio::test]
    async fn stored_sound_alone_does_not_exclude_a_transport_stream() {
        let dir = tempfile::TempDir::new().unwrap();
        let state = codec_state(dir.path());
        let mut first = group_member(101, "solis", "1", None, None);
        first.item_type = PlaylistItemType::Live;
        first.url = Arc::from("http://solis/live/1.ts");
        let mut second = group_member(102, "xandar", "2", None, None);
        second.item_type = PlaylistItemType::Live;
        second.url = Arc::from("http://xandar/live/2.ts");
        let group = group_of(vec![first, second]);
        // The sound of a transport stream is judged when it runs (and converted), so ac3 stored here excludes nothing.
        remember(&state, "solis", "1", "h264", "ac3", unix_now()).await;

        assert_eq!(planned_group(&state, &group, &client(), &[], &[]).await, Ok((100, None)));
    }
}
