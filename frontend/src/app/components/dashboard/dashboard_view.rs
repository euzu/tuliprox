use crate::{
    app::{
        components::{
            Card, CreditsActionCard, DiscordActionCard, DocumentationActionCard, ExpiringAccountsCard,
            GithubActionCard, IpinfoActionCard, MaintenanceActionCard, PageHeader, PluginSlot, UserActionCard,
            VersionActionCard, WhatsNewActionCard,
        },
        context::StatusContext,
    },
    hooks::use_service_context,
    i18n::use_translation,
};
use shared::model::{Permission, PluginSlotDto};
use yew::prelude::*;

#[component]
pub fn DashboardView() -> Html {
    let translate = use_translation();
    let status_ctx = use_context::<StatusContext>().expect("Status context not found");
    let auth = use_service_context().auth.clone();
    let can_see_maintenance = auth.has_permission(Permission::MaintenanceRead);
    let can_see_expirations = auth.has_permission(Permission::SourceRead) || auth.has_permission(Permission::UserRead);

    html! {
      <div class="tp__dashboard">
        <PageHeader title={translate.t("LABEL.DASHBOARD")} />
        <div class="tp__dashboard__body">
            <div class="tp__dashboard__body-actions">
              <Card>
                 <VersionActionCard version={status_ctx.status.as_ref().map_or_else(String::new,  |s| s.version.clone())}
                     build_time={status_ctx.status.as_ref().map_or_else(String::new,  |s| s.build_time.as_ref().map_or_else(String::new, std::clone::Clone::clone))}/>
              </Card>
              <Card><WhatsNewActionCard /></Card>
              <Card><UserActionCard /></Card>
              <Card><DocumentationActionCard /></Card>
              <Card><DiscordActionCard /></Card>
              <Card><GithubActionCard /></Card>
              <Card><IpinfoActionCard /></Card>
              <Card><CreditsActionCard /></Card>
              if can_see_maintenance { <Card><MaintenanceActionCard /></Card> }
              if can_see_expirations { <Card><ExpiringAccountsCard /></Card> }
              <PluginSlot slot={PluginSlotDto::DashboardCard} card={true} />
            </div>
        </div>
      </div>
    }
}
