use crate::{
    app::components::{AppIcon, CollapsePanel, InputTable, PageHeader, PlaylistContext, TargetTable},
    i18n::use_translation,
};
use yew::prelude::*;

#[component]
pub fn PlaylistList() -> Html {
    let translate = use_translation();
    let playlist_ctx = use_context::<PlaylistContext>().expect("Playlist context not found");

    let playlist_body = if let Some(data) = playlist_ctx.sources.as_ref() {
        html! {
            <>
                { for data.iter().map(|(inputs, targets)| html! {
                    <div class="tp__playlist-list__source">
                        { if inputs.is_empty() {
                            html! {}
                        } else {
                            html! {
                                <CollapsePanel class="tp__playlist-list__source-inputs" expanded={false} label={Some(translate.t("LABEL.INPUTS"))} title_content={Some(html!{<><AppIcon name="Input"/>{translate.t("LABEL.INPUTS")}</>})}>
                                    <InputTable inputs={Some(inputs.clone())} provider_account_info={playlist_ctx.provider_account_info.clone()} />
                                </CollapsePanel>
                            }
                        } }
                        <span class="tp__playlist-list__source-label"><AppIcon name="Target" />{translate.t("LABEL.TARGETS")}</span>
                        <TargetTable targets={Some(targets.clone())} />
                    </div>
                }) }
            </>
        }
    } else {
        html! {}
    };

    html! {
      <div class="tp__playlist-list tp__list-list">
        <PageHeader title={translate.t("LABEL.PLAYLISTS")} />
        <div class="tp__playlist-list__body tp__list-list__body">
           { playlist_body }
        </div>
      </div>
    }
}
