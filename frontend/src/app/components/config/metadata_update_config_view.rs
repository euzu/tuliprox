use crate::{
    app::{
        components::{
            config::{
                config_page::{ConfigForm, ConfigPage},
                config_tabs::{ConfigTab, ConfigTabs},
                config_view_context::ConfigViewContext,
                use_emit_mapped,
            },
            dto_field_id,
            number_input::NumberInput,
            Card, Chip, DropDownOption, DropDownSelection, Select,
        },
        context::ConfigContext,
    },
    config_field, config_field_bool, config_field_child, config_field_optional, edit_field_bool, edit_field_number,
    edit_field_number_i8, edit_field_number_option_u64, edit_field_number_u16, edit_field_number_u32,
    edit_field_number_u64, edit_field_number_u8, edit_field_number_usize, edit_field_text, edit_field_text_option,
    generate_form_reducer,
    i18n::use_translation,
    use_default_form_reducer,
};
use shared::model::{
    DeezerConfigDto, FfprobeConfigDto, ImdbConfigDto, ImdbRatingSource, LastFmInfoConfigDto, MetadataLogConfigDto,
    MetadataUpdateConfigDto, MusicBrainzConfigDto, ProbeConfigDto, ResolveConfigDto, TmdbConfigDto,
};
use std::rc::Rc;
use yew::prelude::*;

const LABEL_QUEUE_LOG_INTERVAL: &str = "LABEL.METADATA_QUEUE_LOG_INTERVAL";
const LABEL_PROGRESS_LOG_INTERVAL: &str = "LABEL.METADATA_PROGRESS_LOG_INTERVAL";
const LABEL_MAX_RESOLVE_RETRY_BACKOFF: &str = "LABEL.METADATA_MAX_RESOLVE_RETRY_BACKOFF";
const LABEL_RESOLVE_MIN_RETRY_BASE: &str = "LABEL.METADATA_RESOLVE_MIN_RETRY_BASE";
const LABEL_RESOLVE_EXHAUSTION_RESET_GAP: &str = "LABEL.METADATA_RESOLVE_EXHAUSTION_RESET_GAP";
const LABEL_PROBE_COOLDOWN: &str = "LABEL.METADATA_PROBE_COOLDOWN";
const LABEL_TMDB_COOLDOWN: &str = "LABEL.METADATA_TMDB_COOLDOWN";
const LABEL_RETRY_DELAY: &str = "LABEL.METADATA_RETRY_DELAY";
const LABEL_PROBE_RETRY_LOAD_RETRY_DELAY: &str = "LABEL.METADATA_PROBE_RETRY_LOAD_RETRY_DELAY";
const LABEL_WORKER_IDLE_TIMEOUT: &str = "LABEL.METADATA_WORKER_IDLE_TIMEOUT";
const LABEL_NO_CHANGE_CACHE_TTL_SECS: &str = "LABEL.METADATA_NO_CHANGE_CACHE_TTL_SECS";
const LABEL_PROBE_FAIRNESS_RESOLVE_BURST: &str = "LABEL.METADATA_PROBE_FAIRNESS_RESOLVE_BURST";
const LABEL_PROBE_RETRY_BACKOFF_STEP_1: &str = "LABEL.METADATA_PROBE_RETRY_BACKOFF_STEP_1";
const LABEL_PROBE_RETRY_BACKOFF_STEP_2: &str = "LABEL.METADATA_PROBE_RETRY_BACKOFF_STEP_2";
const LABEL_PROBE_RETRY_BACKOFF_STEP_3: &str = "LABEL.METADATA_PROBE_RETRY_BACKOFF_STEP_3";
const LABEL_MAX_ATTEMPTS_RESOLVE: &str = "LABEL.METADATA_MAX_ATTEMPTS_RESOLVE";
const LABEL_MAX_ATTEMPTS_PROBE: &str = "LABEL.METADATA_MAX_ATTEMPTS_PROBE";
const LABEL_BACKOFF_JITTER_PERCENT: &str = "LABEL.METADATA_BACKOFF_JITTER_PERCENT";
const LABEL_PROBE_USER_PRIORITY: &str = "LABEL.METADATA_PROBE_USER_PRIORITY";
const LABEL_MAX_QUEUE_SIZE: &str = "LABEL.METADATA_MAX_QUEUE_SIZE";
const LABEL_METADATA_PATH: &str = "LABEL.METADATA_PATH";
const LABEL_FFPROBE_ENABLED: &str = "LABEL.FFPROBE_ENABLED";
const LABEL_FFPROBE_TIMEOUT: &str = "LABEL.FFPROBE_TIMEOUT";
const LABEL_FFPROBE_ANALYZE_DURATION: &str = "LABEL.METADATA_FFPROBE_ANALYZE_DURATION";
const LABEL_FFPROBE_PROBE_SIZE: &str = "LABEL.METADATA_FFPROBE_PROBE_SIZE";
const LABEL_FFPROBE_LIVE_ANALYZE_DURATION: &str = "LABEL.METADATA_FFPROBE_LIVE_ANALYZE_DURATION";
const LABEL_FFPROBE_LIVE_PROBE_SIZE: &str = "LABEL.METADATA_FFPROBE_LIVE_PROBE_SIZE";
const LABEL_TMDB: &str = "LABEL.TMDB";
const LABEL_DEEZER: &str = "LABEL.DEEZER";
const LABEL_MUSICBRAINZ: &str = "LABEL.MUSICBRAINZ";
const LABEL_LASTFM: &str = "LABEL.LASTFM";
const LABEL_LASTFM_API_KEY_HINT: &str = "LABEL.LASTFM_API_KEY_HINT";
const LABEL_SIMILAR_ARTISTS: &str = "LABEL.SIMILAR_ARTISTS";
const LABEL_RATE_LIMIT_PER_SEC: &str = "LABEL.RATE_LIMIT_PER_SEC";
const LABEL_LOG: &str = "LABEL.LOG";
const LABEL_RESOLVE: &str = "LABEL.RESOLVE";
const LABEL_PROBE: &str = "LABEL.PROBE";
const LABEL_FFPROBE: &str = "LABEL.FFPROBE";
const LABEL_SETTINGS: &str = "LABEL.SETTINGS";
const LABEL_ENABLED: &str = "LABEL.ENABLED";
const LABEL_API_KEY: &str = "LABEL.API_KEY";
const LABEL_RATE_LIMIT_MS: &str = "LABEL.RATE_LIMIT_MS";
const LABEL_CACHE_DURATION_DAYS: &str = "LABEL.CACHE_DURATION_DAYS";
const LABEL_TMDB_MATCH_THRESHOLD: &str = "LABEL.MATCH_THRESHOLD";
const LABEL_LANGUAGE: &str = "LABEL.LANGUAGE";
const LABEL_IMDB_RATINGS: &str = "LABEL.IMDB_RATINGS";
const LABEL_IMDB_ENABLED: &str = "LABEL.IMDB_ENABLED";
const LABEL_IMDB_URL: &str = "LABEL.IMDB_URL";
const LABEL_IMDB_MIN_VOTES: &str = "LABEL.IMDB_MIN_VOTES";
const LABEL_IMDB_RATING_SOURCE: &str = "LABEL.IMDB_RATING_SOURCE";
const LABEL_IMDB_RATING_SOURCE_IMDB_THEN_PROVIDER: &str = "LABEL.IMDB_RATING_SOURCE_IMDB_THEN_PROVIDER";
const LABEL_IMDB_RATING_SOURCE_IMDB_THEN_TMDB_THEN_PROVIDER: &str =
    "LABEL.IMDB_RATING_SOURCE_IMDB_THEN_TMDB_THEN_PROVIDER";
const LABEL_IMDB_RATING_SOURCE_IMDB: &str = "LABEL.IMDB_RATING_SOURCE_IMDB";
const LABEL_IMDB_RATING_SOURCE_PROVIDER: &str = "LABEL.IMDB_RATING_SOURCE_PROVIDER";
const LABEL_IMDB_REPLACE_RATING: &str = "LABEL.IMDB_REPLACE_RATING";
const LABEL_TAB_GENERAL: &str = "LABEL.METADATA_TAB_GENERAL";
const LABEL_TAB_MOVIES_SERIES: &str = "LABEL.METADATA_TAB_MOVIES_SERIES";
const LABEL_TAB_ANALYSIS: &str = "LABEL.METADATA_TAB_ANALYSIS";
const LABEL_TAB_MUSIC: &str = "LABEL.MUSIC";
const LABEL_TAB_QUEUE_RETRIES: &str = "LABEL.METADATA_TAB_QUEUE_RETRIES";
const TAB_GENERAL: &str = "general";
const TAB_MOVIES_SERIES: &str = "movies-series";
const TAB_ANALYSIS: &str = "analysis";
const TAB_MUSIC: &str = "music";
const TAB_QUEUE_RETRIES: &str = "queue-retries";
#[cfg(test)]
pub(crate) const METADATA_TAB_IDS: [&str; 5] =
    [TAB_GENERAL, TAB_MOVIES_SERIES, TAB_ANALYSIS, TAB_MUSIC, TAB_QUEUE_RETRIES];
const BACKOFF_JITTER_PERCENT_VALIDATION_KEY: &str = "BACKOFF_JITTER_PERCENT_VALIDATION";

fn imdb_rating_source_id(source: ImdbRatingSource) -> &'static str {
    match source {
        ImdbRatingSource::ImdbThenProvider => "imdb_then_provider",
        ImdbRatingSource::ImdbThenTmdbThenProvider => "imdb_then_tmdb_then_provider",
        ImdbRatingSource::Imdb => "imdb",
        ImdbRatingSource::Provider => "provider",
    }
}

fn imdb_rating_source_from_id(id: &str) -> Option<ImdbRatingSource> {
    match id {
        "imdb_then_provider" => Some(ImdbRatingSource::ImdbThenProvider),
        "imdb_then_tmdb_then_provider" => Some(ImdbRatingSource::ImdbThenTmdbThenProvider),
        "imdb" => Some(ImdbRatingSource::Imdb),
        "provider" => Some(ImdbRatingSource::Provider),
        _ => None,
    }
}

fn imdb_rating_source_label_key(source: ImdbRatingSource) -> &'static str {
    match source {
        ImdbRatingSource::ImdbThenProvider => LABEL_IMDB_RATING_SOURCE_IMDB_THEN_PROVIDER,
        ImdbRatingSource::ImdbThenTmdbThenProvider => LABEL_IMDB_RATING_SOURCE_IMDB_THEN_TMDB_THEN_PROVIDER,
        ImdbRatingSource::Imdb => LABEL_IMDB_RATING_SOURCE_IMDB,
        ImdbRatingSource::Provider => LABEL_IMDB_RATING_SOURCE_PROVIDER,
    }
}

generate_form_reducer!(
    state: MetadataUpdateConfigFormState { form: MetadataUpdateConfigDto },
    action_name: MetadataUpdateConfigFormAction,
    fields {
        Path => cache_path: String,
        RetryDelay => retry_delay: String,
        MaxQueueSize => max_queue_size: usize,
        WorkerIdleTimeout => worker_idle_timeout: String,
        NoChangeCacheTtlSecs => no_change_cache_ttl_secs: u64,
        ProbeFairnessResolveBurst => probe_fairness_resolve_burst: usize,
    }
);

generate_form_reducer!(
    state: MetadataLogConfigFormState { form: MetadataLogConfigDto },
    action_name: MetadataLogConfigFormAction,
    fields {
        QueueInterval => queue_interval: String,
        ProgressInterval => progress_interval: String,
    }
);

generate_form_reducer!(
    state: ResolveConfigFormState { form: ResolveConfigDto },
    action_name: ResolveConfigFormAction,
    fields {
        MaxRetryBackoff => max_retry_backoff: String,
        MinRetryBase => min_retry_base: String,
        ExhaustionResetGap => exhaustion_reset_gap: String,
        MaxAttempts => max_attempts: u8,
    }
);

generate_form_reducer!(
    state: ProbeConfigFormState { form: ProbeConfigDto },
    action_name: ProbeConfigFormAction,
    fields {
        Cooldown => cooldown: String,
        RetryLoadRetryDelay => retry_load_retry_delay: String,
        RetryBackoffStep1 => retry_backoff_step_1: String,
        RetryBackoffStep2 => retry_backoff_step_2: String,
        RetryBackoffStep3 => retry_backoff_step_3: String,
        MaxAttempts => max_attempts: u8,
        BackoffJitterPercent => backoff_jitter_percent: u8,
        UserPriority => user_priority: i8,
    }
);

generate_form_reducer!(
    state: FfprobeConfigFormState { form: FfprobeConfigDto },
    action_name: FfprobeConfigFormAction,
    fields {
        Enabled => enabled: bool,
        Timeout => timeout: Option<u64>,
        AnalyzeDuration => analyze_duration: String,
        ProbeSize => probe_size: String,
        LiveAnalyzeDuration => live_analyze_duration: String,
        LiveProbeSize => live_probe_size: String,
    }
);

generate_form_reducer!(
    state: TmdbConfigFormState { form: TmdbConfigDto },
    action_name: TmdbConfigFormAction,
    fields {
        Enabled => enabled: bool,
        ApiKey => api_key: Option<String>,
        RateLimitMs => rate_limit_ms: u64,
        CacheDurationDays => cache_duration_days: u32,
        Language => language: String,
        Cooldown => cooldown: String,
        MatchThreshold => match_threshold: u16,
    }
);

generate_form_reducer!(
    state: DeezerConfigFormState { form: DeezerConfigDto },
    action_name: DeezerConfigFormAction,
    fields {
        Enabled => enabled: bool,
        RateLimitPerSec => rate_limit_per_sec: u32,
        CacheDays => cache_days: u32,
        SimilarArtists => similar_artists: bool,
    }
);

generate_form_reducer!(
    state: MusicBrainzConfigFormState { form: MusicBrainzConfigDto },
    action_name: MusicBrainzConfigFormAction,
    fields {
        Enabled => enabled: bool,
        CacheDays => cache_days: u32,
    }
);

generate_form_reducer!(
    state: LastFmInfoConfigFormState { form: LastFmInfoConfigDto },
    action_name: LastFmInfoConfigFormAction,
    fields {
        Enabled => enabled: bool,
        CacheDays => cache_days: u32,
        Language => language: String,
    }
);

generate_form_reducer!(
    state: ImdbConfigFormState { form: ImdbConfigDto },
    action_name: ImdbConfigFormAction,
    fields {
        Enabled => enabled: bool,
        Url => url: String,
        MinVotes => min_votes: u32,
        RatingSource => rating_source: ImdbRatingSource,
        ReplaceRating => replace_rating: bool,
    }
);

#[component]
pub fn MetadataUpdateConfigView() -> Html {
    let translate = use_translation();
    let config_ctx = use_context::<ConfigContext>().expect("ConfigContext not found");
    let config_view_ctx = use_context::<ConfigViewContext>().expect("ConfigViewContext not found");
    let backoff_jitter_error: UseStateHandle<Option<String>> = use_state(|| None);

    let form_state: UseReducerHandle<MetadataUpdateConfigFormState> =
        use_reducer(|| MetadataUpdateConfigFormState { form: MetadataUpdateConfigDto::default(), modified: false });
    let log_state: UseReducerHandle<MetadataLogConfigFormState> =
        use_reducer(|| MetadataLogConfigFormState { form: MetadataLogConfigDto::default(), modified: false });
    let resolve_state: UseReducerHandle<ResolveConfigFormState> =
        use_reducer(|| ResolveConfigFormState { form: ResolveConfigDto::default(), modified: false });
    let probe_state: UseReducerHandle<ProbeConfigFormState> =
        use_reducer(|| ProbeConfigFormState { form: ProbeConfigDto::default(), modified: false });
    let ffprobe_state: UseReducerHandle<FfprobeConfigFormState> =
        use_reducer(|| FfprobeConfigFormState { form: FfprobeConfigDto::default(), modified: false });
    let tmdb_state: UseReducerHandle<TmdbConfigFormState> =
        use_reducer(|| TmdbConfigFormState { form: TmdbConfigDto::default(), modified: false });
    let deezer_state: UseReducerHandle<DeezerConfigFormState> =
        use_reducer(|| DeezerConfigFormState { form: DeezerConfigDto::default(), modified: false });
    let musicbrainz_state: UseReducerHandle<MusicBrainzConfigFormState> =
        use_reducer(|| MusicBrainzConfigFormState { form: MusicBrainzConfigDto::default(), modified: false });
    let lastfm_state: UseReducerHandle<LastFmInfoConfigFormState> =
        use_reducer(|| LastFmInfoConfigFormState { form: LastFmInfoConfigDto::default(), modified: false });
    let imdb_state: UseReducerHandle<ImdbConfigFormState> =
        use_default_form_reducer!(ImdbConfigFormState { form: ImdbConfigDto::default() });

    {
        let deps = (
            (form_state.form.clone(), form_state.modified),
            (log_state.form.clone(), log_state.modified),
            (resolve_state.form.clone(), resolve_state.modified),
            (probe_state.form.clone(), probe_state.modified),
            (ffprobe_state.form.clone(), ffprobe_state.modified),
            (tmdb_state.form.clone(), tmdb_state.modified),
            (deezer_state.form.clone(), deezer_state.modified),
            (musicbrainz_state.form.clone(), musicbrainz_state.modified),
            (lastfm_state.form.clone(), lastfm_state.modified),
            (imdb_state.form.clone(), imdb_state.modified),
        );
        use_emit_mapped(
            deps,
            config_view_ctx.on_form_change.clone(),
            |(
                (form, form_modified),
                (log, log_modified),
                (resolve, resolve_modified),
                (probe, probe_modified),
                (ffprobe, ffprobe_modified),
                (tmdb, tmdb_modified),
                (deezer, deezer_modified),
                (musicbrainz, musicbrainz_modified),
                (lastfm, lastfm_modified),
                (imdb, imdb_modified),
            )| {
                let mut merged = form;
                merged.log = log;
                merged.resolve = resolve;
                merged.probe = probe;
                merged.ffprobe = ffprobe;
                merged.tmdb = tmdb;
                merged.deezer = deezer;
                merged.musicbrainz = musicbrainz;
                merged.lastfm = lastfm;
                merged.imdb = imdb;
                ConfigForm::MetadataUpdate(
                    form_modified
                        || log_modified
                        || resolve_modified
                        || probe_modified
                        || ffprobe_modified
                        || tmdb_modified
                        || deezer_modified
                        || musicbrainz_modified
                        || lastfm_modified
                        || imdb_modified,
                    merged,
                )
            },
        );
    }

    {
        let form_state = form_state.clone();
        let log_state = log_state.clone();
        let resolve_state = resolve_state.clone();
        let probe_state = probe_state.clone();
        let ffprobe_state = ffprobe_state.clone();
        let tmdb_state = tmdb_state.clone();
        let deezer_state = deezer_state.clone();
        let musicbrainz_state = musicbrainz_state.clone();
        let lastfm_state = lastfm_state.clone();
        let imdb_state = imdb_state.clone();

        let metadata_update_cfg =
            config_ctx.config.as_ref().and_then(|c| c.config.metadata_update.clone()).unwrap_or_default();
        use_effect_with((metadata_update_cfg, *config_view_ctx.edit_mode), move |(cfg, _mode)| {
            form_state.dispatch(MetadataUpdateConfigFormAction::SetAll(cfg.clone()));
            log_state.dispatch(MetadataLogConfigFormAction::SetAll(cfg.log.clone()));
            resolve_state.dispatch(ResolveConfigFormAction::SetAll(cfg.resolve.clone()));
            probe_state.dispatch(ProbeConfigFormAction::SetAll(cfg.probe.clone()));
            ffprobe_state.dispatch(FfprobeConfigFormAction::SetAll(cfg.ffprobe.clone()));
            tmdb_state.dispatch(TmdbConfigFormAction::SetAll(cfg.tmdb.clone()));
            deezer_state.dispatch(DeezerConfigFormAction::SetAll(cfg.deezer.clone()));
            musicbrainz_state.dispatch(MusicBrainzConfigFormAction::SetAll(cfg.musicbrainz.clone()));
            lastfm_state.dispatch(LastFmInfoConfigFormAction::SetAll(cfg.lastfm.clone()));
            imdb_state.dispatch(ImdbConfigFormAction::SetAll(cfg.imdb.clone()));
            || ()
        });
    }

    {
        let probe_state = probe_state.clone();
        let backoff_jitter_error = backoff_jitter_error.clone();
        let translate_local = translate.clone();
        use_effect_with(probe_state.form.backoff_jitter_percent, move |value| {
            if *value > 95 {
                backoff_jitter_error.set(Some(translate_local.t(BACKOFF_JITTER_PERCENT_VALIDATION_KEY)));
                probe_state.dispatch(ProbeConfigFormAction::BackoffJitterPercent(95));
            } else {
                backoff_jitter_error.set(None);
            }
            || ()
        });
    }

    let render_view_tabs = || {
        let log = &log_state.form;
        let resolve = &resolve_state.form;
        let probe = &probe_state.form;
        let ffprobe = &ffprobe_state.form;
        let tmdb = &tmdb_state.form;
        let deezer = &deezer_state.form;
        let musicbrainz = &musicbrainz_state.form;
        let lastfm = &lastfm_state.form;
        let imdb = &imdb_state.form;

        let ffprobe_card = html! {
                <Card class="tp__config-view__card">
                    <h1>{translate.t(LABEL_FFPROBE)}</h1>
                    { config_field_bool!(ffprobe, translate.t(LABEL_FFPROBE_ENABLED), enabled) }
                    { config_field_optional!(ffprobe, translate.t(LABEL_FFPROBE_TIMEOUT), timeout) }
                    { config_field!(ffprobe, translate.t(LABEL_FFPROBE_ANALYZE_DURATION), analyze_duration) }
                    { config_field!(ffprobe, translate.t(LABEL_FFPROBE_PROBE_SIZE), probe_size) }
                    { config_field!(ffprobe, translate.t(LABEL_FFPROBE_LIVE_ANALYZE_DURATION), live_analyze_duration) }
                    { config_field!(ffprobe, translate.t(LABEL_FFPROBE_LIVE_PROBE_SIZE), live_probe_size) }
                </Card>
        };
        let probe_card = html! {
                <Card class="tp__config-view__card">
                    <h1>{translate.t(LABEL_PROBE)}</h1>
                    { config_field!(probe, translate.t(LABEL_MAX_ATTEMPTS_PROBE), max_attempts) }
                    { config_field!(probe, translate.t(LABEL_BACKOFF_JITTER_PERCENT), backoff_jitter_percent) }
                    { config_field!(probe, translate.t(LABEL_PROBE_USER_PRIORITY), user_priority) }
                    { config_field!(probe, translate.t(LABEL_PROBE_RETRY_BACKOFF_STEP_1), retry_backoff_step_1) }
                    { config_field!(probe, translate.t(LABEL_PROBE_RETRY_BACKOFF_STEP_2), retry_backoff_step_2) }
                    { config_field!(probe, translate.t(LABEL_PROBE_RETRY_BACKOFF_STEP_3), retry_backoff_step_3) }
                    { config_field!(probe, translate.t(LABEL_PROBE_RETRY_LOAD_RETRY_DELAY), retry_load_retry_delay) }
                    { config_field!(probe, translate.t(LABEL_PROBE_COOLDOWN), cooldown) }
                </Card>
        };
        let tmdb_card = html! {
                <Card class="tp__config-view__card">
                    <h1>{translate.t(LABEL_TMDB)}</h1>
                    { config_field_bool!(tmdb, translate.t(LABEL_ENABLED), enabled) }
                    { config_field_optional!(tmdb, translate.t(LABEL_API_KEY), api_key) }
                    { config_field!(tmdb, translate.t(LABEL_RATE_LIMIT_MS), rate_limit_ms) }
                    { config_field!(tmdb, translate.t(LABEL_CACHE_DURATION_DAYS), cache_duration_days) }
                    { config_field!(tmdb, translate.t(LABEL_LANGUAGE), language) }
                    { config_field!(tmdb, translate.t(LABEL_TMDB_COOLDOWN), cooldown) }
                    { config_field!(tmdb, translate.t(LABEL_TMDB_MATCH_THRESHOLD), match_threshold) }

                </Card>
        };
        let deezer_card = html! {
                <Card class="tp__config-view__card">
                    <h1>{translate.t(LABEL_DEEZER)}</h1>
                    { config_field_bool!(deezer, translate.t(LABEL_ENABLED), enabled) }
                    { config_field_bool!(deezer, translate.t(LABEL_SIMILAR_ARTISTS), similar_artists) }
                    { config_field!(deezer, translate.t(LABEL_RATE_LIMIT_PER_SEC), rate_limit_per_sec, "DEEZER_CONFIG.RATE_LIMIT_PER_SEC") }
                    { config_field!(deezer, translate.t(LABEL_CACHE_DURATION_DAYS), cache_days, "DEEZER_CONFIG.CACHE_DAYS") }
                </Card>
        };
        let musicbrainz_card = html! {
                <Card class="tp__config-view__card">
                    <h1>{translate.t(LABEL_MUSICBRAINZ)}</h1>
                    { config_field_bool!(musicbrainz, translate.t(LABEL_ENABLED), enabled) }
                    { config_field!(musicbrainz, translate.t(LABEL_CACHE_DURATION_DAYS), cache_days) }
                </Card>
        };
        let lastfm_card = html! {
                <Card class="tp__config-view__card">
                    <h1>{translate.t(LABEL_LASTFM)}</h1>
                    { config_field_bool!(lastfm, translate.t(LABEL_ENABLED), enabled) }
                    { config_field!(lastfm, translate.t(LABEL_CACHE_DURATION_DAYS), cache_days) }
                    { config_field!(lastfm, translate.t(LABEL_LANGUAGE), language) }
                    <div class="tp__metadata-update-config-view__hint">{translate.t(LABEL_LASTFM_API_KEY_HINT)}</div>
                </Card>
        };
        let imdb_card = html! {
                <Card class="tp__config-view__card">
                    <h1>{translate.t(LABEL_IMDB_RATINGS)}</h1>
                    { config_field_bool!(imdb, translate.t(LABEL_IMDB_ENABLED), enabled) }
                    { config_field!(imdb, translate.t(LABEL_IMDB_URL), url) }
                    { config_field!(imdb, translate.t(LABEL_IMDB_MIN_VOTES), min_votes) }
                    { config_field_child!(translate.t(LABEL_IMDB_RATING_SOURCE), dto_field_id(imdb, "rating_source"), {
                        html! { <div><Chip label={translate.t(imdb_rating_source_label_key(imdb.rating_source))} /></div> }
                    }) }
                    { config_field_bool!(imdb, translate.t(LABEL_IMDB_REPLACE_RATING), replace_rating) }
                </Card>
        };
        let settings_general = html! {
                <Card class="tp__config-view__card">
                    <h1>{translate.t(LABEL_SETTINGS)}</h1>
                    { config_field!(form_state.form, translate.t(LABEL_METADATA_PATH), cache_path) }
                    { config_field!(form_state.form, translate.t(LABEL_NO_CHANGE_CACHE_TTL_SECS), no_change_cache_ttl_secs) }
                </Card>
        };
        let settings_queue = html! {
                <Card class="tp__config-view__card">
                    <h1>{translate.t(LABEL_SETTINGS)}</h1>
                    { config_field!(form_state.form, translate.t(LABEL_RETRY_DELAY), retry_delay) }
                    { config_field!(form_state.form, translate.t(LABEL_MAX_QUEUE_SIZE), max_queue_size) }
                    { config_field!(form_state.form, translate.t(LABEL_WORKER_IDLE_TIMEOUT), worker_idle_timeout) }
                    { config_field!(form_state.form, translate.t(LABEL_PROBE_FAIRNESS_RESOLVE_BURST), probe_fairness_resolve_burst) }
                </Card>
        };
        let log_card = html! {
                <Card class="tp__config-view__card">
                    <h1>{translate.t(LABEL_LOG)}</h1>
                    { config_field!(log, translate.t(LABEL_QUEUE_LOG_INTERVAL), queue_interval) }
                    { config_field!(log, translate.t(LABEL_PROGRESS_LOG_INTERVAL), progress_interval) }
                </Card>
        };
        let resolve_card = html! {
                <Card class="tp__config-view__card">
                    <h1>{translate.t(LABEL_RESOLVE)}</h1>
                    { config_field!(resolve, translate.t(LABEL_MAX_ATTEMPTS_RESOLVE), max_attempts) }
                    { config_field!(resolve, translate.t(LABEL_RESOLVE_MIN_RETRY_BASE), min_retry_base) }
                    { config_field!(resolve, translate.t(LABEL_MAX_RESOLVE_RETRY_BACKOFF), max_retry_backoff) }
                    { config_field!(resolve, translate.t(LABEL_RESOLVE_EXHAUSTION_RESET_GAP), exhaustion_reset_gap) }
                </Card>
        };
        let general = html! { <>{ settings_general }{ log_card }</> };
        let movies_and_series = html! { <>{ tmdb_card }{ imdb_card }</> };
        let analysis = html! { <>{ ffprobe_card }{ probe_card }</> };
        let music = html! { <>{ deezer_card }{ musicbrainz_card }{ lastfm_card }</> };
        let queue_and_retries = html! { <>{ settings_queue }{ resolve_card }</> };
        (general, movies_and_series, analysis, music, queue_and_retries)
    };

    let render_edit_tabs = || {
        let jitter_error_text = (*backoff_jitter_error).clone();
        let jitter_error_state = backoff_jitter_error.clone();
        let jitter_probe_state = probe_state.clone();
        let translate_for_cb = translate.clone();
        let jitter_label = translate.t(LABEL_BACKOFF_JITTER_PERCENT);
        let jitter_field_id = dto_field_id(&jitter_probe_state.form, "backoff_jitter_percent");
        let rating_source_options = Rc::new(vec![
            DropDownOption::new(
                imdb_rating_source_id(ImdbRatingSource::ImdbThenProvider),
                html! { translate.t(LABEL_IMDB_RATING_SOURCE_IMDB_THEN_PROVIDER) },
                imdb_state.form.rating_source == ImdbRatingSource::ImdbThenProvider,
            ),
            DropDownOption::new(
                imdb_rating_source_id(ImdbRatingSource::ImdbThenTmdbThenProvider),
                html! { translate.t(LABEL_IMDB_RATING_SOURCE_IMDB_THEN_TMDB_THEN_PROVIDER) },
                imdb_state.form.rating_source == ImdbRatingSource::ImdbThenTmdbThenProvider,
            ),
            DropDownOption::new(
                imdb_rating_source_id(ImdbRatingSource::Imdb),
                html! { translate.t(LABEL_IMDB_RATING_SOURCE_IMDB) },
                imdb_state.form.rating_source == ImdbRatingSource::Imdb,
            ),
            DropDownOption::new(
                imdb_rating_source_id(ImdbRatingSource::Provider),
                html! { translate.t(LABEL_IMDB_RATING_SOURCE_PROVIDER) },
                imdb_state.form.rating_source == ImdbRatingSource::Provider,
            ),
        ]);
        let set_rating_source = {
            let imdb_state = imdb_state.clone();
            Callback::from(move |(_, selection): (String, DropDownSelection)| {
                if let DropDownSelection::Single(id) = selection {
                    if let Some(source) = imdb_rating_source_from_id(&id) {
                        imdb_state.dispatch(ImdbConfigFormAction::RatingSource(source));
                    }
                }
            })
        };

        let deezer_rate_change = {
            let deezer_state = deezer_state.clone();
            Callback::from(move |value: Option<i64>| {
                let clamped = value.unwrap_or(5).clamp(1, 10);
                if let Ok(parsed) = u32::try_from(clamped) {
                    deezer_state.dispatch(DeezerConfigFormAction::RateLimitPerSec(parsed));
                }
            })
        };
        let deezer_cache_change = {
            let deezer_state = deezer_state.clone();
            Callback::from(move |value: Option<i64>| {
                if let Ok(parsed) = u32::try_from(value.unwrap_or(0)) {
                    deezer_state.dispatch(DeezerConfigFormAction::CacheDays(parsed));
                }
            })
        };

        let ffprobe_card = html! {
                <Card class="tp__config-view__card">
                    <h1>{translate.t(LABEL_FFPROBE)}</h1>
                    { edit_field_bool!(ffprobe_state, translate.t(LABEL_FFPROBE_ENABLED), enabled, FfprobeConfigFormAction::Enabled) }
                    { edit_field_number_option_u64!(ffprobe_state, translate.t(LABEL_FFPROBE_TIMEOUT), timeout, FfprobeConfigFormAction::Timeout) }
                    { edit_field_text!(ffprobe_state, translate.t(LABEL_FFPROBE_ANALYZE_DURATION), analyze_duration, FfprobeConfigFormAction::AnalyzeDuration) }
                    { edit_field_text!(ffprobe_state, translate.t(LABEL_FFPROBE_PROBE_SIZE), probe_size, FfprobeConfigFormAction::ProbeSize) }
                    { edit_field_text!(ffprobe_state, translate.t(LABEL_FFPROBE_LIVE_ANALYZE_DURATION), live_analyze_duration, FfprobeConfigFormAction::LiveAnalyzeDuration) }
                    { edit_field_text!(ffprobe_state, translate.t(LABEL_FFPROBE_LIVE_PROBE_SIZE), live_probe_size, FfprobeConfigFormAction::LiveProbeSize) }
                </Card>
        };
        let probe_card = html! {
                <Card class="tp__config-view__card">
                    <h1>{translate.t(LABEL_PROBE)}</h1>
                    { edit_field_number_u8!(probe_state, translate.t(LABEL_MAX_ATTEMPTS_PROBE), max_attempts, ProbeConfigFormAction::MaxAttempts) }
                    { edit_field_number_i8!(probe_state, translate.t(LABEL_PROBE_USER_PRIORITY), user_priority, ProbeConfigFormAction::UserPriority) }
                    <div class="tp__form-field tp__form-field__number">
                        <NumberInput
                            label={Some(jitter_label)}
                            name={"backoff_jitter_percent"}
                            field_id={Some(jitter_field_id)}
                            value={Some(i64::from(jitter_probe_state.form.backoff_jitter_percent))}
                            on_change={Callback::from(move |value: Option<i64>| {
                                match value {
                                    Some(raw) if !(0..=95).contains(&raw) => {
                                        jitter_error_state.set(Some(translate_for_cb.t(BACKOFF_JITTER_PERCENT_VALIDATION_KEY)));
                                    }
                                    Some(raw) => {
                                        jitter_error_state.set(None);
                                        if let Ok(parsed) = u8::try_from(raw) {
                                            jitter_probe_state.dispatch(ProbeConfigFormAction::BackoffJitterPercent(parsed));
                                        }
                                    }
                                    None => {
                                        jitter_error_state.set(None);
                                        jitter_probe_state.dispatch(ProbeConfigFormAction::BackoffJitterPercent(0));
                                    }
                                }
                            })}
                        />
                        {
                            if let Some(error_text) = jitter_error_text {
                                html! { <div class="tp__error-text">{error_text}</div> }
                            } else {
                                html! {}
                            }
                        }
                    </div>
                    { edit_field_text!(probe_state, translate.t(LABEL_PROBE_RETRY_BACKOFF_STEP_1), retry_backoff_step_1, ProbeConfigFormAction::RetryBackoffStep1) }
                    { edit_field_text!(probe_state, translate.t(LABEL_PROBE_RETRY_BACKOFF_STEP_2), retry_backoff_step_2, ProbeConfigFormAction::RetryBackoffStep2) }
                    { edit_field_text!(probe_state, translate.t(LABEL_PROBE_RETRY_BACKOFF_STEP_3), retry_backoff_step_3, ProbeConfigFormAction::RetryBackoffStep3) }
                    { edit_field_text!(probe_state, translate.t(LABEL_PROBE_RETRY_LOAD_RETRY_DELAY), retry_load_retry_delay, ProbeConfigFormAction::RetryLoadRetryDelay) }
                    { edit_field_text!(probe_state, translate.t(LABEL_PROBE_COOLDOWN), cooldown, ProbeConfigFormAction::Cooldown) }
                </Card>
        };
        let tmdb_card = html! {
                <Card class="tp__config-view__card">
                    <h1>{translate.t(LABEL_TMDB)}</h1>
                    { edit_field_bool!(tmdb_state, translate.t(LABEL_ENABLED), enabled, TmdbConfigFormAction::Enabled) }
                    { edit_field_text_option!(tmdb_state, translate.t(LABEL_API_KEY), api_key, TmdbConfigFormAction::ApiKey, true) }
                    { edit_field_number_u64!(tmdb_state, translate.t(LABEL_RATE_LIMIT_MS), rate_limit_ms, TmdbConfigFormAction::RateLimitMs) }
                    { edit_field_number!(tmdb_state, translate.t(LABEL_CACHE_DURATION_DAYS), cache_duration_days, TmdbConfigFormAction::CacheDurationDays) }
                    { edit_field_text!(tmdb_state, translate.t(LABEL_LANGUAGE), language, TmdbConfigFormAction::Language) }
                    { edit_field_text!(tmdb_state, translate.t(LABEL_TMDB_COOLDOWN), cooldown, TmdbConfigFormAction::Cooldown) }
                    { edit_field_number_u16!(tmdb_state, translate.t(LABEL_TMDB_MATCH_THRESHOLD), match_threshold, TmdbConfigFormAction::MatchThreshold) }
                </Card>
        };
        let deezer_card = html! {
                <Card class="tp__config-view__card">
                    <h1>{translate.t(LABEL_DEEZER)}</h1>
                    { edit_field_bool!(deezer_state, translate.t(LABEL_ENABLED), enabled, DeezerConfigFormAction::Enabled) }
                    { edit_field_bool!(deezer_state, translate.t(LABEL_SIMILAR_ARTISTS), similar_artists, DeezerConfigFormAction::SimilarArtists) }
                    <div class="tp__form-field tp__form-field__number">
                        <NumberInput
                            label={Some(translate.t(LABEL_RATE_LIMIT_PER_SEC))}
                            name={"rate_limit_per_sec"}
                            field_id={Some(dto_field_id(&deezer_state.form, "rate_limit_per_sec"))}
                            hint_key={Some("DEEZER_CONFIG.RATE_LIMIT_PER_SEC".to_string())}
                            value={Some(i64::from(deezer_state.form.rate_limit_per_sec))}
                            min_i64={Some(1)}
                            max_i64={Some(10)}
                            on_change={deezer_rate_change.clone()}
                        />
                    </div>
                    <div class="tp__form-field tp__form-field__number">
                        <NumberInput
                            label={Some(translate.t(LABEL_CACHE_DURATION_DAYS))}
                            name={"cache_days"}
                            field_id={Some(dto_field_id(&deezer_state.form, "cache_days"))}
                            hint_key={Some("DEEZER_CONFIG.CACHE_DAYS".to_string())}
                            value={Some(i64::from(deezer_state.form.cache_days))}
                            min_i64={Some(0)}
                            on_change={deezer_cache_change.clone()}
                        />
                    </div>
                </Card>
        };
        let musicbrainz_card = html! {
                <Card class="tp__config-view__card">
                    <h1>{translate.t(LABEL_MUSICBRAINZ)}</h1>
                    { edit_field_bool!(musicbrainz_state, translate.t(LABEL_ENABLED), enabled, MusicBrainzConfigFormAction::Enabled) }
                    { edit_field_number_u32!(musicbrainz_state, translate.t(LABEL_CACHE_DURATION_DAYS), cache_days, MusicBrainzConfigFormAction::CacheDays) }
                </Card>
        };
        let lastfm_card = html! {
                <Card class="tp__config-view__card">
                    <h1>{translate.t(LABEL_LASTFM)}</h1>
                    { edit_field_bool!(lastfm_state, translate.t(LABEL_ENABLED), enabled, LastFmInfoConfigFormAction::Enabled) }
                    { edit_field_number_u32!(lastfm_state, translate.t(LABEL_CACHE_DURATION_DAYS), cache_days, LastFmInfoConfigFormAction::CacheDays) }
                    { edit_field_text!(lastfm_state, translate.t(LABEL_LANGUAGE), language, LastFmInfoConfigFormAction::Language) }
                    <div class="tp__metadata-update-config-view__hint">{translate.t(LABEL_LASTFM_API_KEY_HINT)}</div>
                </Card>
        };
        let imdb_card = html! {
                <Card class="tp__config-view__card">
                    <h1>{translate.t(LABEL_IMDB_RATINGS)}</h1>
                    { edit_field_bool!(imdb_state, translate.t(LABEL_IMDB_ENABLED), enabled, ImdbConfigFormAction::Enabled) }
                    { edit_field_text!(imdb_state, translate.t(LABEL_IMDB_URL), url, ImdbConfigFormAction::Url) }
                    { edit_field_number_u32!(imdb_state, translate.t(LABEL_IMDB_MIN_VOTES), min_votes, ImdbConfigFormAction::MinVotes) }
                    { config_field_child!(translate.t(LABEL_IMDB_RATING_SOURCE), dto_field_id(&imdb_state.form, "rating_source"), {
                        html! { <Select name="rating_source" aria_label={Some(translate.t(LABEL_IMDB_RATING_SOURCE))} multi_select={false} options={rating_source_options} on_select={set_rating_source} /> }
                    }) }
                    { edit_field_bool!(imdb_state, translate.t(LABEL_IMDB_REPLACE_RATING), replace_rating, ImdbConfigFormAction::ReplaceRating) }
                </Card>
        };
        let settings_general = html! {
                <Card class="tp__config-view__card">
                    <h1>{translate.t(LABEL_SETTINGS)}</h1>
                    { edit_field_text!(form_state, translate.t(LABEL_METADATA_PATH), cache_path, MetadataUpdateConfigFormAction::Path) }
                    { edit_field_number_u64!(form_state, translate.t(LABEL_NO_CHANGE_CACHE_TTL_SECS), no_change_cache_ttl_secs, MetadataUpdateConfigFormAction::NoChangeCacheTtlSecs) }
                </Card>
        };
        let settings_queue = html! {
                <Card class="tp__config-view__card">
                    <h1>{translate.t(LABEL_SETTINGS)}</h1>
                    { edit_field_text!(form_state, translate.t(LABEL_RETRY_DELAY), retry_delay, MetadataUpdateConfigFormAction::RetryDelay) }
                    { edit_field_number_usize!(form_state, translate.t(LABEL_MAX_QUEUE_SIZE), max_queue_size, MetadataUpdateConfigFormAction::MaxQueueSize) }
                    { edit_field_text!(form_state, translate.t(LABEL_WORKER_IDLE_TIMEOUT), worker_idle_timeout, MetadataUpdateConfigFormAction::WorkerIdleTimeout) }
                    { edit_field_number_usize!(form_state, translate.t(LABEL_PROBE_FAIRNESS_RESOLVE_BURST), probe_fairness_resolve_burst, MetadataUpdateConfigFormAction::ProbeFairnessResolveBurst) }
                </Card>
        };
        let log_card = html! {
                <Card class="tp__config-view__card">
                    <h1>{translate.t(LABEL_LOG)}</h1>
                    { edit_field_text!(log_state, translate.t(LABEL_QUEUE_LOG_INTERVAL), queue_interval, MetadataLogConfigFormAction::QueueInterval) }
                    { edit_field_text!(log_state, translate.t(LABEL_PROGRESS_LOG_INTERVAL), progress_interval, MetadataLogConfigFormAction::ProgressInterval) }
                </Card>
        };
        let resolve_card = html! {
                <Card class="tp__config-view__card">
                    <h1>{translate.t(LABEL_RESOLVE)}</h1>
                    { edit_field_number_u8!(resolve_state, translate.t(LABEL_MAX_ATTEMPTS_RESOLVE), max_attempts, ResolveConfigFormAction::MaxAttempts) }
                    { edit_field_text!(resolve_state, translate.t(LABEL_RESOLVE_MIN_RETRY_BASE), min_retry_base, ResolveConfigFormAction::MinRetryBase) }
                    { edit_field_text!(resolve_state, translate.t(LABEL_MAX_RESOLVE_RETRY_BACKOFF), max_retry_backoff, ResolveConfigFormAction::MaxRetryBackoff) }
                    { edit_field_text!(resolve_state, translate.t(LABEL_RESOLVE_EXHAUSTION_RESET_GAP), exhaustion_reset_gap, ResolveConfigFormAction::ExhaustionResetGap) }
                </Card>
        };
        let general = html! { <>{ settings_general }{ log_card }</> };
        let movies_and_series = html! { <>{ tmdb_card }{ imdb_card }</> };
        let analysis = html! { <>{ ffprobe_card }{ probe_card }</> };
        let music = html! { <>{ deezer_card }{ musicbrainz_card }{ lastfm_card }</> };
        let queue_and_retries = html! { <>{ settings_queue }{ resolve_card }</> };
        (general, movies_and_series, analysis, music, queue_and_retries)
    };

    let (general, movies_and_series, analysis, music, queue_and_retries) =
        if *config_view_ctx.edit_mode { render_edit_tabs() } else { render_view_tabs() };
    let tabs = Rc::new(vec![
        ConfigTab { id: TAB_GENERAL, title_key: LABEL_TAB_GENERAL, icon: "Metadata", children: general },
        ConfigTab {
            id: TAB_MOVIES_SERIES,
            title_key: LABEL_TAB_MOVIES_SERIES,
            icon: "Movie",
            children: movies_and_series,
        },
        ConfigTab { id: TAB_ANALYSIS, title_key: LABEL_TAB_ANALYSIS, icon: "Search", children: analysis },
        ConfigTab { id: TAB_MUSIC, title_key: LABEL_TAB_MUSIC, icon: "Music", children: music },
        ConfigTab {
            id: TAB_QUEUE_RETRIES,
            title_key: LABEL_TAB_QUEUE_RETRIES,
            icon: "Refresh",
            children: queue_and_retries,
        },
    ]);

    html! {
        <div class="tp__metadata-update-config-view tp__config-view-page">
            <div class="tp__config-view-page__title">{translate.t(ConfigPage::MetadataUpdate.title_key())}</div>
            <ConfigTabs tabs={tabs} />
        </div>
    }
}
