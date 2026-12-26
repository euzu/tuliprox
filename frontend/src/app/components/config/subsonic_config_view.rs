use crate::{
    app::components::{
        config::{
            config_page::{ConfigForm, ConfigPage},
            config_tabs::{ConfigTab, ConfigTabs},
            config_view_context::ConfigViewContext,
            use_emit_mapped,
        },
        AppIcon, Card,
    },
    config_field, config_field_bool, config_field_hide, config_field_optional, edit_field_bool, edit_field_number_u16,
    edit_field_number_u32, edit_field_text, edit_field_text_option, generate_form_reducer,
    i18n::use_translation,
    use_default_form_reducer,
};
use shared::model::{
    ArtistImagesConfigDto, LastFmConfigDto, ListenBrainzConfigDto, ScrobblingConfigDto, SubsonicConfigDto,
};
use std::rc::Rc;
use yew::prelude::*;

const LABEL_ENABLED: &str = "LABEL.ENABLED";
const LABEL_LEGACY_PLAINTEXT_AUTH: &str = "LABEL.LEGACY_PLAINTEXT_AUTH";
const LABEL_IGNORED_ARTICLES: &str = "LABEL.IGNORED_ARTICLES";
const LABEL_TRANSCODING: &str = "LABEL.TRANSCODING";
const LABEL_MAX_TRANSCODES: &str = "LABEL.MAX_TRANSCODES";
const LABEL_LISTENBRAINZ: &str = "LABEL.LISTENBRAINZ";
const LABEL_LISTENBRAINZ_API_URL: &str = "LABEL.LISTENBRAINZ_API_URL";
const LABEL_LASTFM: &str = "LABEL.LASTFM";
const LABEL_LASTFM_API_KEY: &str = "LABEL.LASTFM_API_KEY";
const LABEL_LASTFM_API_SECRET: &str = "LABEL.LASTFM_API_SECRET";
const LABEL_ARTIST_IMAGES: &str = "LABEL.ARTIST_IMAGES";
const LABEL_THEAUDIODB_API_KEY: &str = "LABEL.THEAUDIODB_API_KEY";
const LABEL_FANART_API_KEY: &str = "LABEL.FANART_API_KEY";
const LABEL_ARTIST_IMAGES_CACHE_DAYS: &str = "LABEL.ARTIST_IMAGES_CACHE_DAYS";
const INFO_LEGACY_PLAINTEXT_RISK: &str = "INFO.SUBSONIC_LEGACY_PLAINTEXT_RISK";
const INFO_ENABLED_HINT: &str = "INFO.SUBSONIC_ENABLED_HINT";
const LABEL_TAB_GENERAL: &str = "LABEL.SUBSONIC_TAB_GENERAL";
const LABEL_TAB_SCROBBLING: &str = "LABEL.SUBSONIC_TAB_SCROBBLING";
const TAB_GENERAL: &str = "general";
const TAB_SCROBBLING: &str = "scrobbling";
const TAB_ARTIST_IMAGES: &str = "artist-images";
#[cfg(test)]
pub(crate) const SUBSONIC_TAB_IDS: [&str; 3] = [TAB_GENERAL, TAB_SCROBBLING, TAB_ARTIST_IMAGES];

generate_form_reducer!(
    state: SubsonicConfigFormState { form: SubsonicConfigDto },
    action_name: SubsonicConfigFormAction,
    fields {
        Enabled => enabled: bool,
        LegacyPlaintextAuth => legacy_plaintext_auth: bool,
        IgnoredArticles => ignored_articles: String,
        Transcoding => transcoding: bool,
        MaxTranscodes => max_transcodes: u16,
    }
);

generate_form_reducer!(
    state: ListenBrainzConfigFormState { form: ListenBrainzConfigDto },
    action_name: ListenBrainzConfigFormAction,
    fields {
        Enabled => enabled: bool,
        ApiUrl => api_url: String,
    }
);

generate_form_reducer!(
    state: LastFmConfigFormState { form: LastFmConfigDto },
    action_name: LastFmConfigFormAction,
    fields {
        Enabled => enabled: bool,
        ApiKey => api_key: Option<String>,
        ApiSecret => api_secret: Option<String>,
    }
);

generate_form_reducer!(
    state: ArtistImagesConfigFormState { form: ArtistImagesConfigDto },
    action_name: ArtistImagesConfigFormAction,
    fields {
        TheaudiodbApiKey => theaudiodb_api_key: Option<String>,
        FanartApiKey => fanart_api_key: Option<String>,
        CacheDays => cache_days: u32,
    }
);

#[component]
pub fn SubsonicConfigView() -> Html {
    let translate = use_translation();
    let config_ctx = use_context::<crate::app::ConfigContext>().expect("ConfigContext not found");
    let config_view_ctx = use_context::<ConfigViewContext>().expect("ConfigViewContext not found");

    let subsonic_state: UseReducerHandle<SubsonicConfigFormState> =
        use_default_form_reducer!(SubsonicConfigFormState { form: SubsonicConfigDto::default() });
    let listenbrainz_state: UseReducerHandle<ListenBrainzConfigFormState> =
        use_default_form_reducer!(ListenBrainzConfigFormState { form: ListenBrainzConfigDto::default() });
    let lastfm_state: UseReducerHandle<LastFmConfigFormState> =
        use_default_form_reducer!(LastFmConfigFormState { form: LastFmConfigDto::default() });
    let artist_images_state: UseReducerHandle<ArtistImagesConfigFormState> =
        use_default_form_reducer!(ArtistImagesConfigFormState { form: ArtistImagesConfigDto::default() });

    {
        let deps = (
            subsonic_state.form.clone(),
            listenbrainz_state.form.clone(),
            lastfm_state.form.clone(),
            artist_images_state.form.clone(),
            subsonic_state.modified,
            listenbrainz_state.modified,
            lastfm_state.modified,
            artist_images_state.modified,
        );
        use_emit_mapped(
            deps,
            config_view_ctx.on_form_change.clone(),
            |(form, listenbrainz, lastfm, artist_images, m1, m2, m3, m4)| {
                let mut form = form;
                form.scrobbling = ScrobblingConfigDto { listenbrainz, lastfm };
                form.artist_images = artist_images;
                ConfigForm::Subsonic(m1 || m2 || m3 || m4, form)
            },
        );
    }

    {
        let subsonic_state = subsonic_state.clone();
        let listenbrainz_state = listenbrainz_state.clone();
        let lastfm_state = lastfm_state.clone();
        let artist_images_state = artist_images_state.clone();
        let subsonic_cfg = config_ctx.config.as_ref().and_then(|c| c.config.subsonic.clone());
        use_effect_with((subsonic_cfg, *config_view_ctx.edit_mode), move |(cfg, _mode)| {
            let cfg = cfg.clone().unwrap_or_default();
            subsonic_state.dispatch(SubsonicConfigFormAction::SetAll(cfg.clone()));
            listenbrainz_state.dispatch(ListenBrainzConfigFormAction::SetAll(cfg.scrobbling.listenbrainz.clone()));
            lastfm_state.dispatch(LastFmConfigFormAction::SetAll(cfg.scrobbling.lastfm.clone()));
            artist_images_state.dispatch(ArtistImagesConfigFormAction::SetAll(cfg.artist_images.clone()));
            || ()
        });
    }

    let render_enabled_hint = |translate: &crate::i18n::YewI18n| {
        html! {
            <div class="tp__subsonic-config-view__info tp__config-view-page__info">
                <AppIcon name="Help"/>
                <span class="info">{ translate.t(INFO_ENABLED_HINT) }</span>
            </div>
        }
    };

    let render_legacy_hint = |translate: &crate::i18n::YewI18n| {
        html! {
            <div class="tp__subsonic-config-view__info tp__config-view-page__info">
                <AppIcon name="Warn"/>
                <span class="info">{ translate.t(INFO_LEGACY_PLAINTEXT_RISK) }</span>
            </div>
        }
    };

    let render_view_tabs =
        |translate: &crate::i18n::YewI18n,
         subsonic_state: &UseReducerHandle<SubsonicConfigFormState>,
         listenbrainz_state: &UseReducerHandle<ListenBrainzConfigFormState>,
         lastfm_state: &UseReducerHandle<LastFmConfigFormState>,
         artist_images_state: &UseReducerHandle<ArtistImagesConfigFormState>| {
            let general = html! {
                    <Card class="tp__config-view__card">
                        { config_field_bool!(subsonic_state.form, translate.t(LABEL_ENABLED), enabled) }
                        { render_enabled_hint(translate) }
                        { config_field_bool!(subsonic_state.form, translate.t(LABEL_LEGACY_PLAINTEXT_AUTH), legacy_plaintext_auth) }
                        { render_legacy_hint(translate) }
                        { config_field!(subsonic_state.form, translate.t(LABEL_IGNORED_ARTICLES), ignored_articles) }
                        { config_field_bool!(subsonic_state.form, translate.t(LABEL_TRANSCODING), transcoding) }
                        { config_field!(subsonic_state.form, translate.t(LABEL_MAX_TRANSCODES), max_transcodes) }
                    </Card>
            };
            let listenbrainz = html! {
                    <Card class="tp__config-view__card">
                        <h1>{ translate.t(LABEL_LISTENBRAINZ) }</h1>
                        { config_field_bool!(listenbrainz_state.form, translate.t(LABEL_ENABLED), enabled) }
                        { config_field!(listenbrainz_state.form, translate.t(LABEL_LISTENBRAINZ_API_URL), api_url) }
                    </Card>
            };
            let lastfm = html! {
                    <Card class="tp__config-view__card">
                        <h1>{ translate.t(LABEL_LASTFM) }</h1>
                        { config_field_bool!(lastfm_state.form, translate.t(LABEL_ENABLED), enabled) }
                        { config_field_optional!(lastfm_state.form, translate.t(LABEL_LASTFM_API_KEY), api_key) }
                        { config_field_hide!(lastfm_state.form, translate.t(LABEL_LASTFM_API_SECRET), api_secret) }
                    </Card>
            };
            let artist_images = html! {
                    <Card class="tp__config-view__card">
                        <h1>{ translate.t(LABEL_ARTIST_IMAGES) }</h1>
                        { config_field_optional!(artist_images_state.form, translate.t(LABEL_THEAUDIODB_API_KEY), theaudiodb_api_key) }
                        { config_field_optional!(artist_images_state.form, translate.t(LABEL_FANART_API_KEY), fanart_api_key) }
                        { config_field!(artist_images_state.form, translate.t(LABEL_ARTIST_IMAGES_CACHE_DAYS), cache_days) }
                    </Card>
            };
            let scrobbling = html! { <>{ listenbrainz }{ lastfm }</> };
            (general, scrobbling, artist_images)
        };

    let render_edit_tabs =
        |translate: &crate::i18n::YewI18n,
         subsonic_state: &UseReducerHandle<SubsonicConfigFormState>,
         listenbrainz_state: &UseReducerHandle<ListenBrainzConfigFormState>,
         lastfm_state: &UseReducerHandle<LastFmConfigFormState>,
         artist_images_state: &UseReducerHandle<ArtistImagesConfigFormState>| {
            let general = html! {
                    <Card class="tp__config-view__card">
                        { edit_field_bool!(subsonic_state, translate.t(LABEL_ENABLED), enabled, SubsonicConfigFormAction::Enabled) }
                        { render_enabled_hint(translate) }
                        { edit_field_bool!(subsonic_state, translate.t(LABEL_LEGACY_PLAINTEXT_AUTH), legacy_plaintext_auth, SubsonicConfigFormAction::LegacyPlaintextAuth) }
                        { render_legacy_hint(translate) }
                        { edit_field_text!(subsonic_state, translate.t(LABEL_IGNORED_ARTICLES), ignored_articles, SubsonicConfigFormAction::IgnoredArticles) }
                        { edit_field_bool!(subsonic_state, translate.t(LABEL_TRANSCODING), transcoding, SubsonicConfigFormAction::Transcoding) }
                        { edit_field_number_u16!(subsonic_state, translate.t(LABEL_MAX_TRANSCODES), max_transcodes, SubsonicConfigFormAction::MaxTranscodes) }
                    </Card>
            };
            let listenbrainz = html! {
                    <Card class="tp__config-view__card">
                        <h1>{ translate.t(LABEL_LISTENBRAINZ) }</h1>
                        { edit_field_bool!(listenbrainz_state, translate.t(LABEL_ENABLED), enabled, ListenBrainzConfigFormAction::Enabled) }
                        { edit_field_text!(listenbrainz_state, translate.t(LABEL_LISTENBRAINZ_API_URL), api_url, ListenBrainzConfigFormAction::ApiUrl) }
                    </Card>
            };
            let lastfm = html! {
                    <Card class="tp__config-view__card">
                        <h1>{ translate.t(LABEL_LASTFM) }</h1>
                        { edit_field_bool!(lastfm_state, translate.t(LABEL_ENABLED), enabled, LastFmConfigFormAction::Enabled) }
                        { edit_field_text_option!(lastfm_state, translate.t(LABEL_LASTFM_API_KEY), api_key, LastFmConfigFormAction::ApiKey) }
                        { edit_field_text_option!(lastfm_state, translate.t(LABEL_LASTFM_API_SECRET), api_secret, LastFmConfigFormAction::ApiSecret, true, "LAST_FM_CONFIG.API_SECRET") }
                    </Card>
            };
            let artist_images = html! {
                    <Card class="tp__config-view__card">
                        <h1>{ translate.t(LABEL_ARTIST_IMAGES) }</h1>
                        { edit_field_text_option!(artist_images_state, translate.t(LABEL_THEAUDIODB_API_KEY), theaudiodb_api_key, ArtistImagesConfigFormAction::TheaudiodbApiKey) }
                        { edit_field_text_option!(artist_images_state, translate.t(LABEL_FANART_API_KEY), fanart_api_key, ArtistImagesConfigFormAction::FanartApiKey) }
                        { edit_field_number_u32!(artist_images_state, translate.t(LABEL_ARTIST_IMAGES_CACHE_DAYS), cache_days, ArtistImagesConfigFormAction::CacheDays) }
                    </Card>
            };
            let scrobbling = html! { <>{ listenbrainz }{ lastfm }</> };
            (general, scrobbling, artist_images)
        };

    let (general, scrobbling, artist_images) = if *config_view_ctx.edit_mode {
        render_edit_tabs(&translate, &subsonic_state, &listenbrainz_state, &lastfm_state, &artist_images_state)
    } else {
        render_view_tabs(&translate, &subsonic_state, &listenbrainz_state, &lastfm_state, &artist_images_state)
    };
    let tabs = Rc::new(vec![
        ConfigTab { id: TAB_GENERAL, title_key: LABEL_TAB_GENERAL, icon: "Headphones", children: general },
        ConfigTab { id: TAB_SCROBBLING, title_key: LABEL_TAB_SCROBBLING, icon: "Stats", children: scrobbling },
        ConfigTab { id: TAB_ARTIST_IMAGES, title_key: LABEL_ARTIST_IMAGES, icon: "Gallery", children: artist_images },
    ]);

    html! {
        <div class="tp__subsonic-config-view tp__config-view-page">
            <div class="tp__config-view-page__title">{ translate.t(ConfigPage::Subsonic.title_key()) }</div>
            <ConfigTabs tabs={tabs} />
        </div>
    }
}
