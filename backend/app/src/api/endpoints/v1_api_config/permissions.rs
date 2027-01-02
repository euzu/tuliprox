use super::secrets::signing_secret_tag;
use crate::api::model::AppState;
use shared::model::{
    permission::{Permission, PermissionSet},
    resolve_scan_directory_names_lenient, ApiProxyConfigDto, ApiProxyServerInfoDto, ConfigDto, ConfigTargetDto,
    LibraryDirectoryInfoDto, SourcesConfigDto,
};
use std::sync::Arc;

pub(super) fn has_any_permission(permissions: PermissionSet, required: &[Permission]) -> bool {
    required.iter().any(|permission| permissions.contains(*permission))
}

/// The permissions this token may act with *right now*.
///
/// The claim alone is a snapshot from mint time, so a revoked group permission
/// kept filtering config in until the token expired. Intersecting with the live
/// grant makes a revocation immediate without ever widening a token beyond what
/// it was issued with.
pub(super) async fn decode_permissions(app_state: &Arc<AppState>, token: &str) -> Option<PermissionSet> {
    let claims = crate::api::auth_middleware::authenticate(app_state, token).await.ok()?;
    Some(crate::api::auth_middleware::effective_permissions(app_state, &claims))
}

/// Reduces a server entry to the name a user record may reference.
///
/// User records reference a server by name only, so this is all a caller
/// handling users needs. Protocol, host, port, path and timezone describe
/// internal infrastructure and must not leave the server without `ConfigRead`.
fn sanitize_server_names_only(server: &ApiProxyServerInfoDto) -> ApiProxyServerInfoDto {
    ApiProxyServerInfoDto { name: server.name.clone(), ..Default::default() }
}

pub(super) fn filter_api_proxy_by_permissions(api_proxy: &mut ApiProxyConfigDto, permissions: PermissionSet) {
    if !permissions.contains(Permission::ConfigRead) {
        if permissions.contains(Permission::UserRead) || permissions.contains(Permission::UserWrite) {
            api_proxy.server = api_proxy.server.iter().map(sanitize_server_names_only).collect();
        } else {
            api_proxy.server.clear();
        }
        api_proxy.use_user_db = false;
        api_proxy.auth_error_status = ApiProxyConfigDto::default().auth_error_status;
    }
    if !permissions.contains(Permission::UserRead) {
        api_proxy.user.clear();
    }
}

/// Reduces a target to the identity a user record may reference.
///
/// User records reference a target by name; the id is kept so the UI can key
/// rows. Every other field (filter, output, mappings, ...) is target
/// configuration and must not leave the server without `SourceRead`.
fn sanitize_target_identity_only(target: &ConfigTargetDto) -> ConfigTargetDto {
    ConfigTargetDto { id: target.id, name: target.name.clone(), ..Default::default() }
}

pub(super) fn filter_app_config_by_permissions(
    app_config: &mut shared::model::AppConfigDto,
    permissions: Option<PermissionSet>,
    live_subsonic_enabled: bool,
    live_music_enabled: bool,
) {
    // The flags mirror the running service, not the saved file. The
    // saved block stays for the config editor. Music usable means
    // the Web UI or the REST switch serves music; the per-user
    // scrobbling control follows it so turning REST off cannot
    // hide the disconnect for a Web connection that still forwards.
    app_config.subsonic_enabled = live_subsonic_enabled;
    app_config.music_enabled = live_music_enabled || live_subsonic_enabled;
    // Unconditional: `config.yml` goes out in full to anyone with
    // `ConfigRead`, which included the Telegram bot token, the Pushover
    // credentials and any `Authorization` header on the REST channel.
    // `save_config_main` puts a returned mask back, so the round-trip is
    // lossless.
    if let Some(messaging) = app_config.config.messaging.as_mut() {
        messaging.redact_secrets();
    }
    // Same unconditional rule for the Last.fm credentials: a literal
    // value is masked, an `${env:VAR}` reference stays visible.
    if let Some(subsonic) = app_config.config.subsonic.as_mut() {
        subsonic.scrobbling.lastfm.redact_secrets();
        subsonic.artist_images.redact_secrets();
    }
    if let Some(auth) = app_config.config.web_ui.as_mut().and_then(|web_ui| web_ui.auth.as_mut()) {
        auth.redact_secrets();
    }
    if let Some(reverse_proxy) = app_config.config.reverse_proxy.as_mut() {
        reverse_proxy.redact_secrets();
    }
    // And the same rule for a redirect signing secret: literals are masked,
    // an `${env:VAR}` reference stays visible. `save_config_sources` puts a
    // returned mask back from the stored value.
    for input in &mut app_config.sources.inputs {
        if let Some(signing) = input.options.as_mut().and_then(|options| options.redirect_signing.as_mut()) {
            signing.redact_secret_with_tag(signing_secret_tag);
        }
    }
    // The source editor selects scan directories by name, so a
    // `SourceRead` holder gets the names (and content types) even
    // when the config itself stays masked. Paths never ride along.
    // Without web auth every caller may read the config, so the
    // names ride along like with `SourceRead`.
    let can_read_directories = match &permissions {
        None => true,
        Some(permissions) => permissions.contains(Permission::SourceRead),
    };
    if can_read_directories {
        app_config.library_directories = app_config.config.library.as_ref().map_or_else(Vec::new, |library| {
            let names = resolve_scan_directory_names_lenient(&library.scan_directories);
            library
                .scan_directories
                .iter()
                .zip(names)
                .map(|(dir, name)| LibraryDirectoryInfoDto { name, content_type: dir.content_type })
                .collect()
        });
    } else {
        app_config.library_directories.clear();
    }

    if let Some(permissions) = permissions {
        if !permissions.contains(Permission::ConfigRead) {
            app_config.config = ConfigDto::default();
        }

        if !permissions.contains(Permission::SourceRead) {
            app_config.mappings = None;
            app_config.templates = None;
            let can_read_targets = permissions.contains(Permission::UserRead)
                || permissions.contains(Permission::UserWrite)
                || permissions.contains(Permission::PlaylistRead)
                || permissions.contains(Permission::PlaylistWrite);
            if can_read_targets {
                app_config.sources.inputs.clear();
                app_config.sources.provider = None;
                app_config.sources.epg_sources = None;
                app_config.sources.templates = None;
                for source in &mut app_config.sources.sources {
                    source.inputs.clear();
                    source.targets = source.targets.iter().map(sanitize_target_identity_only).collect();
                }
            } else {
                app_config.sources = SourcesConfigDto::default();
            }
        }

        if let Some(api_proxy) = app_config.api_proxy.as_mut() {
            filter_api_proxy_by_permissions(api_proxy, permissions);
        }
    }
}
