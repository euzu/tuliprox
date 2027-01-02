use super::persisted_validation::confirmed_missing;
use crate::api::model::AppState;
use shared::{error::TuliproxError, model::ConfigDto};
use std::{collections::HashSet, path::Path, sync::Arc};

/// Put the `plugins.repositories` and `plugins.plugins` of the stored file over
/// `incoming`. Neither is edited on the config page, which holds a copy read with
/// `${env:VAR}` resolved: saving that copy would write a resolved url or secret
/// into `config.yml`, and a stale copy would undo a marketplace or plugin change.
pub(super) fn restore_written_plugin_lists(incoming: &mut ConfigDto, written: &ConfigDto) {
    let Some(written) = written.plugins.as_ref() else {
        return;
    };
    if written.repositories.is_empty() && written.plugins.is_empty() && incoming.plugins.is_none() {
        return;
    }
    let plugins = incoming.plugins.get_or_insert_with(Default::default);
    plugins.repositories.clone_from(&written.repositories);
    plugins.plugins.clone_from(&written.plugins);
}

/// Put the written scrobbling values over the env-resolved copy for
/// reading: an `${env:VAR}` reference stays a reference on the page,
/// so a later save cannot write the resolved value into `config.yml`.
/// Literal credentials arrive resolved and the permission filter
/// masks them right after.
pub(super) fn restore_written_scrobbling(incoming: &mut ConfigDto, written: &ConfigDto) {
    let (Some(incoming), Some(written)) = (incoming.subsonic.as_mut(), written.subsonic.as_ref()) else {
        return;
    };
    if is_env_reference(written.scrobbling.listenbrainz.api_url.trim()) {
        incoming.scrobbling.listenbrainz.api_url.clone_from(&written.scrobbling.listenbrainz.api_url);
    }
    for (incoming_value, written_value) in [
        (&mut incoming.scrobbling.lastfm.api_key, &written.scrobbling.lastfm.api_key),
        (&mut incoming.scrobbling.lastfm.api_secret, &written.scrobbling.lastfm.api_secret),
        (&mut incoming.artist_images.theaudiodb_api_key, &written.artist_images.theaudiodb_api_key),
        (&mut incoming.artist_images.fanart_api_key, &written.artist_images.fanart_api_key),
    ] {
        if let Some(written_secret) = written_value {
            if is_env_reference(written_secret.trim()) {
                *incoming_value = Some(written_secret.clone());
            }
        }
    }
}

/// Puts `${env:VAR}` back into a filter that is the written one with its values filled in, so neither the page nor
/// the file gets the value. An edited filter passes through untouched.
pub(super) fn restore_written_filters(incoming: &mut ConfigDto, written: &ConfigDto) {
    fn filters(config: &mut ConfigDto) -> [Option<&mut Option<String>>; 2] {
        let history = config.reverse_proxy.as_mut().and_then(|proxy| proxy.stream_history.as_mut());
        [
            history.map(|history| &mut history.filter),
            config.web_player.as_mut().map(|player| &mut player.progress_filter),
        ]
    }
    let mut written = written.clone();
    for (incoming, written) in filters(incoming).into_iter().zip(filters(&mut written)) {
        if let (Some(incoming), Some(written)) = (incoming, written) {
            if written.as_deref().is_some_and(|text| {
                text.contains("${env:")
                    && incoming.as_deref().map(str::trim) == Some(tuliprox_core::utils::resolve_env_var(text).trim())
            }) {
                *incoming = written.take();
            }
        }
    }
}

/// Restores stored scrobbling secrets on a save where the page sends
/// them back masked, and keeps a written `${env:VAR}` reference when
/// a client echoes its resolved value back. A genuinely edited value
/// passes through untouched.
pub(super) fn restore_subsonic_secrets_from_written(incoming: &mut ConfigDto, written: &ConfigDto) {
    let (Some(incoming), Some(written)) = (incoming.subsonic.as_mut(), written.subsonic.as_ref()) else {
        return;
    };
    let url = &mut incoming.scrobbling.listenbrainz.api_url;
    if is_env_reference(written.scrobbling.listenbrainz.api_url.trim())
        && *url == tuliprox_core::utils::resolve_env_var(&written.scrobbling.listenbrainz.api_url)
    {
        url.clone_from(&written.scrobbling.listenbrainz.api_url);
    }
    for (incoming_value, written_value) in [
        (&mut incoming.scrobbling.lastfm.api_key, &written.scrobbling.lastfm.api_key),
        (&mut incoming.scrobbling.lastfm.api_secret, &written.scrobbling.lastfm.api_secret),
        (&mut incoming.artist_images.theaudiodb_api_key, &written.artist_images.theaudiodb_api_key),
        (&mut incoming.artist_images.fanart_api_key, &written.artist_images.fanart_api_key),
    ] {
        let Some(written_secret) = written_value else {
            continue;
        };
        let echoes_resolved = is_env_reference(written_secret.trim())
            && incoming_value.as_deref() == Some(tuliprox_core::utils::resolve_env_var(written_secret).as_str());
        let sends_mask = incoming_value.as_deref().is_some_and(|value| value.trim() == shared::model::REDACTED_SECRET);
        // A blank stored value is nothing to restore; the mask stays and is refused.
        if echoes_resolved || (sends_mask && !written_secret.trim().is_empty()) {
            *incoming_value = Some(written_secret.clone());
        }
    }
}

/// The first secret of the config that still holds the mask.
pub(super) fn masked_field_without_stored_value(cfg: &ConfigDto) -> Option<&'static str> {
    let is_mask = |value: &str| value.trim() == shared::model::REDACTED_SECRET;
    let subsonic = cfg.subsonic.as_ref().is_some_and(|subsonic| {
        let lastfm = &subsonic.scrobbling.lastfm;
        let images = &subsonic.artist_images;
        [&lastfm.api_key, &lastfm.api_secret, &images.theaudiodb_api_key, &images.fanart_api_key]
            .into_iter()
            .any(|value| value.as_deref().is_some_and(is_mask))
    });
    let jwt = cfg.web_ui.as_ref().and_then(|ui| ui.auth.as_ref()).is_some_and(|auth| is_mask(&auth.secret));
    let rewrite = cfg.reverse_proxy.as_ref().is_some_and(|proxy| is_mask(&proxy.rewrite_secret));
    let messaging = cfg.messaging.as_ref().is_some_and(shared::model::MessagingConfigDto::has_redacted_secret);
    [
        (subsonic, "a subsonic secret"),
        (messaging, "a messaging secret"),
        (jwt, "web_ui.auth.secret"),
        (rewrite, "reverse_proxy.rewrite_secret"),
    ]
    .into_iter()
    .find_map(|(masked, field)| masked.then_some(field))
}

/// Visits the text of every checked field that holds a reference, with the name of the field.
fn for_each_checked_field_ref(cfg: &mut ConfigDto, mut visit: impl FnMut(&'static str, &mut String)) {
    let mut visit = |field: &'static str, text: &mut String| {
        if text.contains("${env:") {
            visit(field, text);
        }
    };
    if let Some(reverse_proxy) = cfg.reverse_proxy.as_mut() {
        visit("reverse_proxy.rewrite_secret", &mut reverse_proxy.rewrite_secret);
        for entry in reverse_proxy.trusted_proxies.iter_mut().flatten() {
            visit("reverse_proxy.trusted_proxies", entry);
        }
    }
    if let Some(proxy) = cfg.proxy.as_mut() {
        visit("proxy.url", &mut proxy.url);
    }
    for url in cfg.proxies.iter_mut().flatten().filter_map(|proxy| proxy.url.as_mut()) {
        visit("proxies.url", url);
    }
}

/// Resolves the references of the fields that are checked on a save.
pub(super) fn resolve_checked_field_refs(cfg: &mut ConfigDto) {
    for_each_checked_field_ref(cfg, |_, text| *text = tuliprox_core::utils::resolve_env_var(text));
}

fn restore_trusted_proxy_refs(written_entries: &[String]) -> Option<Vec<String>> {
    let mut seen = HashSet::new();
    let mut restored = Vec::new();
    for written_entry in written_entries {
        if written_entry.contains("${env:") && tuliprox_core::utils::resolve_env_var(written_entry).trim().is_empty() {
            restored.push(written_entry.clone());
            continue;
        }
        let resolved = tuliprox_core::utils::resolve_env_var(written_entry);
        let Some(canonical) = shared::model::canonical_trusted_proxy(resolved.trim()) else {
            continue;
        };
        if !seen.insert(canonical.clone()) {
            continue;
        }
        let preferred_ref = written_entries.iter().find(|candidate| {
            candidate.contains("${env:")
                && shared::model::canonical_trusted_proxy(tuliprox_core::utils::resolve_env_var(candidate).trim())
                    .as_deref()
                    == Some(canonical.as_str())
        });
        restored.push(preferred_ref.cloned().unwrap_or(canonical));
    }
    (!restored.is_empty()).then_some(restored)
}

/// Puts the reference text of the checked fields back into the prepared
/// copy, so the copy that gets saved is prepared everywhere else and
/// keeps the references in these fields.
pub(super) fn restore_checked_field_refs(prepared: &mut ConfigDto, written: &ConfigDto) {
    if let (Some(prepared_proxy), Some(written_proxy)) =
        (prepared.reverse_proxy.as_mut(), written.reverse_proxy.as_ref())
    {
        if written_proxy.rewrite_secret.contains("${env:") {
            prepared_proxy.rewrite_secret.clone_from(&written_proxy.rewrite_secret);
        }
        if let Some(written_entries) = written_proxy.trusted_proxies.as_ref() {
            prepared_proxy.trusted_proxies = restore_trusted_proxy_refs(written_entries);
        }
    }
    if let (Some(prepared_proxy), Some(written_proxy)) = (prepared.proxy.as_mut(), written.proxy.as_ref()) {
        if written_proxy.url.contains("${env:") {
            prepared_proxy.url.clone_from(&written_proxy.url);
        }
    }
    if let (Some(proxies), Some(written_proxies)) = (prepared.proxies.as_mut(), written.proxies.as_ref()) {
        for (proxy, written_proxy) in proxies.iter_mut().zip(written_proxies) {
            if let (Some(url), Some(written_url)) = (proxy.url.as_mut(), written_proxy.url.as_ref()) {
                if written_url.contains("${env:") {
                    url.clone_from(written_url);
                }
            }
        }
    }
}

/// The answer for a config that fails its preparation. With a valid value in place of every reference the error is
/// about something the user typed and can be shown. Otherwise a reference is wrong and only its field is named.
pub(super) fn prepare_error_answer(cfg: &ConfigDto) -> String {
    let valid_text = |field: &str| match field {
        "reverse_proxy.rewrite_secret" => "00112233445566778899aabbccddeeff".to_string(),
        "reverse_proxy.trusted_proxies" => "127.0.0.1".to_string(),
        _ => "http://127.0.0.1:8080".to_string(),
    };
    let mut typed = cfg.clone();
    let mut fields = Vec::new();
    for_each_checked_field_ref(&mut typed, |field, text| {
        *text = valid_text(field);
        fields.push(field);
    });
    if let Err(err) = typed.prepare(false) {
        return err.to_string();
    }
    for (wrong, name) in fields.iter().enumerate() {
        let mut candidate = cfg.clone();
        let mut index = 0;
        for_each_checked_field_ref(&mut candidate, |field, text| {
            *text = if index == wrong { tuliprox_core::utils::resolve_env_var(text) } else { valid_text(field) };
            index += 1;
        });
        if candidate.prepare(false).is_err() {
            return format!("The value behind the reference in {name} is not valid");
        }
    }
    "The values behind the references are not valid together".to_string()
}

fn is_env_reference(text: &str) -> bool {
    shared::utils::CONSTANTS.re_env_var.find(text).is_some_and(|found| found.start() == 0 && found.end() == text.len())
}

fn mask_unresolved_plugin_config(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => map.values_mut().for_each(mask_unresolved_plugin_config),
        serde_json::Value::Array(items) => items.iter_mut().for_each(mask_unresolved_plugin_config),
        serde_json::Value::String(text) if is_env_reference(text) => {}
        serde_json::Value::String(_) => {
            *value = serde_json::Value::String(shared::model::REDACTED_SECRET.to_string());
        }
        _ => {}
    }
}

fn restore_redacted_secrets(incoming: &mut serde_json::Value, stored: &serde_json::Value) {
    match (incoming, stored) {
        (serde_json::Value::Object(in_map), serde_json::Value::Object(st_map)) => {
            for (k, v) in in_map.iter_mut() {
                if let Some(st_val) = st_map.get(k) {
                    restore_redacted_secrets(v, st_val);
                }
            }
        }
        (serde_json::Value::Array(in_arr), serde_json::Value::Array(st_arr)) => {
            for (i, v) in in_arr.iter_mut().enumerate() {
                if let Some(st_val) = st_arr.get(i) {
                    restore_redacted_secrets(v, st_val);
                }
            }
        }
        (val @ serde_json::Value::String(_), st_val) if val.as_str() == Some(shared::model::REDACTED_SECRET) => {
            *val = st_val.clone();
        }
        _ => {}
    }
}

fn value_contains_redacted_secret(val: &serde_json::Value) -> bool {
    match val {
        serde_json::Value::String(s) if s == shared::model::REDACTED_SECRET => true,
        serde_json::Value::Object(map) => map.values().any(value_contains_redacted_secret),
        serde_json::Value::Array(arr) => arr.iter().any(value_contains_redacted_secret),
        _ => false,
    }
}

/// Puts the signing secret back as written into the resolved copy that goes out, so an
/// `${env:VAR}` reference stays a reference; filtering masks a literal afterwards.
/// Puts the written signing secrets and plugin configs of `source.yml`
/// into the answer config and masks the literal plugin config values. A
/// missing file counts as no written values; a file that exists and cannot
/// be read is an error, so resolved secrets never reach the answer.
pub(super) async fn restore_written_sources_in_answer(
    app_config: &mut shared::model::AppConfigDto,
    app_state: &Arc<AppState>,
    sources_file_path: &str,
) -> Result<(), TuliproxError> {
    let read_path = sources_file_path.to_string();
    let written_sources = tokio::task::spawn_blocking(move || {
        crate::config_loader::read_sources_file_with_written_sections(Path::new(&read_path))
    })
    .await;
    let written_sources = match written_sources {
        Ok(Ok(written_sources)) => written_sources,
        Ok(Err(err)) => {
            if sources_file_path.is_empty() || confirmed_missing(Path::new(sources_file_path)).await {
                return Ok(());
            }
            return Err(err);
        }
        Err(err) => return Err(TuliproxError::Config(err.to_string())),
    };
    restore_written_signing_secrets(&mut app_config.sources, &written_sources);
    mask_sources_plugin_config(&mut app_config.sources, &written_sources, |id| {
        #[cfg(feature = "plugins")]
        {
            app_state.plugins.as_ref().and_then(|p| p.input_form_secret_paths(id))
        }
        #[cfg(not(feature = "plugins"))]
        {
            let _ = id;
            None
        }
    });
    Ok(())
}

fn restore_written_signing_secrets(
    read: &mut shared::model::SourcesConfigDto,
    written: &shared::model::SourcesConfigDto,
) {
    for input in &mut read.inputs {
        let secret = written
            .inputs
            .iter()
            .find(|candidate| candidate.name == input.name)
            .and_then(|candidate| candidate.options.as_ref())
            .and_then(|options| options.redirect_signing.as_ref())
            .map(|signing| signing.secret.clone());
        if let (Some(secret), Some(signing)) =
            (secret, input.options.as_mut().and_then(|options| options.redirect_signing.as_mut()))
        {
            signing.secret = secret;
        }
    }
}

/// Tells masked signing secrets apart without revealing them: the key is random and stays in this process.
pub(super) fn signing_secret_tag(secret: &str) -> String {
    static KEY: std::sync::LazyLock<[u8; 32]> = std::sync::LazyLock::new(rand::random);
    blake3::keyed_hash(&KEY, secret.as_bytes()).to_hex()[..16].to_string()
}

/// Puts the stored signing secret back when the client returned the mask unchanged. The tag of the
/// mask finds the secret, so an input that was renamed or moved keeps its own. A mask without a tag
/// falls back to the input name.
pub(super) fn restore_signing_secrets(
    incoming: &mut shared::model::SourcesConfigDto,
    stored: &shared::model::SourcesConfigDto,
) -> Result<(), String> {
    for input in &mut incoming.inputs {
        let Some(signing) = input.options.as_mut().and_then(|options| options.redirect_signing.as_mut()) else {
            continue;
        };
        if !signing.secret_is_redacted() {
            continue;
        }
        let stored_secret = stored
            .inputs
            .iter()
            .filter_map(|candidate| {
                let secret = &candidate.options.as_ref()?.redirect_signing.as_ref()?.secret;
                Some((&candidate.name, secret))
            })
            .find(|(name, secret)| match signing.redaction_tag() {
                Some(tag) => signing_secret_tag(secret) == tag,
                None => **name == input.name,
            })
            .map(|(_, secret)| secret.clone());
        match stored_secret {
            Some(secret) => signing.restore_secret(&secret),
            None => return Err(redacted_secret_error(&input.name)),
        }
    }
    Ok(())
}

/// Puts the stored value back for every input-form secret the client sent masked.
/// `secret_paths` names the secret paths of a plugin's input form when known.
pub(super) fn merge_sources_plugin_config(
    incoming: &mut shared::model::SourcesConfigDto,
    stored: &shared::model::SourcesConfigDto,
    secret_paths: impl Fn(&str) -> Option<Vec<String>>,
) -> Result<(), String> {
    for input in &mut incoming.inputs {
        if let Some(plugin_id) = input.plugin.as_deref() {
            let stored_plugin_input = stored.inputs.iter().find(|i| i.name == input.name && i.plugin == input.plugin);
            if stored_plugin_input.is_none() && input.plugin_config.values().any(value_contains_redacted_secret) {
                return Err(redacted_secret_error(&input.name));
            }
            let stored_val = match stored_plugin_input {
                Some(si) => serde_json::Value::Object(si.plugin_config.clone()),
                None => serde_json::Value::Object(serde_json::Map::new()),
            };
            let mut input_val = serde_json::Value::Object(input.plugin_config.clone());
            let metadata = secret_paths(plugin_id);
            match metadata {
                #[cfg(feature = "plugins")]
                Some(paths) => {
                    let literals = tuliprox_plugins::merge_secrets(&mut input_val, &stored_val, &paths);
                    for literal in literals {
                        log::warn!("{}: {}", input.name, tuliprox_plugins::literal_secret_warning(&literal));
                    }
                    // Values masked while the form metadata was unavailable.
                    restore_redacted_secrets(&mut input_val, &stored_val);
                }
                #[cfg(not(feature = "plugins"))]
                Some(_) => {}
                None => {
                    restore_redacted_secrets(&mut input_val, &stored_val);
                }
            }
            if let serde_json::Value::Object(m) = input_val {
                input.plugin_config = m;
            }
        }

        if input.plugin_config.values().any(value_contains_redacted_secret) {
            return Err(redacted_secret_error(&input.name));
        }
    }
    Ok(())
}

fn redacted_secret_error(input: &str) -> String {
    format!(
        "Cannot save input '{input}': contains redacted secret with no stored value to restore from; please re-enter the secret"
    )
}

/// The input-form secrets of every plugin input masked, from the values as
/// written in `source.yml` (an `${env:VAR}` reference stays visible).
pub(super) fn mask_sources_plugin_config(
    sources: &mut shared::model::SourcesConfigDto,
    written: &shared::model::SourcesConfigDto,
    secret_paths: impl Fn(&str) -> Option<Vec<String>>,
) {
    for input in &mut sources.inputs {
        let Some(plugin_id) = input.plugin.as_deref() else {
            continue;
        };
        if let Some(stored_input) = written.inputs.iter().find(|i| i.name == input.name && i.plugin == input.plugin) {
            input.plugin_config.clone_from(&stored_input.plugin_config);
        }
        let metadata = secret_paths(plugin_id);
        match metadata {
            #[cfg(feature = "plugins")]
            Some(paths) => {
                if !paths.is_empty() {
                    let val = serde_json::Value::Object(input.plugin_config.clone());
                    let (masked_val, _) = tuliprox_plugins::mask_settings(&val, &paths);
                    if let serde_json::Value::Object(m) = masked_val {
                        input.plugin_config = m;
                    }
                }
            }
            #[cfg(not(feature = "plugins"))]
            Some(_) => {}
            None => {
                for val in input.plugin_config.values_mut() {
                    mask_unresolved_plugin_config(val);
                }
            }
        }
    }
}
