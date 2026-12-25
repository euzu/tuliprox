use super::{web_player::media::Attached, CustomDialog, LoadingIndicator, NoContent, TextButton};
use crate::{hooks::use_service_context, i18n::use_translation, services::WebPlayerService};
use shared::model::{
    Permission, PlaylistItemType, PlaylistUrlResolveRequest, StreamInfo, WebPlayerErrorDto, WebPlayerRefusalDto,
    XtreamCluster,
};
use std::{cell::RefCell, rc::Rc};
use web_sys::Element;
use yew::{platform::spawn_local, prelude::*};

/// How a preview title reaches the browser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackKind {
    /// An HLS playlist, through hls.js or the browser's own HLS support.
    Hls,
    /// One file the browser opens itself.
    Direct,
}

/// The kind for a playlist entry, or `None` when the player cannot play it at all.
///
/// Live transport streams are asked for as HLS: the stream layer cuts them into
/// a playlist the browser can open. DASH has no engine here, catch-up entries
/// are programme playbacks rather than entries, and a series container only
/// lists its episodes.
#[must_use]
pub fn playback_kind(item_type: PlaylistItemType, source_url: &str) -> Option<PlaybackKind> {
    match item_type {
        PlaylistItemType::Live | PlaylistItemType::LiveUnknown | PlaylistItemType::LiveHls => Some(PlaybackKind::Hls),
        PlaylistItemType::Video
        | PlaylistItemType::LocalVideo
        | PlaylistItemType::LocalAudio
        | PlaylistItemType::Series
        | PlaylistItemType::LocalSeries => {
            Some(if url_is_hls(source_url) { PlaybackKind::Hls } else { PlaybackKind::Direct })
        }
        PlaylistItemType::LiveDash
        | PlaylistItemType::Catchup
        | PlaylistItemType::SeriesInfo
        | PlaylistItemType::LocalSeriesInfo => None,
    }
}

fn url_is_hls(url: &str) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    path.len().checked_sub(5).and_then(|at| path.get(at..)).is_some_and(|end| end.eq_ignore_ascii_case(".m3u8"))
}

/// The address to play, from the one the resolve call returned.
///
/// A live entry is asked for with an `.m3u8` suffix, which the stream route
/// reads as an HLS request even when the provider delivers a transport
/// stream. A URL that already ends in `.m3u8` and every direct file stay
/// unchanged. A query or fragment stays behind the suffix.
#[must_use]
pub fn preview_url(resolved: &str, item_type: PlaylistItemType, kind: PlaybackKind) -> String {
    if kind != PlaybackKind::Hls || !item_type.is_live() || url_is_hls(resolved) {
        return resolved.to_string();
    }
    match resolved.find(['?', '#']) {
        Some(at) => format!("{}.m3u8{}", &resolved[..at], &resolved[at..]),
        None => format!("{resolved}.m3u8"),
    }
}

/// One entry an administrator can play from the streams page or the explorer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayTarget {
    pub title: String,
    pub target_id: u16,
    pub virtual_id: u32,
    pub cluster: XtreamCluster,
    pub item_type: PlaylistItemType,
    /// Provider address of the entry, only to tell an HLS source from a file.
    pub url: String,
    /// Explorer catalog revision the entry was picked from.
    pub revision: Option<String>,
}

fn non_blank(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

impl PlayTarget {
    /// The target for an entry, or `None` when it cannot be played.
    #[must_use]
    pub fn new(
        title: &str,
        target_id: u16,
        virtual_id: u32,
        cluster: XtreamCluster,
        item_type: PlaylistItemType,
        url: &str,
        revision: Option<String>,
    ) -> Option<Self> {
        let title = non_blank(title)?;
        (virtual_id != 0).then(|| {
            playback_kind(item_type, url)?;
            Some(Self { title, target_id, virtual_id, cluster, item_type, url: url.to_string(), revision })
        })?
    }

    /// The target for a stream card, or `None` when its entry cannot be played.
    #[must_use]
    pub fn for_stream(stream: &StreamInfo) -> Option<Self> {
        let channel = &stream.channel;
        let title = non_blank(&channel.title)
            .or_else(|| stream.member_info.as_ref().and_then(|member| non_blank(&member.title)))?;
        Self::new(&title, channel.target_id, channel.virtual_id, channel.cluster, channel.item_type, &channel.url, None)
    }

    #[must_use]
    pub fn kind(&self) -> Option<PlaybackKind> { playback_kind(self.item_type, &self.url) }

    /// The playable address for a resolved webplayer URL of this target.
    #[must_use]
    pub fn playback_url(&self, resolved: &str) -> String {
        match self.kind() {
            Some(kind) => preview_url(resolved, self.item_type, kind),
            None => resolved.to_string(),
        }
    }
}

/// Whether the signed-in account may ask for a webplayer URL: the resolve
/// route stands behind the playlist read permission.
#[must_use]
pub fn can_play_preview(has_playlist_read: bool, target: Option<&PlayTarget>) -> bool {
    has_playlist_read && target.is_some()
}

/// Whether `permission` is the one the resolve route demands.
pub const PLAY_PERMISSION: Permission = Permission::PlaylistRead;

/// Order of open, replace and close for one preview.
///
/// Every open and close takes the next number, so an answer that arrives for
/// an earlier entry is stale the moment another entry is picked or the
/// dialog closes. The number is read from the shared cell at call time, not
/// from a render.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PreviewGeneration {
    current: u64,
    open: bool,
}

impl PreviewGeneration {
    /// Opens (or replaces) the preview and returns its generation.
    pub fn open(&mut self) -> u64 {
        self.current = self.current.wrapping_add(1);
        self.open = true;
        self.current
    }

    /// Closes the preview; nothing that is still loading may start after this.
    pub fn close(&mut self) -> u64 {
        self.current = self.current.wrapping_add(1);
        self.open = false;
        self.current
    }

    #[must_use]
    pub const fn current(&self) -> u64 { self.current }

    /// Whether `generation` is the entry that is open now.
    #[must_use]
    pub const fn is_current(&self, generation: u64) -> bool { self.open && generation == self.current }
}

/// The readable text for a failed start, from the web player messages.
#[must_use]
pub const fn failure_key(body: Option<WebPlayerErrorDto>) -> &'static str {
    match body {
        Some(WebPlayerErrorDto { error: WebPlayerRefusalDto::FeatureDisabled }) => {
            "MESSAGES.WEB_PLAYER.FEATURE_DISABLED"
        }
        Some(WebPlayerErrorDto { error: WebPlayerRefusalDto::NotFound }) => "MESSAGES.WEB_PLAYER.NOT_FOUND",
        Some(WebPlayerErrorDto { error: WebPlayerRefusalDto::PlacesTaken }) => "MESSAGES.WEB_PLAYER.PLACES_TAKEN",
        Some(WebPlayerErrorDto { error: WebPlayerRefusalDto::UnsupportedContainer }) => {
            "MESSAGES.WEB_PLAYER.UNSUPPORTED_CONTAINER"
        }
        Some(WebPlayerErrorDto { error: WebPlayerRefusalDto::UnsupportedVideo }) => {
            "MESSAGES.WEB_PLAYER.UNSUPPORTED_VIDEO"
        }
        Some(WebPlayerErrorDto { error: WebPlayerRefusalDto::UnsupportedAudio }) => {
            "MESSAGES.WEB_PLAYER.UNSUPPORTED_AUDIO"
        }
        Some(WebPlayerErrorDto { error: WebPlayerRefusalDto::SourceFailed }) | None => "MESSAGES.WEB_PLAYER.PLAYBACK",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Phase {
    Loading,
    Ready(String),
    Failed(&'static str),
}

#[derive(Properties, Clone, PartialEq)]
pub struct PlayPreviewDialogProps {
    pub target: PlayTarget,
    pub on_close: Callback<()>,
}

/// The picture of one playlist entry in a dialog, for the administrator.
///
/// Nothing is asked for before this dialog stands. Asking for the address
/// and attaching the library are guarded by the generation, so closing or
/// picking another entry while either is still loading starts nothing
/// afterwards. Dropping the attachment empties the video element, destroys
/// the library instance and aborts its open requests.
#[component]
pub fn PlayPreviewDialog(props: &PlayPreviewDialogProps) -> Html {
    let translate = use_translation();
    let services = use_service_context();
    let phase = use_state(|| Phase::Loading);
    let video = use_node_ref();
    let generation = use_memo((), |()| Rc::new(RefCell::new(PreviewGeneration::default())));
    let attached = use_memo((), |()| Rc::new(RefCell::new(None::<Attached>)));

    {
        let generation = (*generation).clone();
        let attached = (*attached).clone();
        let phase_set = phase.setter();
        let playlist = services.playlist.clone();
        let target = props.target.clone();
        use_effect_with(target.clone(), move |target| {
            let generation = generation.clone();
            let raised = generation.borrow_mut().open();
            phase_set.set(Phase::Loading);
            let playlist = playlist.clone();
            let guard = generation.clone();
            let mark = phase_set.clone();
            let target = (*target).clone();
            spawn_local(async move {
                let request = PlaylistUrlResolveRequest::Webplayer {
                    target_id: target.target_id,
                    virtual_id: target.virtual_id,
                    cluster: target.cluster,
                };
                let resolved = playlist.resolve_url_scoped(request, target.revision.as_deref()).await;
                if !guard.borrow().is_current(raised) {
                    return;
                }
                match resolved {
                    Some(url) => mark.set(Phase::Ready(target.playback_url(&url))),
                    None => mark.set(Phase::Failed("MESSAGES.WEB_PLAYER.SERVER")),
                }
            });
            move || {
                generation.borrow_mut().close();
                *attached.borrow_mut() = None;
            }
        });
    }

    {
        let generation = (*generation).clone();
        let attached = (*attached).clone();
        let phase_set = phase.setter();
        let video = video.clone();
        let library = WebPlayerService::new().library_path().to_string();
        let is_hls = props.target.kind() == Some(PlaybackKind::Hls);
        let attach_url = match &*phase {
            Phase::Ready(url) => Some(url.clone()),
            Phase::Loading | Phase::Failed(_) => None,
        };
        use_effect_with(attach_url, move |url| {
            if let Some(url) = url {
                if let Some(video) = video.cast::<Element>() {
                    let raised = generation.borrow().current();
                    let guard = generation.clone();
                    let mark = phase_set.clone();
                    *attached.borrow_mut() = Some(Attached::title(&video, url, is_hls, &library, move |body| {
                        if guard.borrow().is_current(raised) {
                            mark.set(Phase::Failed(failure_key(body)));
                        }
                    }));
                }
            }
            let attached = attached.clone();
            move || *attached.borrow_mut() = None
        });
    }

    {
        let on_close = props.on_close.clone();
        use_effect_with((), move |()| {
            let page = Attached::page_leave(move || on_close.emit(()));
            move || drop(page)
        });
    }

    let on_close_click = {
        let on_close = props.on_close.clone();
        Callback::from(move |_: String| on_close.emit(()))
    };
    let on_close_dialog = {
        let on_close = props.on_close.clone();
        Callback::from(move |()| on_close.emit(()))
    };

    let screen = match &*phase {
        Phase::Loading => html! { <LoadingIndicator loading={true} /> },
        Phase::Ready(url) => {
            html! { <video key={url.clone()} ref={video.clone()} controls={true} playsinline={true} aria-label={props.target.title.clone()} /> }
        }
        Phase::Failed(key) => html! { <NoContent icon="Warn" text={translate.t(key)} /> },
    };

    html! {
        <CustomDialog
            class="tp__play-preview-dialog"
            open={true}
            modal={true}
            close_on_backdrop_click={true}
            on_close={Some(on_close_dialog)}
            aria_label={Some(props.target.title.clone())}
        >
            <h2>{ props.target.title.clone() }</h2>
            <p class="tp__play-preview-dialog__note">{ translate.t("MESSAGES.PLAY_PREVIEW_PROVIDER_CONNECTION") }</p>
            <div class="tp__play-preview-dialog__screen">{ screen }</div>
            <div class="tp__dialog__toolbar">
                <div class="tp__dialog__toolbar-left"></div>
                <div class="tp__dialog__toolbar-right">
                    <TextButton name="close-play-preview" title={translate.t("LABEL.CLOSE")} onclick={on_close_click} />
                </div>
            </div>
        </CustomDialog>
    }
}

#[cfg(test)]
mod tests {
    use super::{
        can_play_preview, failure_key, playback_kind, preview_url, PlayTarget, PlaybackKind, PreviewGeneration,
    };
    use shared::model::{PlaylistItemType, WebPlayerErrorDto, WebPlayerRefusalDto, XtreamCluster};

    #[test]
    fn playable_kinds_cover_live_file_and_episode_only() {
        for item_type in [PlaylistItemType::Live, PlaylistItemType::LiveUnknown, PlaylistItemType::LiveHls] {
            assert_eq!(playback_kind(item_type, "http://provider/live.ts"), Some(PlaybackKind::Hls), "{item_type:?}");
        }
        for item_type in [
            PlaylistItemType::Video,
            PlaylistItemType::LocalVideo,
            PlaylistItemType::LocalAudio,
            PlaylistItemType::Series,
            PlaylistItemType::LocalSeries,
        ] {
            assert_eq!(
                playback_kind(item_type, "http://provider/movie.mp4"),
                Some(PlaybackKind::Direct),
                "{item_type:?}"
            );
            assert_eq!(
                playback_kind(item_type, "http://provider/movie.m3u8?token=1"),
                Some(PlaybackKind::Hls),
                "{item_type:?}"
            );
        }
        assert_eq!(playback_kind(PlaylistItemType::Video, "http://provider/ä123"), Some(PlaybackKind::Direct));
        for item_type in [
            PlaylistItemType::LiveDash,
            PlaylistItemType::Catchup,
            PlaylistItemType::SeriesInfo,
            PlaylistItemType::LocalSeriesInfo,
        ] {
            assert_eq!(playback_kind(item_type, "http://provider/x.m3u8"), None, "{item_type:?}");
        }
    }

    #[test]
    fn a_target_needs_a_title_an_id_and_a_playable_kind() {
        let target =
            PlayTarget::new("Channel", 1, 42, XtreamCluster::Live, PlaylistItemType::Live, "http://p/a.ts", None);
        assert!(target.is_some());
        assert!(PlayTarget::new("  ", 1, 42, XtreamCluster::Live, PlaylistItemType::Live, "", None).is_none());
        assert!(PlayTarget::new("Channel", 1, 0, XtreamCluster::Live, PlaylistItemType::Live, "", None).is_none());
        assert!(
            PlayTarget::new("Series", 1, 42, XtreamCluster::Series, PlaylistItemType::SeriesInfo, "", None).is_none()
        );
        assert!(PlayTarget::new(
            "Dash",
            1,
            42,
            XtreamCluster::Live,
            PlaylistItemType::LiveDash,
            "http://p/a.mpd",
            None
        )
        .is_none());
    }

    #[test]
    fn live_urls_gain_the_hls_suffix_once() {
        let resolved = "http://host/api/v1/playlist/webplayer/tok/1/live/42";
        assert_eq!(preview_url(resolved, PlaylistItemType::Live, PlaybackKind::Hls), format!("{resolved}.m3u8"));
        assert_eq!(
            preview_url(&format!("{resolved}.m3u8"), PlaylistItemType::Live, PlaybackKind::Hls),
            format!("{resolved}.m3u8")
        );
        assert_eq!(preview_url(resolved, PlaylistItemType::Video, PlaybackKind::Direct), resolved.to_string());
        assert_eq!(
            preview_url(&format!("{resolved}?x=1"), PlaylistItemType::LiveUnknown, PlaybackKind::Hls),
            format!("{resolved}.m3u8?x=1")
        );
        assert_eq!(
            preview_url(&format!("{resolved}.M3U8"), PlaylistItemType::Live, PlaybackKind::Hls),
            format!("{resolved}.M3U8")
        );
    }

    #[test]
    fn open_replace_and_close_decide_what_is_current() {
        let mut generation = PreviewGeneration::default();
        assert!(!generation.is_current(0));

        let first = generation.open();
        assert!(generation.is_current(first));

        let second = generation.open();
        assert_ne!(first, second);
        assert!(!generation.is_current(first), "a replaced entry must not start afterwards");
        assert!(generation.is_current(second));

        generation.close();
        assert!(!generation.is_current(second), "a closed entry must not start afterwards");

        let third = generation.open();
        assert!(generation.is_current(third));
        assert!(!generation.is_current(second));
    }

    #[test]
    fn failure_texts_reuse_the_web_player_messages() {
        assert_eq!(failure_key(None), "MESSAGES.WEB_PLAYER.PLAYBACK");
        for (error, key) in [
            (WebPlayerRefusalDto::FeatureDisabled, "MESSAGES.WEB_PLAYER.FEATURE_DISABLED"),
            (WebPlayerRefusalDto::NotFound, "MESSAGES.WEB_PLAYER.NOT_FOUND"),
            (WebPlayerRefusalDto::PlacesTaken, "MESSAGES.WEB_PLAYER.PLACES_TAKEN"),
            (WebPlayerRefusalDto::UnsupportedContainer, "MESSAGES.WEB_PLAYER.UNSUPPORTED_CONTAINER"),
            (WebPlayerRefusalDto::UnsupportedVideo, "MESSAGES.WEB_PLAYER.UNSUPPORTED_VIDEO"),
            (WebPlayerRefusalDto::UnsupportedAudio, "MESSAGES.WEB_PLAYER.UNSUPPORTED_AUDIO"),
            (WebPlayerRefusalDto::SourceFailed, "MESSAGES.WEB_PLAYER.PLAYBACK"),
        ] {
            assert_eq!(failure_key(Some(WebPlayerErrorDto { error })), key, "{error:?}");
        }
    }

    #[test]
    fn without_the_playlist_read_permission_nothing_plays() {
        let target = PlayTarget::new("Channel", 1, 42, XtreamCluster::Live, PlaylistItemType::Live, "", None);
        assert!(can_play_preview(true, target.as_ref()));
        assert!(!can_play_preview(false, target.as_ref()));
        assert!(!can_play_preview(true, None));
    }
}
