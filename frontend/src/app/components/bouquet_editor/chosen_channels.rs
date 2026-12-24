use crate::{
    app::components::{Chip, IconButton},
    hooks::use_service_context,
    i18n::use_translation,
    model::DialogResult,
    services::{DialogService, TargetBouquetService},
};
use shared::model::{ChangeBouquetChannelsDto, ChosenChannelDto, OverrideEntryState, OverrideItemKind};
use std::{collections::BTreeMap, rc::Rc};
use yew::{platform::spawn_local, prelude::*};

fn removal_of(channel: &ChosenChannelDto, allow_everything: bool) -> ChangeBouquetChannelsDto {
    let mut remove = BTreeMap::<String, shared::model::ChosenChannelsDto>::new();
    remove
        .entry(channel.input.clone())
        .or_default()
        .of_kind_mut(channel.kind)
        .insert(channel.id.clone(), channel.name.clone());
    ChangeBouquetChannelsDto { allow_everything, remove, ..Default::default() }
}

#[derive(Properties, Clone, PartialEq)]
pub struct ChosenChannelsProps {
    pub target_name: String,
    pub channels: Rc<Vec<ChosenChannelDto>>,
    /// No group is chosen, so without the last channel the target publishes everything.
    pub has_groups: bool,
    pub can_write: bool,
    pub on_changed: Callback<()>,
}

/// The single channels of a target. They are added in the Explorer and removed here or there.
#[component]
pub fn ChosenChannels(props: &ChosenChannelsProps) -> Html {
    let translate = use_translation();
    let services = use_service_context();
    let dialog = use_context::<DialogService>();
    let is_saving = use_state(|| false);

    let on_remove = {
        let (props, services, translate) = (props.clone(), services.clone(), translate.clone());
        let is_saving = is_saving.clone();
        Callback::from(move |channel: ChosenChannelDto| {
            let (props, services, translate) = (props.clone(), services.clone(), translate.clone());
            let (dialog, is_saving) = (dialog.clone(), is_saving.clone());
            spawn_local(async move {
                let is_last = props.channels.len() == 1 && !props.has_groups;
                if is_last {
                    let Some(dialog) = dialog else { return };
                    let question = translate.t("MESSAGES.TARGET_BOUQUET.CONFIRM_LAST_CHANNEL");
                    if dialog.confirm(&question).await != DialogResult::Ok {
                        return;
                    }
                }
                is_saving.set(true);
                match TargetBouquetService::change_channels(&props.target_name, &removal_of(&channel, is_last)).await {
                    Ok(()) => props.on_changed.emit(()),
                    Err(err) => services.toastr.error(err.to_string()),
                }
                is_saving.set(false);
            });
        })
    };

    html! {
        <div class="tp__chosen-channels">
            <strong>{ format!("{} ({})", translate.t("LABEL.TARGET_CHANNELS"), props.channels.len()) }</strong>
            <p class="tp__chosen-channels__hint">{ translate.t("MESSAGES.TARGET_BOUQUET.CHANNELS_HINT") }</p>
            if !props.channels.is_empty() {
                <ul class="tp__chosen-channels__list">
                    { for props.channels.iter().map(|channel| {
                        let kind = translate.t(match channel.kind {
                            OverrideItemKind::Live => "LABEL.LIVE",
                            OverrideItemKind::Vod => "LABEL.VOD",
                            OverrideItemKind::Series => "LABEL.SERIES",
                        });
                        let name = if channel.name.is_empty() { &channel.id } else { &channel.name };
                        let onclick = on_remove.reform({ let channel = channel.clone(); move |_| channel.clone() });
                        html! {
                            <li key={format!("{}/{}/{}", channel.input, kind, channel.id)}>
                                <IconButton name="remove_channel" icon="Delete" hint={translate.t("LABEL.TARGET_CHANNELS_REMOVE")}
                                    aria_disabled={!props.can_write || *is_saving} {onclick} />
                                <span class="tp__chosen-channels__name">{ name }</span>
                                <span class="tp__chosen-channels__origin">{ format!("{} / {kind}", channel.input) }</span>
                                if channel.state == OverrideEntryState::Orphaned {
                                    <Chip class="tp__chosen-channels__missing" label={translate.t("LABEL.TARGET_CHANNEL_MISSING")} />
                                }
                            </li>
                        }
                    }) }
                </ul>
            }
        </div>
    }
}
