use crate::{
    app::{
        components::{
            build_options, config::HasFormData, select::Select, selection_parse_first, BlockId, BlockInstance, Card,
            DropDownOption, DropDownSelection, EditMode, EditorFormShell, IconButton, SourceEditorContext,
        },
        ConfigContext,
    },
    config_field_child, config_field_optional, edit_field_text_option, generate_form_reducer,
    hooks::use_clipboard_copy,
    i18n::use_translation,
};
use shared::{
    model::{ApiProxyServerInfoDto, StremioStreamFormat, StremioTargetOutputDto, TargetOutputDto, TargetType},
    utils::percent_encode_unreserved,
};
use std::rc::Rc;
use yew::{
    component, html, use_context, use_effect_with, use_memo, use_reducer, Callback, Html, Properties, UseReducerHandle,
};

const LABEL_NAME: &str = "LABEL.NAME";
const LABEL_DESCRIPTION: &str = "LABEL.DESCRIPTION";
const LABEL_LOGO: &str = "LABEL.LOGO";
const LABEL_LIVE_STREAM_FORMAT: &str = "LABEL.LIVE_STREAM_FORMAT";
const LABEL_USE_OUTPUT: &str = "LABEL.USE_OUTPUT";
const LABEL_AUTO: &str = "LABEL.AUTO";
const LABEL_COPY: &str = "LABEL.COPY";
const LABEL_MANIFEST_URL: &str = "LABEL.STREMIO_MANIFEST_URL";

const HINT_NAME: &str = "OUTPUT_STREMIO_FORM.NAME";
const HINT_DESCRIPTION: &str = "OUTPUT_STREMIO_FORM.DESCRIPTION";
const HINT_LOGO: &str = "OUTPUT_STREMIO_FORM.LOGO";
const HINT_STREAM_FORMAT: &str = "OUTPUT_STREMIO_FORM.STREAM_FORMAT";
const HINT_USE_OUTPUT: &str = "OUTPUT_STREMIO_FORM.USE_OUTPUT";
const HINT_MANIFEST_URL: &str = "OUTPUT_STREMIO_FORM.MANIFEST_URL";

fn format_server_base_url(server: &ApiProxyServerInfoDto) -> Option<String> {
    let protocol = server.protocol.trim();
    let host = server.host.trim().trim_end_matches('/');
    if protocol.is_empty() || host.is_empty() {
        return None;
    }
    let host = if host.parse::<std::net::Ipv6Addr>().is_ok() { format!("[{host}]") } else { host.to_string() };
    let mut base_url = match server.port.as_deref().map(str::trim).filter(|port| !port.is_empty()) {
        Some(port) => format!("{protocol}://{host}:{port}"),
        None => format!("{protocol}://{host}"),
    };
    if let Some(path) = server.path.as_deref().map(|path| path.trim().trim_matches('/')).filter(|p| !p.is_empty()) {
        base_url.push('/');
        base_url.push_str(path);
    }
    Some(base_url)
}

fn resolve_manifest_base_url(servers: &[ApiProxyServerInfoDto]) -> String {
    if servers.len() == 1 {
        if let Some(url) = format_server_base_url(&servers[0]) {
            return url;
        }
    }
    "<TULIPROX_URL>".to_string()
}

fn build_manifest_url(base_url: &str, target_name: Option<&str>) -> String {
    let target_seg = target_name
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map_or_else(|| "<TARGET>".to_string(), percent_encode_unreserved);
    format!("{}/stremio/<USER_TOKEN>/{target_seg}/manifest.json", base_url.trim_end_matches('/'))
}

#[derive(Properties, PartialEq, Clone)]
struct StremioManifestUrlCardProps {
    target_name: Option<String>,
}

#[component]
fn StremioManifestUrlCard(props: &StremioManifestUrlCardProps) -> Html {
    let translate = use_translation();
    let config_ctx = use_context::<ConfigContext>();
    let copy_to_clipboard = use_clipboard_copy();
    let servers =
        config_ctx.as_ref().and_then(|ctx| ctx.api_proxy.as_deref()).map_or(&[][..], |proxy| proxy.server.as_slice());
    let base_url = resolve_manifest_base_url(servers);
    let manifest_url = build_manifest_url(&base_url, props.target_name.as_deref());
    let on_copy = {
        let copy_to_clipboard = copy_to_clipboard.clone();
        let manifest_url = manifest_url.clone();
        Callback::from(move |_| copy_to_clipboard.emit(manifest_url.clone()))
    };

    html! {
        <Card class="tp__config-view__card">
            { config_field_child!(translate.t(LABEL_MANIFEST_URL), HINT_MANIFEST_URL, Some(HINT_MANIFEST_URL.to_string()), {
                html! {
                    <div class="tp__stremio-manifest-url">
                        <span class="tp__stremio-manifest-url__value">{ manifest_url }</span>
                        <IconButton name="copy_stremio_manifest_url" icon="Clipboard" hint={translate.t(LABEL_COPY)} onclick={on_copy} />
                    </div>
                }
            })}
        </Card>
    }
}

generate_form_reducer!(
    state: StremioTargetOutputFormState { form: StremioTargetOutputDto },
    action_name: StremioTargetOutputFormAction,
    fields {
        Name => name: Option<String>,
        Description => description: Option<String>,
        Logo => logo: Option<String>,
        StreamFormat => stream_format: StremioStreamFormat,
        UseOutput => use_output: Option<TargetType>,
    }
);

#[derive(Properties, PartialEq, Clone)]
pub struct StremioTargetOutputViewProps {
    pub(crate) block_id: BlockId,
    pub(crate) output: Option<Rc<StremioTargetOutputDto>>,
    #[prop_or(true)]
    pub(crate) allow_write: bool,
}

#[component]
pub fn StremioTargetOutputView(props: &StremioTargetOutputViewProps) -> Html {
    let translate = use_translation();
    let source_editor_ctx = use_context::<SourceEditorContext>().expect("SourceEditorContext not found");
    let output_form_state: UseReducerHandle<StremioTargetOutputFormState> =
        use_reducer(|| StremioTargetOutputFormState { form: StremioTargetOutputDto::default(), modified: false });
    let stream_formats = use_memo(output_form_state.form.stream_format, |stream_format| {
        build_options(
            [StremioStreamFormat::Ts, StremioStreamFormat::Hls],
            stream_format,
            |value| html! { value.to_string() },
        )
    });
    {
        let output_form_state = output_form_state.clone();
        let config_output = props.output.clone();
        use_effect_with((config_output, props.block_id), move |(cfg, _)| {
            if let Some(output) = cfg {
                output_form_state.dispatch(StremioTargetOutputFormAction::SetAll(output.as_ref().clone()));
            } else {
                output_form_state.dispatch(StremioTargetOutputFormAction::SetAll(StremioTargetOutputDto::default()));
            }
            || ()
        });
    }
    let auto_label = translate.t(LABEL_AUTO);
    let use_output_options =
        use_memo((output_form_state.form.use_output, auto_label.clone()), |(use_output, auto_label)| {
            vec![
                DropDownOption {
                    id: "auto".to_string(),
                    label: html! { auto_label.clone() },
                    selected: use_output.is_none(),
                },
                DropDownOption {
                    id: TargetType::Xtream.as_str().to_string(),
                    label: html! { TargetType::Xtream.as_str() },
                    selected: *use_output == Some(TargetType::Xtream),
                },
                DropDownOption {
                    id: TargetType::M3u.as_str().to_string(),
                    label: html! { TargetType::M3u.as_str() },
                    selected: *use_output == Some(TargetType::M3u),
                },
            ]
        });
    let render_output = || {
        if props.allow_write {
            let state_format = output_form_state.clone();
            let state_use = output_form_state.clone();
            html! {
                <Card class="tp__config-view__card">
                    { edit_field_text_option!(output_form_state, translate.t(LABEL_NAME), name, StremioTargetOutputFormAction::Name, false, Some(HINT_NAME.to_string())) }
                    { edit_field_text_option!(output_form_state, translate.t(LABEL_DESCRIPTION), description, StremioTargetOutputFormAction::Description, false, Some(HINT_DESCRIPTION.to_string())) }
                    { edit_field_text_option!(output_form_state, translate.t(LABEL_LOGO), logo, StremioTargetOutputFormAction::Logo, false, Some(HINT_LOGO.to_string())) }
                    { config_field_child!(translate.t(LABEL_LIVE_STREAM_FORMAT), HINT_STREAM_FORMAT, Some(HINT_STREAM_FORMAT.to_string()), {
                        html! {
                            <Select name={"stream_format"} aria_label={Some(translate.t(LABEL_LIVE_STREAM_FORMAT))} multi_select={false}
                                on_select={Callback::from(move |(_, selections): (String, DropDownSelection)| {
                                    if let Some(format) = selection_parse_first::<StremioStreamFormat>(&selections) {
                                        state_format.dispatch(StremioTargetOutputFormAction::StreamFormat(format));
                                    }
                                })} options={stream_formats.clone()} />
                        }
                    })}
                    { config_field_child!(translate.t(LABEL_USE_OUTPUT), HINT_USE_OUTPUT, Some(HINT_USE_OUTPUT.to_string()), {
                        html! {
                            <Select name={"use_output"} aria_label={Some(translate.t(LABEL_USE_OUTPUT))} multi_select={false}
                                on_select={Callback::from(move |(_, selections): (String, DropDownSelection)| {
                                    let use_output = match selection_parse_first::<TargetType>(&selections) {
                                        Some(TargetType::Xtream) => Some(TargetType::Xtream),
                                        Some(TargetType::M3u) => Some(TargetType::M3u),
                                        _ => None,
                                    };
                                    state_use.dispatch(StremioTargetOutputFormAction::UseOutput(use_output));
                                })} options={use_output_options.clone()} />
                        }
                    })}
                </Card>
            }
        } else {
            html! {
                <Card class="tp__config-view__card">
                    { config_field_optional!(output_form_state.form, translate.t(LABEL_NAME), name, Some(HINT_NAME.to_string())) }
                    { config_field_optional!(output_form_state.form, translate.t(LABEL_DESCRIPTION), description, Some(HINT_DESCRIPTION.to_string())) }
                    { config_field_optional!(output_form_state.form, translate.t(LABEL_LOGO), logo, Some(HINT_LOGO.to_string())) }
                    { config_field_child!(translate.t(LABEL_LIVE_STREAM_FORMAT), HINT_STREAM_FORMAT, Some(HINT_STREAM_FORMAT.to_string()), { html! { <span class="tp__form-field__value">{output_form_state.form.stream_format.to_string()}</span> } }) }
                    { config_field_child!(translate.t(LABEL_USE_OUTPUT), HINT_USE_OUTPUT, Some(HINT_USE_OUTPUT.to_string()), { html! { <span class="tp__form-field__value">{output_form_state.form.use_output.map_or_else(|| translate.t(LABEL_AUTO), |v| v.as_str().to_string())}</span> } }) }
                </Card>
            }
        }
    };
    let handle_apply = {
        let source_editor_ctx = source_editor_ctx.clone();
        let output_form_state = output_form_state.clone();
        let block_id = props.block_id;
        Callback::from(move |_| {
            let output = output_form_state.data().clone();
            source_editor_ctx
                .on_form_change
                .emit((block_id, BlockInstance::Output(Rc::new(TargetOutputDto::Stremio(output)))));
            source_editor_ctx.edit_mode.set(EditMode::Inactive);
        })
    };
    let handle_cancel = {
        let source_editor_ctx = source_editor_ctx.clone();
        Callback::from(move |_| {
            source_editor_ctx.edit_mode.set(EditMode::Inactive);
        })
    };
    html! {
        <EditorFormShell name="stremio_output" allow_write={props.allow_write} on_cancel={handle_cancel} on_apply={handle_apply}>
            { render_output() }
            <StremioManifestUrlCard target_name={source_editor_ctx.output_target_name.clone()} />
        </EditorFormShell>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use i18nrs::{I18n, I18nConfig};
    use std::collections::HashMap;

    fn sample_server(
        name: &str,
        protocol: &str,
        host: &str,
        port: Option<&str>,
        path: Option<&str>,
    ) -> ApiProxyServerInfoDto {
        ApiProxyServerInfoDto {
            name: name.to_string(),
            protocol: protocol.to_string(),
            host: host.to_string(),
            port: port.map(ToString::to_string),
            timezone: "UTC".to_string(),
            message: String::new(),
            path: path.map(ToString::to_string),
        }
    }

    fn is_missing_translation(result: &str) -> bool {
        result.starts_with("Unable to find the key")
            || (result.starts_with("Translation key '") && result.ends_with("' not found."))
            || (result.starts_with("Key '") && result.contains("' not found for language '"))
    }

    #[test]
    fn the_form_keys_exist_in_every_locale() {
        for (name, locale) in [
            ("ar", include_str!("../../../../public/assets/i18n/ar.json")),
            ("de", include_str!("../../../../public/assets/i18n/de.json")),
            ("en", include_str!("../../../../public/assets/i18n/en.json")),
            ("es", include_str!("../../../../public/assets/i18n/es.json")),
            ("fr", include_str!("../../../../public/assets/i18n/fr.json")),
            ("ru", include_str!("../../../../public/assets/i18n/ru.json")),
            ("tr", include_str!("../../../../public/assets/i18n/tr.json")),
        ] {
            let translations: serde_json::Value = serde_json::from_str(locale).unwrap();
            assert!(
                translations.pointer("/OUTPUT_STREMIO_FORM").is_none(),
                "{name}: OUTPUT_STREMIO_FORM must live under EXPLANATION, not at root"
            );
            for key in [
                LABEL_NAME,
                LABEL_DESCRIPTION,
                LABEL_LOGO,
                LABEL_LIVE_STREAM_FORMAT,
                LABEL_USE_OUTPUT,
                LABEL_AUTO,
                LABEL_COPY,
                LABEL_MANIFEST_URL,
            ] {
                let pointer = format!("/{}", key.replace('.', "/"));
                assert!(
                    translations.pointer(&pointer).and_then(serde_json::Value::as_str).is_some(),
                    "{name}: missing {pointer}"
                );
            }
            for key in [HINT_NAME, HINT_DESCRIPTION, HINT_LOGO, HINT_STREAM_FORMAT, HINT_USE_OUTPUT, HINT_MANIFEST_URL]
            {
                let pointer = format!("/EXPLANATION/{}", key.replace('.', "/"));
                assert!(
                    translations.pointer(&pointer).and_then(serde_json::Value::as_str).is_some(),
                    "{name}: missing {pointer}"
                );
            }
        }
    }

    #[test]
    fn runtime_i18n_resolves_all_labels_and_explanations() {
        for (lang, text) in [
            ("en", include_str!("../../../../public/assets/i18n/en.json")),
            ("de", include_str!("../../../../public/assets/i18n/de.json")),
        ] {
            let mut map = HashMap::<&'static str, &'static str>::new();
            map.insert(lang, text);
            let i18n = I18n::new(I18nConfig { translations: map.clone() }, map).expect("init i18n");
            for key in [
                LABEL_NAME,
                LABEL_DESCRIPTION,
                LABEL_LOGO,
                LABEL_LIVE_STREAM_FORMAT,
                LABEL_USE_OUTPUT,
                LABEL_AUTO,
                LABEL_COPY,
                LABEL_MANIFEST_URL,
            ] {
                let resolved = i18n.t(key);
                assert!(!is_missing_translation(&resolved), "{lang}: missing {key} -> {resolved}");
            }
            for hint in [HINT_NAME, HINT_DESCRIPTION, HINT_LOGO, HINT_STREAM_FORMAT, HINT_USE_OUTPUT, HINT_MANIFEST_URL]
            {
                let full_key = format!("EXPLANATION.{hint}");
                let resolved = i18n.t(&full_key);
                assert!(!is_missing_translation(&resolved), "{lang}: missing {full_key} -> {resolved}");
            }
        }
    }

    #[test]
    fn format_and_resolve_manifest_base_url_handles_single_multiple_and_empty_servers() {
        let default_server = sample_server("default", "http", "localhost", Some("8901"), Some("/proxy/"));
        let custom_server = sample_server("edge", "https", "stream.example.com", None, Some("tv"));
        let broken_server = sample_server("broken", "http", "", None, None);

        assert_eq!(format_server_base_url(&default_server).as_deref(), Some("http://localhost:8901/proxy"));
        assert_eq!(format_server_base_url(&custom_server).as_deref(), Some("https://stream.example.com/tv"));
        assert_eq!(format_server_base_url(&broken_server), None);

        let ipv6_port = sample_server("v6", "http", "2001:db8::1", Some("8901"), None);
        let ipv6_bare = sample_server("v6b", "https", "::1", None, None);
        let ipv6_bracketed = sample_server("v6br", "http", "[2001:db8::1]", Some("8901"), None);
        assert_eq!(format_server_base_url(&ipv6_port).as_deref(), Some("http://[2001:db8::1]:8901"));
        assert_eq!(format_server_base_url(&ipv6_bare).as_deref(), Some("https://[::1]"));
        assert_eq!(format_server_base_url(&ipv6_bracketed).as_deref(), Some("http://[2001:db8::1]:8901"));

        assert_eq!(resolve_manifest_base_url(std::slice::from_ref(&default_server)), "http://localhost:8901/proxy");
        assert_eq!(resolve_manifest_base_url(std::slice::from_ref(&custom_server)), "https://stream.example.com/tv");
        assert_eq!(resolve_manifest_base_url(&[broken_server]), "<TULIPROX_URL>");
        assert_eq!(resolve_manifest_base_url(&[default_server, custom_server]), "<TULIPROX_URL>");
        assert_eq!(resolve_manifest_base_url(&[]), "<TULIPROX_URL>");
    }

    #[test]
    fn build_manifest_url_uses_placeholders_and_encodes_target() {
        assert_eq!(
            build_manifest_url("<TULIPROX_URL>", Some("tivione")),
            "<TULIPROX_URL>/stremio/<USER_TOKEN>/tivione/manifest.json"
        );
        assert_eq!(
            build_manifest_url("https://example.com/proxy/", Some(" my sport ")),
            "https://example.com/proxy/stremio/<USER_TOKEN>/my%20sport/manifest.json"
        );
        assert_eq!(
            build_manifest_url("<TULIPROX_URL>", None),
            "<TULIPROX_URL>/stremio/<USER_TOKEN>/<TARGET>/manifest.json"
        );
        assert_eq!(
            build_manifest_url("<TULIPROX_URL>", Some("   ")),
            "<TULIPROX_URL>/stremio/<USER_TOKEN>/<TARGET>/manifest.json"
        );
    }
}
