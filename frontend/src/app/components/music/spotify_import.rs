use super::{
    cards::CoverImage,
    model::{format_duration_secs, COVER_SIZE_SMALL},
};
use crate::{
    app::components::{input::Input, CollapsePanel, CustomDialog, LoadingIndicator, ProgressIndicator, TextButton},
    hooks::use_service_context,
    i18n::use_translation,
    services::MusicImportError,
};
use gloo_timers::callback::Timeout;
use shared::model::{MusicSpotifyImportRequestDto, MusicSpotifyImportResponseDto, MusicSpotifyMissingDto};
use std::rc::Rc;
use wasm_bindgen_futures::JsFuture;
use yew::{platform::spawn_local, prelude::*};

/// The client-side verdict on a pasted Spotify link. Mirrors the
/// server parser so the inline hint names the same problem; the
/// server answer stays authoritative.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpotifyLinkCheck {
    Valid,
    InvalidLink,
    InvalidId,
    UnsupportedKind,
}

/// Checks a pasted link against the forms the import accepts:
/// open.spotify.com playlist and album URLs (optional intl and
/// embed segments, query string and fragment allowed) and the
/// matching spotify URIs.
pub fn check_spotify_link(input: &str) -> SpotifyLinkCheck {
    let input = input.trim();
    if input.is_empty() {
        return SpotifyLinkCheck::InvalidLink;
    }
    if input.get(..8).is_some_and(|head| head.eq_ignore_ascii_case("spotify:")) {
        return check_spotify_uri(&input[8..]);
    }
    check_spotify_url(input)
}

fn check_spotify_uri(rest: &str) -> SpotifyLinkCheck {
    let mut parts = rest.split(':');
    let Some(kind_text) = parts.next() else {
        return SpotifyLinkCheck::InvalidLink;
    };
    let Some(id_text) = parts.next() else {
        return SpotifyLinkCheck::InvalidLink;
    };
    if parts.next().is_some() {
        return SpotifyLinkCheck::InvalidLink;
    }
    if let Some(check) = check_kind(kind_text) {
        return check;
    }
    let id = id_text.split(['?', '#']).next().unwrap_or_default();
    check_id(id)
}

fn check_spotify_url(input: &str) -> SpotifyLinkCheck {
    if !input.get(..8).is_some_and(|head| head.eq_ignore_ascii_case("https://")) {
        return SpotifyLinkCheck::InvalidLink;
    }
    let rest = &input[8..];
    let Some(host_end) = rest.find('/') else {
        return SpotifyLinkCheck::InvalidLink;
    };
    if !rest[..host_end].eq_ignore_ascii_case("open.spotify.com") {
        return SpotifyLinkCheck::InvalidLink;
    }
    let path = &rest[host_end..];
    let path_end = path.find(['?', '#']).unwrap_or(path.len());
    let segments: Vec<&str> = path[..path_end].split('/').filter(|segment| !segment.is_empty()).collect();
    let mut rest_segments = segments.as_slice();
    if rest_segments.first().is_some_and(|segment| is_intl_segment(segment)) {
        rest_segments = &rest_segments[1..];
    }
    if rest_segments.first().is_some_and(|segment| *segment == "embed") {
        rest_segments = &rest_segments[1..];
    }
    let &[kind_text, id] = rest_segments else {
        if segments.iter().any(|segment| *segment == "playlist" || *segment == "album") {
            return SpotifyLinkCheck::InvalidLink;
        }
        return SpotifyLinkCheck::UnsupportedKind;
    };
    if let Some(check) = check_kind(kind_text) {
        return check;
    }
    check_id(id)
}

/// Returns the failure for a kind segment, or none for a playlist
/// or album segment.
fn check_kind(text: &str) -> Option<SpotifyLinkCheck> {
    if text.eq_ignore_ascii_case("playlist") || text.eq_ignore_ascii_case("album") {
        None
    } else {
        Some(SpotifyLinkCheck::UnsupportedKind)
    }
}

fn is_intl_segment(segment: &str) -> bool {
    let bytes = segment.as_bytes();
    bytes.len() == 7
        && bytes[..4].eq_ignore_ascii_case(b"intl")
        && bytes[4] == b'-'
        && bytes[5].is_ascii_alphabetic()
        && bytes[6].is_ascii_alphabetic()
}

fn check_id(id: &str) -> SpotifyLinkCheck {
    if id.len() == 22 && id.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        SpotifyLinkCheck::Valid
    } else {
        SpotifyLinkCheck::InvalidId
    }
}

/// The i18n key of the message for one import error code. Unknown
/// codes fall back to the generic message, so a new server code
/// never shows raw on screen.
pub fn spotify_import_error_key(code: &str) -> &'static str {
    match code {
        "invalid_link" => "LABEL.MUSIC_IMPORT_ERROR_INVALID_LINK",
        "invalid_id" => "LABEL.MUSIC_IMPORT_ERROR_INVALID_ID",
        "unsupported_kind" => "LABEL.MUSIC_IMPORT_ERROR_UNSUPPORTED_KIND",
        "rate_limited" => "LABEL.MUSIC_IMPORT_ERROR_RATE_LIMITED",
        "upstream" => "LABEL.MUSIC_IMPORT_ERROR_UPSTREAM",
        "too_large" => "LABEL.MUSIC_IMPORT_ERROR_TOO_LARGE",
        "schema_changed" => "LABEL.MUSIC_IMPORT_ERROR_SCHEMA_CHANGED",
        "import_destination_mismatch" => "LABEL.MUSIC_IMPORT_DESTINATION_MISMATCH",
        "playlist_superseded" => "LABEL.MUSIC_IMPORT_PLAYLIST_CHANGED",
        _ => "LABEL.MUSIC_IMPORT_ERROR_GENERIC",
    }
}

/// Formats a wait in seconds as `m:ss`, or `h:mm:ss` from one hour.
pub fn format_countdown(secs: u64) -> String { format_duration_secs(Some(secs)) }

/// The countdown value one second later: one step down, floored
/// at zero so a finished countdown stays finished.
pub fn countdown_after_tick(value: u64) -> u64 { value.saturating_sub(1) }

/// Formats a source duration given in milliseconds as `m:ss`
/// (rounded to the nearest second). An unknown duration stays empty.
pub fn format_missing_duration(duration_ms: Option<u64>) -> String {
    match duration_ms {
        Some(ms) => format_duration_secs(Some(ms.saturating_add(500) / 1_000)),
        None => String::new(),
    }
}

/// The title of one import result section with its track count.
fn import_section_title(label: &str, count: usize) -> String { format!("{label} ({count})") }

/// The clipboard text of the missing tracks: one line per track,
/// `Artist - Title (m:ss)`, with the parts dropped when unknown.
pub fn missing_copy_text(missing: &[MusicSpotifyMissingDto]) -> String {
    missing.iter().map(missing_copy_line).collect::<Vec<_>>().join("\n")
}

fn missing_copy_line(track: &MusicSpotifyMissingDto) -> String {
    let artists = track.artists.join(", ");
    let mut line = if artists.is_empty() { track.title.clone() } else { format!("{artists} - {}", track.title) };
    let duration = format_missing_duration(track.duration_ms);
    if !duration.is_empty() {
        line.push_str(&format!(" ({duration})"));
    }
    line
}

/// Copies text to the clipboard through the browser clipboard API.
async fn copy_text_to_clipboard(text: &str) -> Result<(), ()> {
    let window = web_sys::window().ok_or(())?;
    let clipboard = window.navigator().clipboard();
    JsFuture::from(clipboard.write_text(text)).await.map_err(|_| ()).map(|_| ())
}

/// Whether a preview no longer belongs to the link in the input:
/// without a previewed link, or after the input drifted away from
/// the link the preview fetched (padding aside).
pub fn import_preview_stale(preview_link: Option<&str>, current_link: &str) -> bool {
    preview_link.is_none_or(|link| link != current_link.trim())
}

/// The link a save sends: the previewed link, only while it still
/// matches the input. A save after an edit sends nothing until a
/// new preview of the current link succeeds.
pub fn import_save_link(preview_link: Option<&str>, current_link: &str) -> Option<String> {
    preview_link.filter(|link| *link == current_link.trim()).map(str::to_string)
}

/// The revision a save sends for its destination: the one the
/// preview bound when it fetched, so a playlist edit landing
/// while the dialog was open answers 409 `playlist_superseded`
/// instead of being overwritten by the refreshed revision. The
/// outer option is the binding itself; without a preview the
/// live revision applies.
pub fn import_save_destination_revision(bound: Option<Option<u64>>, live: Option<u64>) -> Option<u64> {
    match bound {
        Some(revision) => revision,
        None => live,
    }
}

/// Whether an import error retires the preview it was saved
/// from: a save the server superseded proves the destination
/// moved after the preview bound it, so the preview is stale
/// evidence. The dialog drops it and offers a destination
/// reload; a fresh preview must bind the reloaded revision
/// before Save can send again. Any other error keeps the
/// preview bound.
pub fn import_save_superseded(code: &str, save: bool) -> bool { save && code == "playlist_superseded" }

/// Whether an import error makes the dialog require a
/// destination reload before any fresh preview: a save superseded
/// against a named destination. Without a destination there is
/// no revision to reload. The requirement lives apart from the
/// displayed error, so clearing the message never lifts it.
pub fn import_reload_required_on_error(code: &str, save: bool, has_destination: bool) -> bool {
    has_destination && import_save_superseded(code, save)
}

/// Whether Preview may run now: no reload outstanding, the dialog
/// idle, no rate-limit countdown, and a valid link. The button
/// and the request handler read the same gate, so neither path
/// can preview against a stale destination revision.
pub fn import_preview_may_run(reload_required: bool, busy: bool, countdown_active: bool, link_valid: bool) -> bool {
    !reload_required && !busy && !countdown_active && link_valid
}

/// The reload state after one destination reload attempt, as
/// `(required, failed)`: only a successful reload clears the
/// requirement; a failure keeps it and reports itself.
pub fn import_reload_settled(reloaded: bool) -> (bool, bool) {
    if reloaded {
        (false, false)
    } else {
        (true, true)
    }
}

/// The meter values of a preview result: the found count against
/// the total, with the total lifted to one so an empty source
/// still renders a zero meter.
#[allow(clippy::cast_precision_loss)]
pub fn found_meter_values(found: usize, total: usize) -> (f64, f64) { (found as f64, total.max(1) as f64) }

/// Dialog that imports a public Spotify playlist or album into the
/// own music library. A preview shows the found and missing tracks;
/// saving writes the playlist (or replaces the entries of the same
/// source on a re-import). The name field hides on a re-import.
#[derive(Properties, PartialEq)]
pub struct SpotifyImportDialogProps {
    #[prop_or_default]
    pub initial_link: Option<String>,
    #[prop_or_default]
    pub hide_name: bool,
    /// The playlist a re-import save must land in. With a
    /// destination the link field stays read-only and the save
    /// counts as done only when the answer names this playlist.
    #[prop_or_default]
    pub destination_playlist_id: Option<String>,
    /// The revision the opened playlist page holds. A re-import
    /// save sends it, so an edit landing meanwhile answers 409
    /// `playlist_superseded` instead of being overwritten.
    #[prop_or_default]
    pub destination_revision: Option<u64>,
    pub on_close: Callback<()>,
    pub on_saved: Callback<String>,
}

#[component]
pub fn SpotifyImportDialog(props: &SpotifyImportDialogProps) -> Html {
    let services = use_service_context();
    let translate = use_translation();
    let is_open = use_state(|| true);
    let link = use_state(|| props.initial_link.clone().unwrap_or_default());
    let name = use_state(String::new);
    let busy = use_state(|| false);
    let preview = use_state(|| None::<Rc<MusicSpotifyImportResponseDto>>);
    let preview_link = use_state(|| None::<String>);
    // The destination revision the preview bound when it
    // fetched; the outer option is the binding itself.
    let preview_revision = use_state(|| None::<Option<u64>>);
    // The live destination revision a preview binds: the prop
    // at open, replaced by a reload after a superseded save.
    // The playlist page behind the dialog may stay stale, so
    // the dialog reloads the destination itself instead of
    // re-previewing against the same stale prop forever.
    let live_destination_revision = use_state(|| props.destination_revision);
    let error = use_state(|| None::<MusicImportError>);
    // A superseded save against a destination: Preview stays
    // blocked until Reload succeeds, whatever the displayed
    // error state does. A failed reload shows its own message
    // while the requirement stands.
    let reload_required = use_state(|| false);
    let reload_failed = use_state(|| false);
    let countdown = use_state(|| 0u64);
    let hide_name = props.hide_name;
    let destination_playlist_id = props.destination_playlist_id.clone();

    {
        let live_destination_revision = live_destination_revision.clone();
        let preview_revision = preview_revision.clone();
        use_effect_with(props.destination_revision, move |revision| {
            if (*preview_revision).is_none() {
                live_destination_revision.set(*revision);
            }
            || ()
        });
    }

    {
        // One timeout per countdown value: the effect re-arms
        // whenever the value changes, so the tick always reads
        // the live countdown instead of the mount-time one.
        let countdown = countdown.clone();
        use_effect_with(*countdown, move |value| {
            if *value == 0 {
                return Box::new(|| ()) as Box<dyn FnOnce()>;
            }
            let countdown = countdown.clone();
            let current = *value;
            let timeout = Timeout::new(1_000, move || countdown.set(countdown_after_tick(current)));
            Box::new(move || drop(timeout)) as Box<dyn FnOnce()>
        });
    }

    let close = {
        let is_open = is_open.clone();
        let on_close = props.on_close.clone();
        Callback::from(move |()| {
            is_open.set(false);
            on_close.emit(());
        })
    };

    let start_import: Rc<dyn Fn(bool)> = {
        let service = Rc::clone(&services.music);
        let toastr = Rc::clone(&services.toastr);
        let translate = translate.clone();
        let link = link.clone();
        let name = name.clone();
        let busy = busy.clone();
        let preview = preview.clone();
        let preview_link = preview_link.clone();
        let preview_revision = preview_revision.clone();
        let error = error.clone();
        let countdown = countdown.clone();
        let on_saved = props.on_saved.clone();
        let close = close.clone();
        let destination_playlist_id = destination_playlist_id.clone();
        let live_destination_revision = live_destination_revision.clone();
        let reload_required = reload_required.clone();
        let reload_failed = reload_failed.clone();
        Rc::new(move |save: bool| {
            if *busy || *countdown > 0 {
                return;
            }
            // A save sends the previewed link, never the live
            // input value, so an edit after the preview cannot
            // save a source the user never saw matched.
            let link_text = if save {
                match import_save_link((*preview_link).as_deref(), &link) {
                    Some(link_text) => link_text,
                    None => return,
                }
            } else {
                (*link).trim().to_string()
            };
            let link_valid = check_spotify_link(&link_text) == SpotifyLinkCheck::Valid;
            if !link_valid {
                return;
            }
            if !save && !import_preview_may_run(*reload_required, *busy, *countdown > 0, link_valid) {
                return;
            }
            let playlist_name = if save && !hide_name {
                let trimmed = (*name).trim().to_string();
                (!trimmed.is_empty()).then_some(trimmed)
            } else {
                None
            };
            busy.set(true);
            error.set(None);
            if !save {
                preview.set(None);
                preview_link.set(None);
                preview_revision.set(None);
            }
            let service = service.clone();
            let toastr = toastr.clone();
            let translate = translate.clone();
            let busy = busy.clone();
            let preview = preview.clone();
            let preview_link = preview_link.clone();
            let preview_revision = preview_revision.clone();
            let error = error.clone();
            let countdown = countdown.clone();
            let on_saved = on_saved.clone();
            let close = close.clone();
            let destination_playlist_id = destination_playlist_id.clone();
            let reload_required = reload_required.clone();
            let reload_failed = reload_failed.clone();
            let previewed_link = link_text.clone();
            // A save sends the revision its preview bound, never
            // the live revision: paging may have refreshed the
            // playlist while the dialog stayed open, and the
            // refreshed revision must not overwrite the edit it
            // followed. A preview binds the live revision now,
            // which a destination reload supplies after a
            // superseded save retired the old preview.
            let request_revision = if save {
                import_save_destination_revision(*preview_revision, *live_destination_revision)
            } else {
                *live_destination_revision
            };
            spawn_local(async move {
                let body = MusicSpotifyImportRequestDto {
                    link: link_text,
                    preview: !save,
                    playlist_name,
                    destination_playlist_id: destination_playlist_id.clone(),
                    destination_revision: request_revision,
                };
                match service.import_spotify(&body).await {
                    Ok(result) => {
                        busy.set(false);
                        if save {
                            match result.playlist_id {
                                Some(playlist_id) => {
                                    let bound = destination_playlist_id
                                        .as_deref()
                                        .is_none_or(|destination| playlist_id == destination);
                                    if bound {
                                        let key = if hide_name {
                                            "LABEL.MUSIC_IMPORT_UPDATED"
                                        } else {
                                            "LABEL.MUSIC_IMPORT_SAVED"
                                        };
                                        toastr.success(translate.t(key));
                                        on_saved.emit(playlist_id);
                                        close.emit(());
                                    } else {
                                        toastr.error(translate.t("LABEL.MUSIC_IMPORT_DESTINATION_MISMATCH"));
                                    }
                                }
                                None => error.set(Some(MusicImportError::Transport)),
                            }
                        } else {
                            preview_link.set(Some(previewed_link));
                            preview_revision.set(Some(request_revision));
                            preview.set(Some(Rc::new(result)));
                        }
                    }
                    Err(err) => {
                        busy.set(false);
                        // A superseded save retires its preview:
                        // the destination moved, so Save stays
                        // disabled until a reload and a fresh
                        // preview bind the new revision.
                        let (superseded, reload_needed) = match &err {
                            MusicImportError::Api { code, .. } => (
                                import_save_superseded(code, save),
                                import_reload_required_on_error(code, save, destination_playlist_id.is_some()),
                            ),
                            MusicImportError::Transport => (false, false),
                        };
                        if !save || superseded {
                            preview.set(None);
                            preview_link.set(None);
                            preview_revision.set(None);
                        }
                        if reload_needed {
                            reload_required.set(true);
                            reload_failed.set(false);
                        }
                        if let MusicImportError::Api { code, retry_after_secs } = &err {
                            if code == "rate_limited" {
                                countdown.set(retry_after_secs.unwrap_or(10));
                            }
                        }
                        error.set(Some(err));
                    }
                }
            });
        })
    };

    let run_preview = {
        let start_import = start_import.clone();
        Callback::from(move |_: String| start_import(false))
    };

    let run_save = {
        let start_import = start_import.clone();
        Callback::from(move |_: String| start_import(true))
    };

    // Reloads the destination playlist after a superseded save:
    // the fresh revision becomes the live one the next preview
    // binds. The retired preview stays retired, so Save needs
    // that fresh preview first; the old preview is never
    // retried against the newer revision.
    let reload_destination = {
        let service = Rc::clone(&services.music);
        let busy = busy.clone();
        let error = error.clone();
        let live_destination_revision = live_destination_revision.clone();
        let destination_playlist_id = destination_playlist_id.clone();
        let reload_required = reload_required.clone();
        let reload_failed = reload_failed.clone();
        Callback::from(move |_: String| {
            let Some(destination_id) = destination_playlist_id.clone() else {
                return;
            };
            if *busy {
                return;
            }
            busy.set(true);
            reload_failed.set(false);
            let service = service.clone();
            let busy = busy.clone();
            let error = error.clone();
            let live_destination_revision = live_destination_revision.clone();
            let reload_required = reload_required.clone();
            let reload_failed = reload_failed.clone();
            spawn_local(async move {
                if let Ok(Some(detail)) = service.get_playlist(&destination_id, 0, 1).await {
                    let (required, failed) = import_reload_settled(true);
                    live_destination_revision.set(Some(detail.playlist.revision));
                    reload_required.set(required);
                    reload_failed.set(failed);
                    error.set(None);
                } else {
                    let (required, failed) = import_reload_settled(false);
                    reload_required.set(required);
                    reload_failed.set(failed);
                }
                busy.set(false);
            });
        })
    };

    let on_link_keydown = {
        let start_import = start_import.clone();
        Callback::from(move |event: KeyboardEvent| {
            if event.key() == "Enter" {
                event.prevent_default();
                start_import(false);
            }
        })
    };

    let on_link_change = {
        let link = link.clone();
        let error = error.clone();
        let preview = preview.clone();
        let preview_link = preview_link.clone();
        let preview_revision = preview_revision.clone();
        Callback::from(move |value: String| {
            // Editing the link unbinds the preview: its results
            // belong to the old source, so they clear at once.
            if import_preview_stale((*preview_link).as_deref(), &value) {
                preview.set(None);
                preview_link.set(None);
                preview_revision.set(None);
            }
            link.set(value);
            error.set(None);
        })
    };

    let on_name_change = {
        let name = name.clone();
        Callback::from(move |value: String| name.set(value))
    };

    let on_cancel = {
        let close = close.clone();
        Callback::from(move |_: String| close.emit(()))
    };

    let on_dialog_close = {
        let close = close.clone();
        Callback::from(move |()| close.emit(()))
    };

    let copy_missing = {
        let preview = preview.clone();
        let toastr = Rc::clone(&services.toastr);
        let translate = translate.clone();
        Callback::from(move |_: String| {
            let Some(result) = (*preview).clone() else {
                return;
            };
            let text = missing_copy_text(&result.missing);
            let toastr = toastr.clone();
            let translate = translate.clone();
            spawn_local(async move {
                match copy_text_to_clipboard(&text).await {
                    Ok(()) => toastr.success(translate.t("MESSAGES.COPIED_TO_CLIPBOARD")),
                    Err(()) => toastr.error(translate.t("LABEL.MUSIC_IMPORT_COPY_FAILED")),
                }
            });
        })
    };

    let link_text = (*link).clone();
    let link_check = check_spotify_link(&link_text);
    let link_error = if link_text.trim().is_empty() || link_check == SpotifyLinkCheck::Valid {
        None
    } else {
        let key = match link_check {
            SpotifyLinkCheck::InvalidId => "LABEL.MUSIC_IMPORT_ERROR_INVALID_ID",
            SpotifyLinkCheck::UnsupportedKind => "LABEL.MUSIC_IMPORT_ERROR_UNSUPPORTED_KIND",
            SpotifyLinkCheck::InvalidLink | SpotifyLinkCheck::Valid => "LABEL.MUSIC_IMPORT_ERROR_INVALID_LINK",
        };
        Some(translate.t(key))
    };

    let error_text = (*error).as_ref().map(|err| match err {
        MusicImportError::Transport => translate.t("LABEL.MUSIC_IMPORT_ERROR_GENERIC"),
        MusicImportError::Api { code, retry_after_secs } => {
            let text = translate.t(spotify_import_error_key(code));
            if code == "rate_limited" {
                let wait = if *countdown > 0 { *countdown } else { retry_after_secs.unwrap_or(10) };
                text.replace("{wait}", &format_countdown(wait))
            } else {
                text
            }
        }
    });

    let preview_html = match &*preview {
        None => html! {},
        Some(result) => {
            let (meter_value, meter_max) = found_meter_values(result.found, result.total);
            let found_text = translate
                .t("LABEL.MUSIC_IMPORT_FOUND_COUNT")
                .replace("{found}", &result.found.to_string())
                .replace("{total}", &result.total.to_string());
            html! {
                <div class="tp__music-tab__import-result">
                    <ProgressIndicator
                        value={Some(meter_value)}
                        max={meter_max}
                        label={Some(found_text.clone())}
                        aria_label={Some(found_text)}
                    />
                    if result.truncated {
                        <p class="tp__music-tab__import-warning" role="note">
                            { translate.t("LABEL.MUSIC_IMPORT_TRUNCATED") }
                        </p>
                    }
                    <CollapsePanel
                        class="tp__music-tab__import-section"
                        expanded={true}
                        title={import_section_title(&translate.t("LABEL.MUSIC_IMPORT_FOUND"), result.matched.len())}
                    >
                        <ul class="tp__music-tab__import-list">
                            { for result.matched.iter().map(|matched| html! {
                                <li class="tp__music-tab__import-row" key={format!("found-{}-{}", matched.index, matched.track.id)}>
                                    <CoverImage cover_url={matched.track.cover_url.clone()} size={COVER_SIZE_SMALL} generated_id={matched.track.id.clone()} generated_name={matched.track.title.clone()} />
                                    <span class="tp__music-tab__import-title" title={matched.track.title.clone()}>{ &matched.track.title }</span>
                                    <span class="tp__music-tab__import-artist">{ matched.track.artist.clone().unwrap_or_default() }</span>
                                    <span class="tp__music-tab__import-index">{ format!("#{}", matched.index + 1) }</span>
                                </li>
                            }) }
                        </ul>
                    </CollapsePanel>
                    <CollapsePanel
                        class="tp__music-tab__import-section"
                        expanded={true}
                        title={import_section_title(&translate.t("LABEL.MUSIC_IMPORT_MISSING"), result.missing.len())}
                    >
                        <div class="tp__music-tab__import-section-actions">
                            <TextButton
                                name="music-import-copy-missing"
                                icon="Copy"
                                class="secondary"
                                title={translate.t("LABEL.MUSIC_IMPORT_COPY_MISSING")}
                                disabled={result.missing.is_empty() || *busy}
                                onclick={copy_missing.clone()}
                            />
                        </div>
                        <ul class="tp__music-tab__import-list">
                            { for result.missing.iter().map(|missing| html! {
                                <li class="tp__music-tab__import-row" key={format!("missing-{}", missing.index)}>
                                    <span class="tp__music-tab__import-title" title={missing.title.clone()}>{ &missing.title }</span>
                                    <span class="tp__music-tab__import-artist">{ missing.artists.join(", ") }</span>
                                    <span class="tp__music-tab__import-duration">{ format_missing_duration(missing.duration_ms) }</span>
                                </li>
                            }) }
                        </ul>
                    </CollapsePanel>
                </div>
            }
        }
    };

    let title_key = if hide_name { "LABEL.MUSIC_IMPORT_REIMPORT" } else { "LABEL.MUSIC_IMPORT_SPOTIFY" };
    let title = translate.t(title_key);
    let save_title = translate.t(if hide_name { "LABEL.MUSIC_IMPORT_UPDATE" } else { "LABEL.MUSIC_IMPORT_SAVE" });
    let preview_disabled =
        !import_preview_may_run(*reload_required, *busy, *countdown > 0, link_check == SpotifyLinkCheck::Valid);
    let save_disabled =
        *busy || *countdown > 0 || preview.is_none() || import_preview_stale((*preview_link).as_deref(), &link_text);
    let destination_reload_required = destination_playlist_id.is_some() && *reload_required;

    if !*is_open {
        return html! {};
    }
    html! {
        <CustomDialog
            open={*is_open}
            class="tp__music-tab__dialog"
            modal=true
            aria_label={Some(title.clone())}
            on_close={Some(on_dialog_close)}
        >
            <h2>{ title }</h2>
            <div class="tp__music-tab__dialog-body">
                <LoadingIndicator loading={*busy} />
                <Input
                    name="music-import-link"
                    label={Some(translate.t("LABEL.MUSIC_IMPORT_LINK"))}
                    hint_key={Some("LABEL.MUSIC_IMPORT_LINK_HINT".to_string())}
                    value={link_text}
                    placeholder={Some("https://open.spotify.com/playlist/".to_string())}
                    input_type={Some("url".to_string())}
                    error={link_error}
                    disabled={*busy || destination_playlist_id.is_some()}
                    on_change={Some(on_link_change)}
                    onkeydown={Some(on_link_keydown)}
                />
                if !hide_name {
                    <Input
                        name="music-import-name"
                        label={Some(translate.t("LABEL.MUSIC_BROWSE_PLAYLIST_NAME"))}
                        hint_key={Some("LABEL.MUSIC_IMPORT_NAME_HINT".to_string())}
                        value={(*name).clone()}
                        disabled={*busy}
                        on_change={Some(on_name_change)}
                    />
                }
                <div class="tp__music-tab__import-actions">
                    <TextButton
                        name="music-import-preview"
                        icon="Search"
                        class="secondary"
                        title={translate.t("LABEL.MUSIC_IMPORT_PREVIEW")}
                        disabled={preview_disabled}
                        onclick={run_preview}
                    />
                    if destination_reload_required {
                        <TextButton
                            name="music-import-reload-destination"
                            icon="Refresh"
                            class="secondary"
                            title={translate.t("LABEL.MUSIC_IMPORT_RELOAD_DESTINATION")}
                            disabled={*busy}
                            onclick={reload_destination}
                        />
                    }
                    if *countdown > 0 {
                        <span class="tp__music-tab__import-countdown" role="status" aria-live="polite">
                            { translate.t("LABEL.MUSIC_IMPORT_ERROR_RATE_LIMITED").replace("{wait}", &format_countdown(*countdown)) }
                        </span>
                    }
                </div>
                if let Some(text) = &error_text {
                    <p class="tp__music-tab__import-error" role="alert">{ text }</p>
                }
                if *reload_failed {
                    <p class="tp__music-tab__import-error" role="alert">
                        { translate.t("LABEL.MUSIC_IMPORT_RELOAD_FAILED") }
                    </p>
                }
                { preview_html }
            </div>
            <div class="tp__dialog__toolbar">
                <TextButton class="secondary" name="music-import-cancel" icon="Cancel" title={translate.t("LABEL.CANCEL")} onclick={on_cancel} />
                <TextButton
                    class="primary"
                    name="music-import-save"
                    icon="Ok"
                    title={save_title}
                    disabled={save_disabled}
                    onclick={run_save}
                />
            </div>
        </CustomDialog>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAYLIST_ID: &str = "0123456789ABCDEFGHIJKL";
    const ALBUM_ID: &str = "ZYXWVUTSRQPONMLKJIHGFE";

    #[test]
    fn a_countdown_tick_steps_down_and_floors_at_zero() {
        assert_eq!(countdown_after_tick(3), 2);
        assert_eq!(countdown_after_tick(1), 0);
        assert_eq!(countdown_after_tick(0), 0, "a finished countdown stays at zero");
    }

    #[test]
    fn link_check_accepts_the_server_forms() {
        for input in [
            format!("https://open.spotify.com/playlist/{PLAYLIST_ID}"),
            format!("https://open.spotify.com/album/{ALBUM_ID}"),
            format!("https://open.spotify.com/intl-de/playlist/{PLAYLIST_ID}?si=abc123"),
            format!("https://open.spotify.com/intl-en/album/{ALBUM_ID}?si=x#top"),
            format!("https://open.spotify.com/embed/playlist/{PLAYLIST_ID}"),
            format!("https://open.spotify.com/embed/album/{ALBUM_ID}"),
            format!("https://open.spotify.com/playlist/{PLAYLIST_ID}/"),
            format!("https://open.spotify.com/playlist/{PLAYLIST_ID}?si=xyz"),
            format!("HTTPS://OPEN.SPOTIFY.COM/PLAYLIST/{PLAYLIST_ID}"),
            format!("spotify:playlist:{PLAYLIST_ID}"),
            format!("spotify:album:{ALBUM_ID}"),
            format!("  spotify:playlist:{PLAYLIST_ID}  "),
            format!("spotify:playlist:{PLAYLIST_ID}?si=x"),
        ] {
            assert_eq!(check_spotify_link(&input), SpotifyLinkCheck::Valid, "input: {input}");
        }
    }

    #[test]
    fn link_check_rejects_links_outside_the_server_forms() {
        for (input, expected) in [
            (String::new(), SpotifyLinkCheck::InvalidLink),
            ("   ".to_string(), SpotifyLinkCheck::InvalidLink),
            (format!("https://example.com/playlist/{PLAYLIST_ID}"), SpotifyLinkCheck::InvalidLink),
            (format!("https://open.spotify.com.evil.com/playlist/{PLAYLIST_ID}"), SpotifyLinkCheck::InvalidLink),
            (format!("http://open.spotify.com/playlist/{PLAYLIST_ID}"), SpotifyLinkCheck::InvalidLink),
            ("https://open.spotify.com/playlist/".to_string(), SpotifyLinkCheck::InvalidLink),
            ("https://open.spotify.com/playlist".to_string(), SpotifyLinkCheck::InvalidLink),
            (format!("https://open.spotify.com/playlist/{PLAYLIST_ID}/extra"), SpotifyLinkCheck::InvalidLink),
            (format!("spotify:playlist:{PLAYLIST_ID}:extra"), SpotifyLinkCheck::InvalidLink),
            (format!("https://open.spotify.com/playlist/{}", &PLAYLIST_ID[..21]), SpotifyLinkCheck::InvalidId),
            (format!("https://open.spotify.com/playlist/{PLAYLIST_ID}X"), SpotifyLinkCheck::InvalidId),
            ("https://open.spotify.com/playlist/0123456789ABCDEFGHIJK-".to_string(), SpotifyLinkCheck::InvalidId),
            ("spotify:playlist:0123456789ABCDEFGHIJK".to_string(), SpotifyLinkCheck::InvalidId),
            (format!("https://open.spotify.com/track/{PLAYLIST_ID}"), SpotifyLinkCheck::UnsupportedKind),
            (format!("https://open.spotify.com/artist/{PLAYLIST_ID}"), SpotifyLinkCheck::UnsupportedKind),
            (format!("spotify:track:{PLAYLIST_ID}"), SpotifyLinkCheck::UnsupportedKind),
        ] {
            assert_eq!(check_spotify_link(&input), expected, "input: {input}");
        }
    }

    #[test]
    fn every_import_error_code_maps_to_its_own_key() {
        assert_eq!(spotify_import_error_key("invalid_link"), "LABEL.MUSIC_IMPORT_ERROR_INVALID_LINK");
        assert_eq!(spotify_import_error_key("invalid_id"), "LABEL.MUSIC_IMPORT_ERROR_INVALID_ID");
        assert_eq!(spotify_import_error_key("unsupported_kind"), "LABEL.MUSIC_IMPORT_ERROR_UNSUPPORTED_KIND");
        assert_eq!(spotify_import_error_key("rate_limited"), "LABEL.MUSIC_IMPORT_ERROR_RATE_LIMITED");
        assert_eq!(spotify_import_error_key("upstream"), "LABEL.MUSIC_IMPORT_ERROR_UPSTREAM");
        assert_eq!(spotify_import_error_key("too_large"), "LABEL.MUSIC_IMPORT_ERROR_TOO_LARGE");
        assert_eq!(spotify_import_error_key("schema_changed"), "LABEL.MUSIC_IMPORT_ERROR_SCHEMA_CHANGED");
        assert_eq!(spotify_import_error_key("import_destination_mismatch"), "LABEL.MUSIC_IMPORT_DESTINATION_MISMATCH");
        assert_eq!(spotify_import_error_key("playlist_superseded"), "LABEL.MUSIC_IMPORT_PLAYLIST_CHANGED");
        assert_eq!(spotify_import_error_key("brand_new_code"), "LABEL.MUSIC_IMPORT_ERROR_GENERIC");
        assert_eq!(spotify_import_error_key(""), "LABEL.MUSIC_IMPORT_ERROR_GENERIC");
    }

    #[test]
    fn countdown_formats_minutes_and_hours() {
        assert_eq!(format_countdown(0), "0:00");
        assert_eq!(format_countdown(9), "0:09");
        assert_eq!(format_countdown(65), "1:05");
        assert_eq!(format_countdown(600), "10:00");
        assert_eq!(format_countdown(3_600), "1:00:00");
        assert_eq!(format_countdown(3_661), "1:01:01");
    }

    #[test]
    fn missing_duration_rounds_to_the_nearest_second() {
        assert_eq!(format_missing_duration(None), "");
        assert_eq!(format_missing_duration(Some(0)), "0:00");
        assert_eq!(format_missing_duration(Some(59_499)), "0:59");
        assert_eq!(format_missing_duration(Some(59_500)), "1:00");
        assert_eq!(format_missing_duration(Some(185_000)), "3:05");
    }

    fn missing_track(index: usize, title: &str, artists: &[&str], duration_ms: Option<u64>) -> MusicSpotifyMissingDto {
        MusicSpotifyMissingDto {
            index,
            title: title.to_string(),
            artists: artists.iter().map(|artist| (*artist).to_string()).collect(),
            duration_ms,
        }
    }

    #[test]
    fn copy_text_writes_one_line_per_missing_track() {
        let missing = vec![
            missing_track(0, "First Song", &["Band"], Some(185_000)),
            missing_track(2, "Second Song", &["Band", "Guest"], Some(59_000)),
            missing_track(3, "Silent Track", &[], None),
            missing_track(4, "No Length", &["Solo"], None),
        ];
        assert_eq!(
            missing_copy_text(&missing),
            "Band - First Song (3:05)\nBand, Guest - Second Song (0:59)\nSilent Track\nSolo - No Length"
        );
        assert_eq!(missing_copy_text(&[]), "");
    }

    #[test]
    fn section_title_appends_the_track_count() {
        assert_eq!(import_section_title("Found", 0), "Found (0)");
        assert_eq!(import_section_title("Found", 3), "Found (3)");
        assert_eq!(import_section_title("Missing", 12), "Missing (12)");
    }

    #[test]
    fn preview_binding_demands_a_preview_of_the_current_link() {
        // The preview binds to the link it fetched: editing the
        // input afterwards makes the preview stale, and only an
        // exact (trimmed) match lets Save send that link.
        let link_a = format!("https://open.spotify.com/playlist/{PLAYLIST_ID}");
        let link_b = format!("https://open.spotify.com/album/{ALBUM_ID}");
        assert!(!import_preview_stale(Some(link_a.as_str()), &link_a), "the previewed link is bound");
        assert!(!import_preview_stale(Some(link_a.as_str()), &format!("  {link_a}  ")), "padding keeps the binding");
        assert!(import_preview_stale(Some(link_a.as_str()), &link_b), "an edited link clears the preview");
        assert!(import_preview_stale(Some(link_a.as_str()), ""), "a cleared link clears the preview");
        assert!(import_preview_stale(None, &link_a), "no preview means no binding");
        assert_eq!(
            import_save_link(Some(link_a.as_str()), &link_b),
            None,
            "Save after an edit sends no link until a new preview succeeds"
        );
        assert_eq!(import_save_link(Some(link_a.as_str()), &link_a), Some(link_a.clone()));
        assert_eq!(import_save_link(None, &link_a), None);
    }

    #[test]
    fn a_save_sends_the_revision_its_preview_was_bound_to() {
        // The preview captured revision 7; paging refreshed the
        // playlist to revision 9 while the dialog stayed open.
        // Save must send 7 so the server rejects it instead of
        // overwriting the manual edit that produced revision 9.
        assert_eq!(import_save_destination_revision(Some(Some(7)), Some(9)), Some(7));
        assert_eq!(import_save_destination_revision(Some(Some(7)), Some(7)), Some(7));
        assert_eq!(
            import_save_destination_revision(Some(None), Some(9)),
            None,
            "a preview bound to no revision sends none"
        );
        assert_eq!(
            import_save_destination_revision(None, Some(9)),
            Some(9),
            "without a preview binding the live revision applies"
        );
        assert_eq!(import_save_destination_revision(None, None), None);
    }

    #[test]
    fn only_a_superseded_save_retires_its_preview() {
        assert!(import_save_superseded("playlist_superseded", true), "a superseded save retires the preview");
        assert!(!import_save_superseded("playlist_superseded", false), "a preview answer keeps its binding");
        assert!(!import_save_superseded("rate_limited", true), "a rate limit keeps the bound preview");
        assert!(!import_save_superseded("upstream", true), "a transport failure keeps the bound preview");
        assert!(!import_save_superseded("", true));
        // The recovery flow the dialog runs: the retired preview
        // sends no link, the reload supplies the live revision,
        // and only a fresh preview (bound None until it lands)
        // lets a later save send that reloaded revision.
        assert_eq!(import_save_link(None, "https://open.spotify.com/playlist/x"), None);
        assert_eq!(
            import_save_destination_revision(None, Some(11)),
            Some(11),
            "after the reload the next preview binds the fresh revision"
        );
        assert_eq!(
            import_save_destination_revision(Some(Some(11)), Some(12)),
            Some(11),
            "the fresh preview then binds its own revision against later edits"
        );
    }

    #[test]
    fn a_superseded_save_requires_a_destination_reload_before_preview() {
        assert!(
            import_reload_required_on_error("playlist_superseded", true, true),
            "a superseded save against a destination requires reloading it"
        );
        assert!(
            !import_reload_required_on_error("playlist_superseded", true, false),
            "without a destination there is nothing to reload"
        );
        assert!(
            !import_reload_required_on_error("playlist_superseded", false, true),
            "a preview answer never requires a reload"
        );
        assert!(!import_reload_required_on_error("upstream", true, true));
        assert!(import_preview_may_run(false, false, false, true));
        assert!(
            !import_preview_may_run(true, false, false, true),
            "a required reload blocks preview until the reload succeeds"
        );
        assert!(!import_preview_may_run(false, true, false, true), "a busy dialog runs no preview");
        assert!(!import_preview_may_run(false, false, true, true), "a rate-limit countdown runs no preview");
        assert!(!import_preview_may_run(false, false, false, false), "an invalid link runs no preview");
        assert_eq!(
            import_reload_settled(true),
            (false, false),
            "a successful reload clears the requirement and any failure"
        );
        assert_eq!(import_reload_settled(false), (true, true), "a failed reload stays required and shows its failure");
    }

    #[test]
    fn meter_values_lift_an_empty_source_to_a_zero_max() {
        assert_eq!(found_meter_values(3, 10), (3.0, 10.0));
        assert_eq!(found_meter_values(0, 0), (0.0, 1.0));
        assert_eq!(found_meter_values(100, 100), (100.0, 100.0));
    }
}
