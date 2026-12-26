use crate::{
    app::{
        components::{
            dashboard::stream_display::get_stream_info_config,
            provider_capacity::{build_provider_connection_total, config_with_inputs, format_provider_value},
            Card, PageHeader, ProviderConnections, StatusCard, StreamDisplay, TabItem, TabSet,
        },
        ConfigContext, StatusContext,
    },
    hooks::use_service_context,
    i18n::use_translation,
    model::EventMessage,
};
use std::rc::Rc;
use yew::prelude::*;

#[derive(Properties, Clone, PartialEq, Debug)]
pub struct StreamsViewProps {
    #[prop_or_default]
    pub embedded: bool,
}

#[component]
pub fn StreamsView(props: &StreamsViewProps) -> Html {
    let translate = use_translation();
    let service_ctx = use_service_context();
    let status_ctx = use_context::<StatusContext>().expect("Status context not found");
    let config_ctx = use_context::<ConfigContext>().expect("Config context not found");
    let provider_connections = use_state(|| 0);
    let stream_info_config = get_stream_info_config(&config_ctx);

    let memo_streams = {
        let status = status_ctx.status.clone();
        use_memo(status, |s| {
            s.as_ref().map(|st| st.active_user_streams.iter().cloned().map(Rc::new).collect::<Vec<_>>())
        })
    };

    {
        let services = service_ctx.clone();
        let provider_connections = provider_connections.clone();
        use_effect_with((), move |()| {
            let services = services.clone();
            let subid = services.event.subscribe(move |msg| {
                if let EventMessage::ActiveProviderCount(count) = msg {
                    provider_connections.set(count);
                }
            });
            move || services.event.unsubscribe(subid)
        });
    }

    {
        let status_ctx = status_ctx.clone();
        let provider_connections = provider_connections.clone();
        use_effect_with(status_ctx.status, move |status| {
            let count = status.as_ref().map_or(0, |status| {
                status.active_provider_connections.as_ref().map_or(0, |map| map.values().sum::<usize>())
            });
            provider_connections.set(count);
        });
    }

    let connection_total = {
        let config = config_ctx.config.clone();
        let used = *provider_connections;
        // The status arrives every minute, so an account that expires meanwhile leaves the sum.
        use_memo((config, used, status_ctx.status.clone()), |(config, used, _)| {
            let now_secs = i64::try_from(shared::utils::current_time_secs()).unwrap_or(i64::MAX);
            build_provider_connection_total(*used, config_with_inputs(config.as_deref()), now_secs)
        })
    };
    let provider_connections_data = if status_ctx.status.is_none() {
        translate.t("LABEL.LOADING")
    } else if connection_total.has_config {
        format_provider_value(connection_total.used, connection_total.max)
    } else {
        connection_total.used.to_string()
    };

    let streams_content = html! {
        <StreamDisplay streams={ (*memo_streams).clone() } stream_info_config={stream_info_config} />
    };
    let tabbed_content = if props.embedded {
        streams_content
    } else {
        let tabs = Rc::new(vec![
            TabItem {
                id: "streams".to_string(),
                title: translate.t("LABEL.STREAMS"),
                icon: "Streams".to_string(),
                children: streams_content,
                active_class: None,
                inactive_class: None,
                badge: None,
            },
            TabItem {
                id: "connections".to_string(),
                title: translate.t("LABEL.CONNECTIONS"),
                icon: "Network".to_string(),
                children: html! { <ProviderConnections /> },
                active_class: None,
                inactive_class: None,
                badge: None,
            },
        ]);
        html! { <TabSet tabs={tabs} class="tp__streams__tabset" /> }
    };

    html! {
      <div class="tp__streams">
        if !props.embedded {
            <PageHeader title={translate.t("LABEL.STREAMS")} />
        }
        <div class="tp__streams__body">
           <div class="tp__stats__body-group">
                <Card><StatusCard title={translate.t("LABEL.ACTIVE_USERS")} data={status_ctx.status.as_ref().map_or_else(|| translate.t("LABEL.LOADING"), |status| status.active_users.to_string())} /></Card>
                <Card><StatusCard title={translate.t("LABEL.ACTIVE_USER_CONNECTIONS")} data={status_ctx.status.as_ref().map_or_else(|| translate.t("LABEL.LOADING"), |status| status.active_user_connections.to_string())} /></Card>
                <Card>
                    <StatusCard
                        title={translate.t("LABEL.ACTIVE_PROVIDER_CONNECTIONS")}
                        data={provider_connections_data.clone()}
                    />
                 </Card>
            </div>
            <div class="tp__stats__body-group-mobile">
                <Card>
                   <StatusCard title={translate.t("LABEL.ACTIVE_USERS")} data={status_ctx.status.as_ref().map_or_else(|| translate.t("LABEL.LOADING"), |status| status.active_users.to_string())} />
                   <StatusCard title={translate.t("LABEL.ACTIVE_USER_CONNECTIONS")} data={status_ctx.status.as_ref().map_or_else(|| translate.t("LABEL.LOADING"), |status| status.active_user_connections.to_string())} />
                   <StatusCard title={translate.t("LABEL.ACTIVE_PROVIDER_CONNECTIONS")} data={provider_connections_data} />
                </Card>
            </div>

            { tabbed_content }
        </div>
      </div>
    }
}
