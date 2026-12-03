//! Form of a shared EPG source block (a top-level `epg_sources` entry).

use crate::{
    app::components::{config::HasFormData, BlockId, BlockInstance, Card, EditMode, SourceEditorContext, TextButton},
    config_field, config_field_bool, config_field_optional, edit_field_bool, edit_field_number_i16,
    edit_field_number_u32, edit_field_number_u8, edit_field_text, edit_field_text_option, generate_form_reducer,
    hooks::use_service_context,
    i18n::use_translation,
};
use shared::model::{
    ConfigEpgQualityDto, ConfigEpgSourceDto, EpgSourceTestRequestDto, EpgSourceTypeDto, EpgUpdateRequestDto,
    InputRefreshPolicy,
};
use std::{collections::BTreeMap, rc::Rc};
use yew::{
    component, html, platform::spawn_local, use_context, use_effect_with, use_reducer, use_state, Callback, Html,
    Properties, UseReducerHandle,
};

const LABEL_NAME: &str = "LABEL.NAME";
const LABEL_ENABLED: &str = "LABEL.ENABLED";
const LABEL_URL: &str = "LABEL.EPG_SOURCE_URL";
const LABEL_ICS: &str = "LABEL.EPG_SOURCE_ICS";
const LABEL_CHANNEL_ID: &str = "LABEL.EPG_SOURCE_CHANNEL_ID";
const LABEL_CACHE_DURATION: &str = "LABEL.CACHE_DURATION";
const LABEL_TIME_SHIFT: &str = "LABEL.EPG_SOURCE_TIME_SHIFT";
const LABEL_PAST_RETENTION: &str = "LABEL.EPG_SOURCE_PAST_RETENTION";
const LABEL_FUTURE_RETENTION: &str = "LABEL.EPG_SOURCE_FUTURE_RETENTION";
const LABEL_PRIORITY: &str = "LABEL.PRIORITY";
const LABEL_LOGO_OVERRIDE: &str = "LABEL.EPG_LOGO_OVERRIDE";
const LABEL_QUALITY: &str = "LABEL.EPG_SOURCE_QUALITY";
const LABEL_MIN_CHANNELS: &str = "LABEL.EPG_SOURCE_MIN_CHANNELS";
const LABEL_MIN_CHANNELS_PERCENT: &str = "LABEL.EPG_SOURCE_MIN_CHANNELS_PERCENT";
const LABEL_MIN_PROGRAMMES_PERCENT: &str = "LABEL.EPG_SOURCE_MIN_PROGRAMMES_PERCENT";
const LABEL_REQUIRE_FUTURE: &str = "LABEL.EPG_SOURCE_REQUIRE_FUTURE_PROGRAMMES";

/// The editable fields of a shared EPG source, flattened for the form macros.
#[derive(Debug, Clone, PartialEq)]
pub struct EpgSourceBlockForm {
    pub name: String,
    pub enabled: bool,
    pub ics: bool,
    pub url: String,
    pub channel_id: Option<String>,
    pub cache_duration: Option<String>,
    pub time_shift: Option<String>,
    pub past_retention: Option<String>,
    pub future_retention: Option<String>,
    pub priority: i16,
    pub logo_override: bool,
    pub quality_enabled: bool,
    pub min_channels: u32,
    pub min_channels_percent: u8,
    pub min_programmes_percent: u8,
    pub require_future_programmes: bool,
}

impl Default for EpgSourceBlockForm {
    fn default() -> Self { Self::from(&ConfigEpgSourceDto::default()) }
}

impl From<&ConfigEpgSourceDto> for EpgSourceBlockForm {
    fn from(dto: &ConfigEpgSourceDto) -> Self {
        let quality = dto.quality.unwrap_or_default();
        Self {
            name: dto.name.to_string(),
            enabled: dto.enabled,
            ics: dto.source_type == EpgSourceTypeDto::Ics,
            url: dto.url.clone(),
            channel_id: dto.channel_id.clone(),
            cache_duration: dto.cache_duration.clone(),
            time_shift: dto.time_shift.clone(),
            past_retention: dto.past_retention.clone(),
            future_retention: dto.future_retention.clone(),
            priority: dto.priority,
            logo_override: dto.logo_override,
            quality_enabled: dto.quality.is_some_and(|quality| quality.enabled),
            min_channels: quality.min_channels,
            min_channels_percent: quality.min_channels_percent,
            min_programmes_percent: quality.min_programmes_percent,
            require_future_programmes: quality.require_future_programmes,
        }
    }
}

impl EpgSourceBlockForm {
    /// Applies the form onto `base`, keeping the fields the form does not show (headers, method, ICS options).
    fn apply_to(&self, base: &ConfigEpgSourceDto) -> ConfigEpgSourceDto {
        let blank_to_none = |value: &Option<String>| value.clone().filter(|value| !value.trim().is_empty());
        ConfigEpgSourceDto {
            name: self.name.trim().into(),
            enabled: self.enabled,
            source_type: if self.ics { EpgSourceTypeDto::Ics } else { EpgSourceTypeDto::Xmltv },
            url: self.url.trim().to_string(),
            channel_id: if self.ics { blank_to_none(&self.channel_id) } else { None },
            cache_duration: blank_to_none(&self.cache_duration),
            time_shift: blank_to_none(&self.time_shift),
            past_retention: blank_to_none(&self.past_retention),
            future_retention: blank_to_none(&self.future_retention),
            priority: self.priority,
            logo_override: self.logo_override,
            quality: self.quality_enabled.then_some(ConfigEpgQualityDto {
                enabled: true,
                min_channels: self.min_channels,
                min_channels_percent: self.min_channels_percent.min(100),
                min_programmes_percent: self.min_programmes_percent.min(100),
                require_future_programmes: self.require_future_programmes,
            }),
            ics: if self.ics { base.ics.clone() } else { None },
            channel_title: if self.ics { base.channel_title.clone() } else { None },
            match_names: if self.ics { base.match_names.clone() } else { Vec::new() },
            ..base.clone()
        }
    }
}

generate_form_reducer!(
    state: EpgSourceBlockFormState { form: EpgSourceBlockForm },
    action_name: EpgSourceBlockFormAction,
    fields {
        Name => name: String,
        Enabled => enabled: bool,
        Ics => ics: bool,
        Url => url: String,
        ChannelId => channel_id: Option<String>,
        CacheDuration => cache_duration: Option<String>,
        TimeShift => time_shift: Option<String>,
        PastRetention => past_retention: Option<String>,
        FutureRetention => future_retention: Option<String>,
        Priority => priority: i16,
        LogoOverride => logo_override: bool,
        QualityEnabled => quality_enabled: bool,
        MinChannels => min_channels: u32,
        MinChannelsPercent => min_channels_percent: u8,
        MinProgrammesPercent => min_programmes_percent: u8,
        RequireFutureProgrammes => require_future_programmes: bool,
    }
);

#[derive(Properties, PartialEq, Clone)]
pub struct ConfigEpgSourceViewProps {
    pub(crate) block_id: BlockId,
    pub(crate) source: Rc<ConfigEpgSourceDto>,
    #[prop_or(true)]
    pub(crate) allow_write: bool,
}

#[component]
pub fn ConfigEpgSourceView(props: &ConfigEpgSourceViewProps) -> Html {
    let translate = use_translation();
    let services = use_service_context();
    let source_editor_ctx = use_context::<SourceEditorContext>().expect("SourceEditorContext not found");
    let busy = use_state(|| false);

    let form_state: UseReducerHandle<EpgSourceBlockFormState> =
        use_reducer(|| EpgSourceBlockFormState { form: EpgSourceBlockForm::default(), modified: false });
    {
        let form_state = form_state.clone();
        use_effect_with(props.source.clone(), move |source| {
            form_state.dispatch(EpgSourceBlockFormAction::SetAll(EpgSourceBlockForm::from(source.as_ref())));
            || ()
        });
    }

    let handle_apply = {
        let source_editor_ctx = source_editor_ctx.clone();
        let form_state = form_state.clone();
        let base = props.source.clone();
        let block_id = props.block_id;
        let services = services.clone();
        let translate = translate.clone();
        Callback::from(move |_| {
            let form = form_state.data();
            if form.name.trim().is_empty() || form.url.trim().is_empty() {
                services.toastr.error(translate.t("MESSAGES.SOURCE_EDITOR.EPG_SOURCE_NAME_AND_URL_MANDATORY"));
                return;
            }
            let dto = form.apply_to(&base);
            source_editor_ctx.on_form_change.emit((block_id, BlockInstance::EpgSource(Rc::new(dto))));
            source_editor_ctx.edit_mode.set(EditMode::Inactive);
        })
    };

    let handle_cancel = {
        let source_editor_ctx = source_editor_ctx.clone();
        Callback::from(move |_| source_editor_ctx.edit_mode.set(EditMode::Inactive))
    };

    let handle_test = {
        let form_state = form_state.clone();
        let services = services.clone();
        let translate = translate.clone();
        let busy = busy.clone();
        let base = props.source.clone();
        Callback::from(move |_| {
            let form = form_state.data().clone();
            if form.url.trim().is_empty() {
                return;
            }
            let request = EpgSourceTestRequestDto {
                source_type: if form.ics { EpgSourceTypeDto::Ics } else { EpgSourceTypeDto::Xmltv },
                url: form.url.trim().to_string(),
                headers: base
                    .headers
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect::<BTreeMap<_, _>>(),
                channel_id: form.channel_id.clone(),
            };
            let services = services.clone();
            let translate = translate.clone();
            let busy = busy.clone();
            busy.set(true);
            spawn_local(async move {
                match services.playlist.test_epg_source(&request).await {
                    Ok(Some(result)) if result.ok => services.toastr.success(format!(
                        "{}: {} / {}",
                        translate.t("MESSAGES.SOURCE_EDITOR.EPG_SOURCE_TEST_OK"),
                        result.channel_count,
                        result.programme_count
                    )),
                    Ok(Some(result)) => services.toastr.error(format!(
                        "{}: {}",
                        translate.t("MESSAGES.SOURCE_EDITOR.EPG_SOURCE_TEST_FAILED"),
                        result.error.unwrap_or_default()
                    )),
                    Ok(None) => services.toastr.error(translate.t("MESSAGES.SOURCE_EDITOR.EPG_SOURCE_TEST_FAILED")),
                    Err(err) => services.toastr.error(err.to_string()),
                }
                busy.set(false);
            });
        })
    };

    let refresh = |force: bool| {
        let services = services.clone();
        let translate = translate.clone();
        let name = props.source.name.to_string();
        Callback::from(move |_| {
            if name.trim().is_empty() {
                return;
            }
            let request = EpgUpdateRequestDto {
                epg_sources: vec![name.clone()],
                policy: if force { InputRefreshPolicy::FORCE } else { InputRefreshPolicy::REFRESH },
                ..EpgUpdateRequestDto::default()
            };
            let services = services.clone();
            let translate = translate.clone();
            spawn_local(async move {
                match services.playlist.update_epg(&request).await {
                    Ok(()) => services.toastr.success(translate.t("MESSAGES.EPG_UPDATE_STARTED")),
                    Err(err) => services.toastr.error(err.to_string()),
                }
            });
        })
    };

    let form = &form_state.form;
    let body = if props.allow_write {
        html! {
            <>
            <Card class="tp__config-view__card">
                { edit_field_text!(form_state, translate.t(LABEL_NAME), name, EpgSourceBlockFormAction::Name) }
                { edit_field_bool!(form_state, translate.t(LABEL_ENABLED), enabled, EpgSourceBlockFormAction::Enabled) }
                { edit_field_bool!(form_state, translate.t(LABEL_ICS), ics, EpgSourceBlockFormAction::Ics) }
                { edit_field_text!(form_state, translate.t(LABEL_URL), url, EpgSourceBlockFormAction::Url) }
                if form.ics {
                    { edit_field_text_option!(form_state, translate.t(LABEL_CHANNEL_ID), channel_id, EpgSourceBlockFormAction::ChannelId) }
                }
                { edit_field_text_option!(form_state, translate.t(LABEL_CACHE_DURATION), cache_duration, EpgSourceBlockFormAction::CacheDuration) }
                { edit_field_text_option!(form_state, translate.t(LABEL_TIME_SHIFT), time_shift, EpgSourceBlockFormAction::TimeShift) }
                { edit_field_text_option!(form_state, translate.t(LABEL_PAST_RETENTION), past_retention, EpgSourceBlockFormAction::PastRetention) }
                { edit_field_text_option!(form_state, translate.t(LABEL_FUTURE_RETENTION), future_retention, EpgSourceBlockFormAction::FutureRetention) }
                { edit_field_number_i16!(form_state, translate.t(LABEL_PRIORITY), priority, EpgSourceBlockFormAction::Priority) }
                { edit_field_bool!(form_state, translate.t(LABEL_LOGO_OVERRIDE), logo_override, EpgSourceBlockFormAction::LogoOverride) }
            </Card>
            <Card class="tp__config-view__card">
                { edit_field_bool!(form_state, translate.t(LABEL_QUALITY), quality_enabled, EpgSourceBlockFormAction::QualityEnabled) }
                if form.quality_enabled {
                    { edit_field_number_u32!(form_state, translate.t(LABEL_MIN_CHANNELS), min_channels, EpgSourceBlockFormAction::MinChannels) }
                    { edit_field_number_u8!(form_state, translate.t(LABEL_MIN_CHANNELS_PERCENT), min_channels_percent, EpgSourceBlockFormAction::MinChannelsPercent) }
                    { edit_field_number_u8!(form_state, translate.t(LABEL_MIN_PROGRAMMES_PERCENT), min_programmes_percent, EpgSourceBlockFormAction::MinProgrammesPercent) }
                    { edit_field_bool!(form_state, translate.t(LABEL_REQUIRE_FUTURE), require_future_programmes, EpgSourceBlockFormAction::RequireFutureProgrammes) }
                }
            </Card>
            </>
        }
    } else {
        html! {
            <Card class="tp__config-view__card">
                { config_field!(form, translate.t(LABEL_NAME), name) }
                { config_field_bool!(form, translate.t(LABEL_ENABLED), enabled) }
                { config_field!(form, translate.t(LABEL_URL), url) }
                { config_field_optional!(form, translate.t(LABEL_CACHE_DURATION), cache_duration) }
                { config_field_optional!(form, translate.t(LABEL_TIME_SHIFT), time_shift) }
                { config_field!(form, translate.t(LABEL_PRIORITY), priority) }
                { config_field_bool!(form, translate.t(LABEL_QUALITY), quality_enabled) }
            </Card>
        }
    };

    html! {
        <div class="tp__source-editor-form tp__config-view-page">
            <div class="tp__source-editor-form__toolbar tp__form-page__toolbar">
                <TextButton class="secondary" name="cancel_epg_source" icon="Cancel"
                    title={translate.t("LABEL.CANCEL")} onclick={handle_cancel} />
                <TextButton class="secondary" name="test_epg_source" icon="Refresh"
                    title={translate.t("LABEL.TEST")} onclick={handle_test} />
                if props.allow_write {
                    <TextButton class="secondary" name="refresh_epg_source" icon="Refresh"
                        title={translate.t("LABEL.REFRESH_NOW")} onclick={refresh(false)} />
                    <TextButton class="secondary" name="force_refresh_epg_source" icon="Refresh"
                        title={translate.t("LABEL.FORCE_REFRESH")} onclick={refresh(true)} />
                    <TextButton class="primary" name="apply_epg_source" icon="Accept"
                        title={translate.t("LABEL.OK")} onclick={handle_apply} />
                }
            </div>
            <div class={if *busy { "tp__input-form__body tp__busy" } else { "tp__input-form__body" }}>
                { body }
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn form_round_trip_keeps_hidden_fields() {
        let mut base = ConfigEpgSourceDto {
            name: "guide".into(),
            url: "http://example.com/guide.xml".to_string(),
            cache_duration: Some("6h".to_string()),
            ..ConfigEpgSourceDto::default()
        };
        base.headers.insert("X-Token".to_string(), "secret".to_string());
        let form = EpgSourceBlockForm::from(&base);
        let applied = form.apply_to(&base);
        assert_eq!(applied.headers, base.headers, "headers are not on the form and must survive");
        assert_eq!(applied.cache_duration, base.cache_duration);
        assert_eq!(applied.quality, None);
    }

    #[test]
    fn enabling_quality_writes_a_bounded_block() {
        let base = ConfigEpgSourceDto { name: "guide".into(), url: "http://e/g.xml".into(), ..Default::default() };
        let mut form = EpgSourceBlockForm::from(&base);
        form.quality_enabled = true;
        form.min_channels_percent = 150;
        let quality = form.apply_to(&base).quality.expect("quality block");
        assert_eq!(quality.min_channels_percent, 100);
    }
}
