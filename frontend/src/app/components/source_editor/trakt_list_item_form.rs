use crate::{
    app::components::{build_options, select::Select, selection_parse_first, Card, DropDownSelection, TextButton},
    config_field, config_field_bool, config_field_child, config_field_optional, edit_field_bool, edit_field_number_u8,
    edit_field_text, edit_field_text_option, generate_form_reducer,
    i18n::use_translation,
};
use shared::model::{TraktContentType, TraktListConfigDto};
use yew::{component, html, use_memo, use_reducer, Callback, Html, Properties, UseReducerHandle};

const LABEL_TRAKT_USER: &str = "LABEL.TRAKT_USER";
const LABEL_TRAKT_LIST_SLUG: &str = "LABEL.TRAKT_LIST_SLUG";
const LABEL_TRAKT_CATEGORY_NAME: &str = "LABEL.TRAKT_CATEGORY_NAME";
const LABEL_TRAKT_CREATE_XTREAM_CATEGORY: &str = "LABEL.TRAKT_CREATE_XTREAM_CATEGORY";
const LABEL_TRAKT_CONTENT_TYPE: &str = "LABEL.TRAKT_CONTENT_TYPE";
const LABEL_TRAKT_TMDB_ONLY: &str = "LABEL.TRAKT_TMDB_ONLY";
const LABEL_TRAKT_FUZZY_MATCH_THRESHOLD: &str = "LABEL.TRAKT_FUZZY_MATCH_THRESHOLD";
const LABEL_TRAKT_CONTENT_TYPE_VOD: &str = "LABEL.TRAKT_CONTENT_TYPE_VOD";
const LABEL_TRAKT_CONTENT_TYPE_SERIES: &str = "LABEL.TRAKT_CONTENT_TYPE_SERIES";
const LABEL_TRAKT_CONTENT_TYPE_BOTH: &str = "LABEL.TRAKT_CONTENT_TYPE_BOTH";

fn trakt_content_type_label_key(content_type: TraktContentType) -> &'static str {
    match content_type {
        TraktContentType::Vod => LABEL_TRAKT_CONTENT_TYPE_VOD,
        TraktContentType::Series => LABEL_TRAKT_CONTENT_TYPE_SERIES,
        TraktContentType::Both => LABEL_TRAKT_CONTENT_TYPE_BOTH,
    }
}

generate_form_reducer!(
    state: TraktListFormState { form: TraktListConfigDto },
    action_name: TraktListFormAction,
    fields {
        User => user: String,
        ListSlug => list_slug: String,
        CategoryName => category_name: Option<String>,
        CreateXtreamCategory => create_xtream_category: bool,
        ContentType => content_type: TraktContentType,
        TmdbOnly => tmdb_only: bool,
        FuzzyMatchThreshold => fuzzy_match_threshold: u8,
    }
);

#[derive(Properties, PartialEq, Clone)]
pub struct TraktListItemFormProps {
    pub on_submit: Callback<TraktListConfigDto>,
    pub on_cancel: Callback<()>,
    #[prop_or_default]
    pub initial: Option<TraktListConfigDto>,
    #[prop_or(false)]
    pub readonly: bool,
    #[prop_or(true)]
    pub validate_category_name: bool,
}

fn can_submit_list(data: &TraktListConfigDto, validate_category_name: bool) -> bool {
    let category_is_valid = !validate_category_name
        || !data.create_xtream_category
        || data.category_name.as_deref().is_some_and(|name| !name.trim().is_empty());
    !data.user.trim().is_empty() && !data.list_slug.trim().is_empty() && category_is_valid
}

#[component]
pub fn TraktListItemForm(props: &TraktListItemFormProps) -> Html {
    let translate = use_translation();

    let form_state: UseReducerHandle<TraktListFormState> = use_reducer(|| TraktListFormState {
        form: props.initial.clone().unwrap_or_else(|| TraktListConfigDto {
            user: String::new(),
            list_slug: String::new(),
            category_name: None,
            create_xtream_category: true,
            content_type: TraktContentType::Both,
            tmdb_only: false,
            fuzzy_match_threshold: 80,
        }),
        modified: false,
    });

    let content_type_options = use_memo(form_state.form.content_type, {
        let translate = translate.clone();
        move |content_type| {
            build_options(
                [TraktContentType::Vod, TraktContentType::Series, TraktContentType::Both],
                content_type,
                |value| html! { translate.t(trakt_content_type_label_key(*value)) },
            )
        }
    });

    let handle_submit = {
        let form_state = form_state.clone();
        let on_submit = props.on_submit.clone();
        let validate_category_name = props.validate_category_name;
        Callback::from(move |_| {
            let data = form_state.form.clone();
            if can_submit_list(&data, validate_category_name) {
                on_submit.emit(data);
            }
        })
    };

    let handle_cancel = {
        let on_cancel = props.on_cancel.clone();
        Callback::from(move |_| {
            on_cancel.emit(());
        })
    };

    html! {
        <Card class="tp__config-view__card tp__item-form">
            if props.readonly {
                { config_field!(form_state.form, translate.t(LABEL_TRAKT_USER), user) }
                { config_field!(form_state.form, translate.t(LABEL_TRAKT_LIST_SLUG), list_slug) }
                { config_field_bool!(form_state.form, translate.t(LABEL_TRAKT_CREATE_XTREAM_CATEGORY), create_xtream_category) }
                if form_state.form.create_xtream_category {
                    { config_field_optional!(form_state.form, translate.t(LABEL_TRAKT_CATEGORY_NAME), category_name) }
                }
            } else {
                <>
                    { edit_field_text!(form_state, translate.t(LABEL_TRAKT_USER), user, TraktListFormAction::User) }
                    { edit_field_text!(form_state, translate.t(LABEL_TRAKT_LIST_SLUG), list_slug, TraktListFormAction::ListSlug) }
                    { edit_field_bool!(form_state, translate.t(LABEL_TRAKT_CREATE_XTREAM_CATEGORY), create_xtream_category, TraktListFormAction::CreateXtreamCategory) }
                    if form_state.form.create_xtream_category {
                        { edit_field_text_option!(form_state, translate.t(LABEL_TRAKT_CATEGORY_NAME), category_name, TraktListFormAction::CategoryName) }
                    }
                </>
            }

            if props.readonly {
                { config_field_child!(
                    translate.t(LABEL_TRAKT_CONTENT_TYPE),
                    "TRAKT_LIST_FORM.TRAKT_CONTENT_TYPE",
                    { html! { <span class="tp__form-field__value">{translate.t(trakt_content_type_label_key(form_state.form.content_type))}</span> } }
                ) }
            } else {
                { config_field_child!(translate.t(LABEL_TRAKT_CONTENT_TYPE), "TRAKT_LIST_FORM.TRAKT_CONTENT_TYPE", {
                    let form_state_ct = form_state.clone();
                    html! {
                        <Select
                            name={"trakt_content_type"} aria_label={Some(translate.t(LABEL_TRAKT_CONTENT_TYPE))}
                            multi_select={false}
                            on_select={Callback::from(move |(_, selections):(String, DropDownSelection)| {
                                if let Some(ct) = selection_parse_first::<TraktContentType>(&selections) {
                                    form_state_ct.dispatch(TraktListFormAction::ContentType(ct));
                                }
                            })}
                            options={content_type_options.clone()}
                        />
                    }
                })}
            }

            if props.readonly {
                { config_field_bool!(form_state.form, translate.t(LABEL_TRAKT_TMDB_ONLY), tmdb_only) }
            } else {
                { edit_field_bool!(form_state, translate.t(LABEL_TRAKT_TMDB_ONLY), tmdb_only, TraktListFormAction::TmdbOnly) }
            }

            if props.readonly {
                { config_field_child!(
                    translate.t(LABEL_TRAKT_FUZZY_MATCH_THRESHOLD),
                    "TRAKT_LIST_CONFIG.FUZZY_MATCH_THRESHOLD",
                    { html! { <span class="tp__form-field__value">{form_state.form.fuzzy_match_threshold.to_string()}</span> } }
                ) }
            } else {
                { edit_field_number_u8!(form_state, translate.t(LABEL_TRAKT_FUZZY_MATCH_THRESHOLD), fuzzy_match_threshold, TraktListFormAction::FuzzyMatchThreshold) }
            }

            <div class="tp__form-page__toolbar">
                <TextButton
                    class="secondary"
                    name="cancel_trakt_list"
                    icon="Cancel"
                    title={translate.t("LABEL.CANCEL")}
                    onclick={handle_cancel}
                />
                if !props.readonly {
                    <TextButton
                        class="primary"
                        name="submit_trakt_list"
                        icon="Accept"
                        title={translate.t("LABEL.SUBMIT")}
                        onclick={handle_submit}
                    />
                }
            </div>
        </Card>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_submit_validation_matches_conditional_category_contract() {
        let mut list = TraktListConfigDto {
            user: "alice".to_string(),
            list_slug: "watchlist".to_string(),
            ..TraktListConfigDto::default()
        };

        assert!(list.create_xtream_category);
        assert!(!can_submit_list(&list, true));
        list.category_name = Some("Watchlist".to_string());
        assert!(can_submit_list(&list, true));
        list.category_name = None;
        list.create_xtream_category = false;
        assert!(can_submit_list(&list, true));

        list.create_xtream_category = true;
        assert!(can_submit_list(&list, false), "disabled Trakt keeps incomplete edits");
    }
}
