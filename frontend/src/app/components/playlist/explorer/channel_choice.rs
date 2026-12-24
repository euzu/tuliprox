use crate::{
    app::{
        components::{
            playlist::explorer::identity::{item_override_id, Id},
            DropDownOption, DropDownSelection, Select, TextButton,
        },
        context::ConfigContext,
    },
    hooks::use_service_context,
    i18n::use_translation,
    model::DialogResult,
    services::{DialogService, TargetBouquetService},
};
use shared::model::{
    ChangeBouquetChannelsDto, ChosenChannelDto, ChosenChannelsDto, OverrideItemKind, Permission, SourcesConfigDto,
    UiPlaylistItem,
};
use std::{
    collections::{BTreeMap, HashSet},
    rc::Rc,
};
use yew::{platform::spawn_local, prelude::*};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Choice {
    Only,
    Add,
    Remove,
}

fn chosen_channels(items: &[Rc<UiPlaylistItem>]) -> BTreeMap<String, ChosenChannelsDto> {
    let mut chosen = BTreeMap::<String, ChosenChannelsDto>::new();
    for item in items {
        let id = item_override_id(item);
        if !id.is_empty() {
            let name = if item.title.is_empty() { &item.name } else { &item.title };
            chosen
                .entry(item.input_name.to_string())
                .or_default()
                .of_kind_mut(OverrideItemKind::from(item.item_type))
                .insert(id.to_string(), name.to_string());
        }
    }
    chosen
}

/// Whether `removed` names every single channel left. The input and the id decide.
fn removes_all(chosen: &[ChosenChannelDto], removed: &BTreeMap<String, ChosenChannelsDto>) -> bool {
    !chosen.is_empty()
        && chosen.iter().all(|channel| {
            removed.get(&channel.input).is_some_and(|removed| removed.of_kind(channel.kind).contains_key(&channel.id))
        })
}

/// The parent input of an account name. Stored channels carry the parent name, the Explorer can carry an alias.
fn parent_input_name(sources: &SourcesConfigDto, name: &str) -> String {
    let is_alias_of = |input: &&shared::model::ConfigInputDto| {
        input.aliases.iter().flatten().any(|alias| alias.name.as_ref() == name)
    };
    sources.inputs.iter().find(is_alias_of).map_or_else(|| name.to_string(), |input| input.name.as_ref().to_string())
}

/// Without any group or channel the target would publish everything. An unreadable answer is left to the server.
async fn leaves_nothing_chosen(
    target: &str,
    removed: &BTreeMap<String, ChosenChannelsDto>,
    sources: Option<&SourcesConfigDto>,
) -> bool {
    let mut by_parent = BTreeMap::<String, ChosenChannelsDto>::new();
    for (input, chosen) in removed {
        let parent = sources.map_or_else(|| input.clone(), |sources| parent_input_name(sources, input));
        let known = by_parent.entry(parent).or_default();
        for kind in OverrideItemKind::ALL {
            known.of_kind_mut(kind).extend(chosen.of_kind(kind).clone());
        }
    }
    match (TargetBouquetService::fetch_target_status(target).await, TargetBouquetService::fetch_channels(target).await)
    {
        (Ok(status), Ok(chosen)) => status.group_count == 0 && removes_all(&chosen, &by_parent),
        _ => false,
    }
}

/// The targets that get their channels from every input of the selection.
fn targets_of(sources: &SourcesConfigDto, items: &[Rc<UiPlaylistItem>]) -> Vec<String> {
    let names: HashSet<&str> = items.iter().map(|item| item.input_name.as_ref()).collect();
    let parents: HashSet<String> = names.into_iter().map(|name| parent_input_name(sources, name)).collect();
    sources
        .sources
        .iter()
        .filter(|source| {
            parents.iter().all(|parent| source.inputs.iter().any(|input| input.as_ref() == parent.as_str()))
        })
        .flat_map(|source| source.targets.iter().map(|target| target.name.clone()))
        .collect()
}

#[derive(Properties, Clone, PartialEq)]
pub struct ChannelChoiceProps {
    pub items: Id<Vec<Rc<UiPlaylistItem>>>,
    /// The shown target. Without one an input is shown and the target is picked here.
    pub target_name: Option<String>,
}

/// Publishes the selected channels in a target, next to its groups or alone.
#[component]
pub fn ChannelChoice(props: &ChannelChoiceProps) -> Html {
    let translate = use_translation();
    let services = use_service_context();
    let dialog = use_context::<DialogService>();
    let config_ctx = use_context::<ConfigContext>();
    let picked = use_state(|| None::<String>);
    let is_saving = use_state(|| false);

    let targets = match (&props.target_name, config_ctx.as_ref().and_then(|ctx| ctx.config.as_ref())) {
        (Some(target), _) => vec![target.clone()],
        (None, Some(config)) => targets_of(&config.sources, &props.items),
        (None, None) => Vec::new(),
    };
    let target = picked.as_ref().filter(|name| targets.contains(name)).or_else(|| targets.first()).cloned();
    let Some(target) = target.filter(|_| services.auth.has_permission(Permission::PlaylistWrite)) else {
        return html! {};
    };

    let on_choice = {
        let (items, target, is_saving) = (props.items.clone(), target.clone(), is_saving.clone());
        let (services, translate, dialog) = (services.clone(), translate.clone(), dialog.clone());
        let app_config = config_ctx.as_ref().and_then(|ctx| ctx.config.clone());
        move |choice: Choice| {
            let (items, target, is_saving) = (items.clone(), target.clone(), is_saving.clone());
            let (services, translate, dialog) = (services.clone(), translate.clone(), dialog.clone());
            let app_config = app_config.clone();
            Callback::from(move |_: String| {
                let (items, target, is_saving) = (items.clone(), target.clone(), is_saving.clone());
                let (services, translate, dialog) = (services.clone(), translate.clone(), dialog.clone());
                let app_config = app_config.clone();
                spawn_local(async move {
                    if choice == Choice::Only {
                        let question = translate
                            .t("MESSAGES.TARGET_BOUQUET.CONFIRM_ONLY")
                            .replace("{count}", &items.len().to_string())
                            .replace("{target}", &target);
                        let Some(dialog) = dialog.as_ref() else { return };
                        if dialog.confirm(&question).await != DialogResult::Ok {
                            return;
                        }
                    }
                    is_saving.set(true);
                    let channels = chosen_channels(&items);
                    let mut allow_everything = false;
                    let sources = app_config.as_deref().map(|config| &config.sources);
                    if choice == Choice::Remove && leaves_nothing_chosen(&target, &channels, sources).await {
                        let question = translate.t("MESSAGES.TARGET_BOUQUET.CONFIRM_LAST_CHANNEL");
                        let confirmed = match dialog.as_ref() {
                            Some(dialog) => dialog.confirm(&question).await == DialogResult::Ok,
                            None => false,
                        };
                        if !confirmed {
                            is_saving.set(false);
                            return;
                        }
                        allow_everything = true;
                    }
                    let change = match choice {
                        Choice::Remove => {
                            ChangeBouquetChannelsDto { allow_everything, remove: channels, ..Default::default() }
                        }
                        Choice::Only | Choice::Add => ChangeBouquetChannelsDto {
                            replace: choice == Choice::Only,
                            add: channels,
                            ..Default::default()
                        },
                    };
                    match TargetBouquetService::change_channels(&target, &change).await {
                        Ok(()) => services.toastr.success(
                            translate.t("MESSAGES.TARGET_BOUQUET.CHANNELS_SAVED").replace("{target}", &target),
                        ),
                        Err(err) => services.toastr.error(err.to_string()),
                    }
                    is_saving.set(false);
                });
            })
        }
    };
    let button = |name: &'static str, icon: &'static str, title: &str, choice: Choice| {
        html! {
            <TextButton name={name} icon={icon} title={translate.t(title)} disabled={*is_saving}
                onclick={on_choice(choice)} />
        }
    };
    let on_pick = {
        let picked = picked.clone();
        Callback::from(move |(_, selection): (String, DropDownSelection)| {
            if let DropDownSelection::Single(name) = selection {
                picked.set(Some(name));
            }
        })
    };

    html! {
        <div class="tp__channel-choice">
            <strong>{ translate.t("LABEL.TARGET_CHANNELS") }</strong>
            if props.target_name.is_none() {
                <Select
                    name="channel_choice_target" aria_label={Some(translate.t("LABEL.TARGET_CHANNELS"))}
                    options={Rc::new(targets.iter().map(|name| DropDownOption::new(name, html! { name }, *name == target)).collect::<Vec<_>>())}
                    on_select={on_pick}
                />
            }
            <div class="tp__bulk-tools">
                { button("channels_only", "Accept", "LABEL.TARGET_CHANNELS_ONLY", Choice::Only) }
                { button("channels_add", "Add", "LABEL.TARGET_CHANNELS_ADD", Choice::Add) }
                { button("channels_remove", "Delete", "LABEL.TARGET_CHANNELS_REMOVE", Choice::Remove) }
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::{PlaylistItemType, XtreamCluster};

    fn item(input: &str, id: &str, title: &str) -> Rc<UiPlaylistItem> {
        Rc::new(UiPlaylistItem {
            virtual_id: 1,
            provider_id: id.into(),
            name: "name".into(),
            title: title.into(),
            group: "".into(),
            logo: "".into(),
            url: "".into(),
            item_type: PlaylistItemType::Live,
            xtream_cluster: XtreamCluster::Live,
            category_id: 0,
            rating: 0.0,
            input_name: input.into(),
            input_stream_id: "".into(),
            epg_channel_id: None,
            explorer_meta: None,
            effective_rating: None,
            imdb_rating: None,
            imdb_votes: None,
            rating_origin: None,
            tmdb_rating: None,
        })
    }

    #[test]
    fn a_selection_becomes_ids_with_names_per_input() {
        let chosen =
            chosen_channels(&[item("a", "1", "One"), item("a", "2", ""), item("b", "1", "Other"), item("b", "", "x")]);
        let names =
            |input: &str| chosen[input].live.iter().map(|(id, name)| format!("{id}={name}")).collect::<Vec<_>>();
        assert_eq!((names("a"), names("b")), (vec!["1=One".into(), "2=name".into()], vec!["1=Other".to_string()]));
    }

    #[test]
    fn removing_the_last_channels_is_noticed() {
        let stored = |id: &str| ChosenChannelDto {
            input: "a".to_string(),
            kind: OverrideItemKind::Live,
            id: id.to_string(),
            name: String::new(),
            state: shared::model::OverrideEntryState::Active,
        };
        let removed = chosen_channels(&[item("a", "1", "One")]);
        assert!(removes_all(&[stored("1")], &removed));
        assert!(!removes_all(&[stored("1"), stored("2")], &removed));
        assert!(!removes_all(&[], &removed));
        let other_input = chosen_channels(&[item("b", "1", "One")]);
        assert!(!removes_all(&[stored("1")], &other_input), "the same id in another input is another channel");
    }

    #[test]
    fn an_alias_account_belongs_to_its_parent_input() {
        let sources: SourcesConfigDto = serde_json::from_value(serde_json::json!({
            "inputs": [
                { "name": "a", "type": "m3u", "url": "http://localhost/a", "aliases": [{ "name": "a2", "url": "http://localhost/a2" }] },
                { "name": "b", "type": "m3u", "url": "http://localhost/b" }
            ],
            "sources": []
        }))
        .expect("sources");
        assert_eq!(
            (parent_input_name(&sources, "a2"), parent_input_name(&sources, "a"), parent_input_name(&sources, "b")),
            ("a".to_string(), "a".to_string(), "b".to_string())
        );
    }

    #[test]
    fn only_targets_with_every_input_of_the_selection_are_offered() {
        let sources: SourcesConfigDto = serde_json::from_value(serde_json::json!({
            "inputs": [
                { "name": "a", "type": "m3u", "url": "http://localhost/a", "aliases": [{ "name": "a2", "url": "http://localhost/a2" }] },
                { "name": "b", "type": "m3u", "url": "http://localhost/b" }
            ],
            "sources": [
                { "inputs": ["a"], "targets": [{ "name": "one", "output": [], "filter": "" }] },
                { "inputs": ["a", "b"], "targets": [{ "name": "two", "output": [], "filter": "" }] }
            ]
        }))
        .expect("sources");
        assert_eq!(targets_of(&sources, &[item("a2", "1", "")]), ["one", "two"]);
        assert_eq!(targets_of(&sources, &[item("a", "1", ""), item("b", "1", "")]), ["two"]);
    }
}
