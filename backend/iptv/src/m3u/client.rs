use log::warn;
use shared::{error::TuliproxError, model::PlaylistGroup};
use std::sync::Arc;
use tuliprox_core::{
    model::{client_for_route, AppConfig, Config, ConfigInput, HttpClients, InputSource},
    utils::{prepare_file_path, request},
};
use tuliprox_parser::m3u;

pub async fn download_m3u_playlist(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    cfg: &Arc<Config>,
    input: &ConfigInput,
) -> (Vec<PlaylistGroup>, Vec<TuliproxError>) {
    download_m3u_playlist_from_source(app_config, client, cfg, input, None).await
}

pub async fn download_m3u_playlist_with_clients(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    http_clients: Option<&Arc<HttpClients>>,
    cfg: &Arc<Config>,
    input: &ConfigInput,
) -> (Vec<PlaylistGroup>, Vec<TuliproxError>) {
    match download_reader(app_config, client, http_clients, cfg, input, None).await {
        Ok(reader) => (m3u::parse_m3u(cfg, input, reader).await, vec![]),
        Err(err) => (vec![], vec![err]),
    }
}

pub async fn download_m3u_playlist_from_source(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    cfg: &Arc<Config>,
    input: &ConfigInput,
    explicit_source: Option<InputSource>,
) -> (Vec<PlaylistGroup>, Vec<TuliproxError>) {
    match download_reader(app_config, client, None, cfg, input, explicit_source).await {
        Ok(reader) => (m3u::parse_m3u(cfg, input, reader).await, vec![]),
        Err(err) => (vec![], vec![err]),
    }
}

pub(crate) async fn download_m3u_playlist_for_update_with_clients(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    http_clients: Option<&Arc<HttpClients>>,
    cfg: &Arc<Config>,
    input: &ConfigInput,
) -> (Vec<PlaylistGroup>, Vec<TuliproxError>) {
    match download_reader(app_config, client, http_clients, cfg, input, None).await {
        Ok(reader) => match m3u::parse_m3u_for_update(cfg, input, reader).await {
            Ok(groups) => (groups, vec![]),
            Err(error) => (vec![], vec![TuliproxError::Download(format!("M3U update parsing failed: {error}"))]),
        },
        Err(error) => (vec![], vec![error]),
    }
}

async fn download_reader(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    http_clients: Option<&Arc<HttpClients>>,
    cfg: &Config,
    input: &ConfigInput,
    explicit_source: Option<InputSource>,
) -> Result<request::DynReader, TuliproxError> {
    let storage_dir = &cfg.storage_dir;
    let persist_file_path = prepare_file_path(input.persist.as_deref(), storage_dir, "");
    let proxy_manager = http_clients.map(|clients| clients.proxy_manager.as_ref());
    if let Some(source) = explicit_source {
        let account_client = client_for_route(source.proxy_route(), client);
        return request::get_input_text_content_as_stream(
            app_config,
            &account_client,
            &source,
            storage_dir,
            persist_file_path,
        )
        .await;
    }

    // A failing account (blocked, rate limited, timed out) hands over to the next usable account of the input.
    let mut last_err = None;
    for account in input.playlist_accounts() {
        let source = InputSource::for_input(account.as_ref(), proxy_manager)?;
        let account_client = client_for_route(source.proxy_route(), client);
        match request::get_input_text_content_as_stream(
            app_config,
            &account_client,
            &source,
            storage_dir,
            persist_file_path.clone(),
        )
        .await
        {
            Ok(reader) => return Ok(reader),
            Err(err) => {
                warn!("M3U download failed on account '{}', trying next usable account: {err}", account.name);
                last_err = Some(err);
            }
        }
    }
    Err(last_err
        .unwrap_or_else(|| TuliproxError::ConfigInput(format!("No available provider account for {}", input.name))))
}
