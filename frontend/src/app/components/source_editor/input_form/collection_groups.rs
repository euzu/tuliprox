//! Editor for the collection rules of a media server input. The first rule that matches the
//! title of a collection decides, so the rows can be moved.

use crate::{
    app::components::{
        input::Input,
        source_editor::list_ops::{delete_at, move_down, move_up},
        IconButton, TextButton,
    },
    i18n::use_translation,
    model::t_fmt,
};
use shared::model::MediaServerCollectionGroupDto;
use std::rc::Rc;
use web_sys::MouseEvent;
use yew::{component, html, Callback, Html, Properties};

#[derive(Properties, Clone, PartialEq)]
pub(super) struct CollectionGroupsEditorProps {
    pub rules: Rc<Vec<MediaServerCollectionGroupDto>>,
    #[prop_or_else(Callback::noop)]
    pub on_change: Callback<Vec<MediaServerCollectionGroupDto>>,
    #[prop_or_default]
    pub readonly: bool,
}

#[component]
pub(super) fn CollectionGroupsEditor(props: &CollectionGroupsEditorProps) -> Html {
    let translate = use_translation();
    // Hands a copy of the rules with `change` applied to `row` to the form.
    let edit = |change: fn(&mut Vec<MediaServerCollectionGroupDto>, usize), row: usize| {
        let (rules, on_change) = (Rc::clone(&props.rules), props.on_change.clone());
        Callback::from(move |_: (String, MouseEvent)| {
            let mut updated = (*rules).clone();
            change(&mut updated, row);
            on_change.emit(updated);
        })
    };
    let text = |row: usize, set: fn(&mut MediaServerCollectionGroupDto, String)| {
        let (rules, on_change) = (Rc::clone(&props.rules), props.on_change.clone());
        Callback::from(move |value: String| {
            let mut updated = (*rules).clone();
            if let Some(rule) = updated.get_mut(row) {
                set(rule, value);
                on_change.emit(updated);
            }
        })
    };
    let readonly = props.readonly;
    let last = props.rules.len().saturating_sub(1);

    let rows = props.rules.iter().enumerate().map(|(row, rule)| {
        let error = rule.check_pattern().err().map(|reason| {
            if reason.is_empty() {
                translate.t("LABEL.RENAME_PATTERN_EMPTY")
            } else {
                format!("{} {reason}", translate.t("LABEL.RENAME_PATTERN_INVALID"))
            }
        });
        let group_error = rule
            .unknown_capture()
            .map(|name| t_fmt(&translate, "LABEL.COLLECTION_GROUP_UNKNOWN_CAPTURE", &[("name", name)]));
        html! {
            <div key={row} class="tp__collection-groups__row">
                <Input name={format!("collection_pattern_{row}")} label={Some(translate.t("LABEL.PATTERN"))}
                    value={rule.pattern.clone()} placeholder={Some("^(Netflix|Disney) Movies$".to_string())}
                    {error} {readonly}
                    on_change={Some(text(row, |rule, value| rule.pattern = value))} />
                <Input name={format!("collection_group_{row}")} label={Some(translate.t("LABEL.GROUP"))}
                    value={rule.group.clone().unwrap_or_default()}
                    placeholder={Some(translate.t("LABEL.COLLECTION_GROUP_DEFAULT"))}
                    error={group_error} {readonly}
                    on_change={Some(text(row, |rule, value| rule.group = (!value.is_empty()).then_some(value)))} />
                if !readonly {
                    <div class="tp__collection-groups__actions">
                        <IconButton name={format!("collection-up-{row}")} icon="ArrowUp"
                            hint={translate.t("LABEL.MOVE_UP")} aria_disabled={row == 0}
                            onclick={edit(|rules, row| move_up(rules, row), row)} />
                        <IconButton name={format!("collection-down-{row}")} icon="ArrowDown"
                            hint={translate.t("LABEL.MOVE_DOWN")} aria_disabled={row == last}
                            onclick={edit(|rules, row| move_down(rules, row), row)} />
                        <IconButton name={format!("collection-delete-{row}")} icon="Delete"
                            hint={translate.t("LABEL.DELETE")}
                            onclick={edit(delete_at, row)} />
                    </div>
                }
            </div>
        }
    });

    let add = {
        let (rules, on_change) = (Rc::clone(&props.rules), props.on_change.clone());
        Callback::from(move |_: String| {
            let mut updated = (*rules).clone();
            updated.push(MediaServerCollectionGroupDto::default());
            on_change.emit(updated);
        })
    };

    html! {
        <div class="tp__collection-groups">
            { for rows }
            if props.rules.is_empty() {
                <span class="tp__collection-groups__empty">{ translate.t("LABEL.COLLECTION_GROUPS_EMPTY") }</span>
            }
            if !readonly {
                <TextButton class="secondary" name="add_collection_group" icon="Add"
                    title={translate.t("LABEL.ADD_COLLECTION_GROUP")} onclick={add} />
            }
        </div>
    }
}
