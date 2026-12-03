use crate::{
    app::components::{Card, Chip, NoContent, TextButton},
    config_field, config_field_bool, config_field_child, config_field_optional,
    hooks::use_service_context,
    i18n::use_translation,
};
use shared::model::{EpgConfigDto, EpgSmartMatchConfigDto, EpgSourceEntryDto, EpgUpdateRequestDto, InputRefreshPolicy};
use yew::{platform::spawn_local, prelude::*};

#[derive(Properties, PartialEq, Clone)]
pub struct EpgConfigViewProps {
    #[prop_or_default]
    pub epg: Option<EpgConfigDto>,
}

#[component]
pub fn EpgConfigView(props: &EpgConfigViewProps) -> Html {
    let translate = use_translation();
    let services = use_service_context();

    // Refreshes the shared sources this input links, or every source when it links none.
    let refresh = |force: bool| {
        let services = services.clone();
        let translate = translate.clone();
        let epg_sources: Vec<String> =
            props.epg.iter().flat_map(EpgConfigDto::linked_source_names).map(ToString::to_string).collect();
        Callback::from(move |_| {
            let request = EpgUpdateRequestDto {
                epg_sources: epg_sources.clone(),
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

    let render_sources = |sources: Option<&Vec<EpgSourceEntryDto>>| {
        let render_empty_sources = || {
            html! {
                <Card class="tp__config-view__card">
                    <h1>{translate.t("LABEL.SOURCES")}</h1>
                    <NoContent />
                </Card>
            }
        };

        if let Some(sources) = sources {
            if sources.is_empty() {
                render_empty_sources()
            } else {
                html! {
                  for (idx, entry) in sources.iter().enumerate() {
                    {
                        match entry {
                            EpgSourceEntryDto::LegacyInline(entry) => html! {
                                <Card key={format!("inline-{idx}")} class="tp__config-view__card">
                                    <h1>{translate.t("LABEL.SOURCE")}</h1>
                                    { config_field!(entry, translate.t("LABEL.URL"), url) }
                                    { config_field!(entry, translate.t("LABEL.PRIORITY"), priority) }
                                    { config_field_bool!(entry, translate.t("LABEL.LOGO_OVERRIDE"), logo_override) }
                                </Card>
                            },
                            EpgSourceEntryDto::Link(_) | EpgSourceEntryDto::Shorthand(_) => {
                                let link = entry.as_link().unwrap_or_else(|| shared::model::EpgSourceLinkDto::new(""));
                                html! {
                                    <Card key={format!("link-{idx}")} class="tp__config-view__card">
                                        <h1>{translate.t("LABEL.SOURCE")}</h1>
                                        { config_field!(link, translate.t("LABEL.NAME"), source) }
                                        { config_field_optional!(link, translate.t("LABEL.PRIORITY"), priority) }
                                    </Card>
                                }
                            }
                        }
                    }
                  }
                }
            }
        } else {
            render_empty_sources()
        }
    };

    let render_smart_match = |epg_smart_match: Option<&EpgSmartMatchConfigDto>| {
        let render_empty_smart_match = || {
            html! {
                <Card class="tp__config-view__card">
                    <h1>{translate.t("LABEL.EPG_SMART_MATCH")}</h1>
                    <NoContent />
                </Card>
            }
        };

        if let Some(entry) = epg_smart_match {
            html! {
                <Card class="tp__config-view__card">
                  <h1>{translate.t("LABEL.EPG_SMART_MATCH")}</h1>
                  { config_field_bool!(entry, translate.t("LABEL.ENABLED"), enabled) }
                  { config_field_bool!(entry, translate.t("LABEL.FUZZY_MATCHING"), fuzzy_matching) }
                  { config_field!(entry, translate.t("LABEL.MATCH_THRESHOLD"), match_threshold) }
                  { config_field!(entry, translate.t("LABEL.BEST_MATCH_THRESHOLD"), best_match_threshold) }
                  { config_field_optional!(entry, translate.t("LABEL.NORMALIZE_REGEX"), normalize_regex) }
                  { config_field!(entry, translate.t("LABEL.NAME_PREFIX"), name_prefix) }
                  { config_field_child!(translate.t("LABEL.NAME_PREFIX_SEPARATOR"), "EPG_CONFIG.NAME_PREFIX_SEPARATOR", {
                        html! {
                            <div class="tp__config-view__tags">
                                {
                                    if let Some(name_prefixe_seperators) = entry.name_prefix_separator.as_ref() {
                                        if name_prefixe_seperators.is_empty() {
                                            html! {}
                                        } else {
                                            html! {
                                               for (idx, value) in name_prefixe_seperators.iter().enumerate() {
                                                  <Chip key={format!("name-prefix-separator-{value}-{idx}")} label={value.to_string()} />
                                               }
                                            }
                                        }
                                    } else {
                                        html! {}
                                    }
                                }
                            </div>
                        }
                    })}
                  { config_field_child!(translate.t("LABEL.STRIP"), "EPG_CONFIG.STRIP", {
                        html! {
                            <div class="tp__config-view__tags">
                                {
                                    if let Some(strip) = entry.strip.as_ref() {
                                        if strip.is_empty() {
                                            html! {}
                                        } else {
                                            html! {
                                               for (idx, value) in strip.iter().enumerate() {
                                                  <Chip key={format!("strip-{value}-{idx}")} label={value.clone()} />
                                               }
                                            }
                                        }
                                    } else {
                                        html! {}
                                    }
                                }
                            </div>
                        }
                    })}
                </Card>
            }
        } else {
            render_empty_smart_match()
        }
    };

    let render_empty = || {
        html! {
            <div class="tp__epg-config-view__body tp__config-view-page__body">
                 {render_smart_match(None)}
                 {render_sources(None)}
            </div>
        }
    };

    html! {
        <div class="tp__epg-config-view tp__config-view-page">
        if props.epg.is_some() {
            <div class="tp__form-page__toolbar">
                <TextButton class="secondary" name="refresh_epg" icon="Refresh"
                    title={translate.t("LABEL.REFRESH_EPG")} onclick={refresh(false)} />
                <TextButton class="secondary" name="force_refresh_epg" icon="Refresh"
                    title={translate.t("LABEL.FORCE_REFRESH_EPG")} onclick={refresh(true)} />
            </div>
        }
        {
            if let Some(epg) = &props.epg {
               html! {
                <div class="tp__epg-config-view__body tp__config-view-page__body">
                  {render_smart_match(epg.smart_match.as_ref())}
                  {render_sources(epg.sources.as_ref())}
                </div>
               }
            } else {
                { render_empty() }
            }
        }
        </div>
    }
}
