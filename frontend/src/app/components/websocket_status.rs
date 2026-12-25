use crate::{
    app::components::AppIcon,
    hooks::{use_service_context, use_websocket_status},
};
use yew::prelude::*;

#[derive(Properties, PartialEq)]
pub struct WebsocketStatusProps {}

#[component]
pub fn WebsocketStatus(_props: &WebsocketStatusProps) -> Html {
    let services = use_service_context();
    let status = use_websocket_status();

    // A user without live data has no connection to miss.
    if *status || !services.websocket.is_wanted() {
        return html! { <></> };
    }

    html! {
        <div class="tp__websocket-status">
            <AppIcon name="WsDisconnected" />
        </div>
    }
}
