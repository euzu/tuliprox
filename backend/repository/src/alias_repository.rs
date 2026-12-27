use futures::TryFutureExt;
use log::{error, warn};
use shared::{
    error::{string_to_io_error, to_io_error, TuliproxError},
    model::{
        AccountDisableReason, ConfigInputAliasDto, InputType, ProviderAccountIdentity, StalkerAuthMode,
        StalkerDeviceProfileDto, StalkerEndpointPreference, StalkerInputConfigDto, StalkerMagPreset,
    },
    utils::{
        get_credentials_from_url, get_credentials_from_url_str, has_quoted_fields_marker, parse_timestamp,
        sanitize_sensitive_info, split_csv_line, Internable, PROVIDER_SCHEME_PREFIX, QUOTED_FIELDS_MARKER,
    },
};
use std::{
    collections::HashMap,
    io,
    io::{BufRead, Cursor, Error},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};
use tuliprox_core::{
    model::is_input_expired,
    utils::{file_reader, request::get_local_file_content, resolve_env_var},
};
use url::Url;
#[cfg(windows)]
use uuid::Uuid;

const CSV_SEPARATOR: char = ';';
const HEADER_PREFIX: char = '#';
/// Appends one batch CSV field. A field that contains the separator or a double quote is wrapped in
/// double quotes with inner quotes doubled (RFC 4180), so passwords and URLs may contain `;` or `"`.
/// A field with an env placeholder is also quoted, because the expanded value may contain either one.
/// Line breaks are not supported in batch CSV values and are written as-is, as before.
fn push_csv_field(content: &mut String, field: &str, quoted: bool) {
    if !quoted {
        content.push_str(field);
    } else if field.contains(CSV_SEPARATOR)
        || field.contains('"')
        || field.contains("${env:")
        || field.starts_with(HEADER_PREFIX)
    {
        content.push('"');
        for ch in field.chars() {
            if ch == '"' {
                content.push('"');
            }
            content.push(ch);
        }
        content.push('"');
    } else {
        content.push_str(field);
    }
}

const FIELD_MAX_CON: &str = "max_connections";
const FIELD_PRIO: &str = "priority";
const FIELD_URL: &str = "url";
const FIELD_NAME: &str = "name";
const FIELD_USERNAME: &str = "username";
const FIELD_PASSWORD: &str = "password";
const FIELD_EXP_DATE: &str = "exp_date";
const FIELD_ENABLED: &str = "enabled";
const FIELD_ACCOUNT_DISABLED_REASON: &str = "account_disabled_reason";
const FIELD_STALKER_MAC_ADDRESS: &str = "mac_address";
const FIELD_STALKER_AUTH_MODE: &str = "auth_mode";
const FIELD_STALKER_MAG_PRESET: &str = "mag_preset";
const FIELD_STALKER_ENDPOINT_PREFERENCE: &str = "endpoint_preference";
const FIELD_UNKNOWN: &str = "?";
const DEFAULT_COLUMNS: &[&str] =
    &[FIELD_URL, FIELD_MAX_CON, FIELD_PRIO, FIELD_NAME, FIELD_USERNAME, FIELD_PASSWORD, FIELD_EXP_DATE, FIELD_ENABLED];
const CSV_EXTENSION: &str = ".csv";
static CSV_TEMP_SUFFIX: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AliasExpDateSortOrder {
    NewestFirst,
    OldestFirst,
}

pub struct BatchAccountStateUpdate {
    pub identity: ProviderAccountIdentity,
    pub account_name: Arc<str>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub url: Option<String>,
    pub exp_date: Option<i64>,
    pub disable: bool,
}

pub fn compare_alias_exp_date_with_order(
    a: &ConfigInputAliasDto,
    b: &ConfigInputAliasDto,
    order: AliasExpDateSortOrder,
) -> std::cmp::Ordering {
    match (a.exp_date, b.exp_date) {
        (Some(a_ts), Some(b_ts)) => match order {
            AliasExpDateSortOrder::NewestFirst => b_ts.cmp(&a_ts),
            AliasExpDateSortOrder::OldestFirst => a_ts.cmp(&b_ts),
        },
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
    .then_with(|| a.name.cmp(&b.name))
}

pub fn is_csv_file(url: &str) -> bool { url.to_lowercase().ends_with(CSV_EXTENSION) }

fn build_m3u_url(base: &Url, username: Option<&str>, password: Option<&str>) -> Result<Url, url::ParseError> {
    let base_origin = base.origin().ascii_serialization();
    let mut url = base_origin.parse::<Url>()?.join("get.php")?;
    {
        let mut qp = url.query_pairs_mut();
        qp.append_pair("username", username.unwrap_or(""));
        qp.append_pair("password", password.unwrap_or(""));
        qp.append_pair("type", "m3u_plus");
    }

    Ok(url)
}

fn csv_assign_mandatory_fields(alias: &mut ConfigInputAliasDto, input_type: InputType) {
    if !alias.url.is_empty() {
        let mut provider_scheme = false;
        if alias.url.starts_with(PROVIDER_SCHEME_PREFIX) {
            provider_scheme = true;
            alias.url = alias.url.replacen(PROVIDER_SCHEME_PREFIX, "http://", 1);
        }
        match Url::parse(alias.url.as_str()) {
            Ok(url) => {
                let (username, password) = get_credentials_from_url(&url);
                if username.is_none() || password.is_none() {
                    // xtream url
                    if input_type == InputType::XtreamBatch {
                        alias.url = url.origin().ascii_serialization();
                    } else if input_type == InputType::M3uBatch && alias.username.is_some() && alias.password.is_some()
                    {
                        match build_m3u_url(&url, alias.username.as_deref(), alias.password.as_deref()) {
                            Ok(alias_url) => {
                                alias.url = alias_url.to_string();
                            }
                            Err(err) => {
                                error!("Could not build m3u url for alias {}: {err}", alias.name);
                            }
                        }
                    }
                } else {
                    if input_type == InputType::XtreamBatch {
                        alias.url = url.origin().ascii_serialization();
                    }
                    // m3u url
                    alias.username = username;
                    alias.password = password;
                }

                if alias.name.is_empty() {
                    let username = alias.username.as_deref().unwrap_or_default();
                    let domain: Vec<&str> = url.domain().unwrap_or_default().split('.').collect();
                    if domain.len() > 1 {
                        alias.name = format!("{}_{username}", domain[domain.len() - 2]).intern();
                    } else {
                        alias.name = username.intern();
                    }
                }
            }
            Err(err) => {
                warn!("Could not parse URL '{}' for alias: {err}", sanitize_sensitive_info(&alias.url));
            }
        }
        if provider_scheme {
            alias.url = alias.url.replacen("http://", PROVIDER_SCHEME_PREFIX, 1);
        }
    }
}

fn str_to_bool(val: &str) -> bool {
    if val.is_empty() || val == "1" {
        return true;
    }
    if val == "0" || val.eq_ignore_ascii_case("f") || val.eq_ignore_ascii_case("false") {
        return false;
    }
    true
}

fn csv_assign_config_input_column(
    config_input: &mut ConfigInputAliasDto,
    input_type: InputType,
    header: &str,
    raw_value: &str,
) -> Result<(), io::Error> {
    let value = raw_value.trim();
    if !value.is_empty() {
        match header {
            FIELD_URL => {
                let url = Url::parse(value.trim()).map_err(to_io_error)?;
                config_input.url = url.to_string();
            }
            FIELD_MAX_CON => {
                let max_connections = value.parse::<u16>().unwrap_or(1);
                config_input.max_connections = max_connections;
            }
            FIELD_PRIO => {
                let priority = value.parse::<i16>().unwrap_or(0);
                config_input.priority = priority;
            }
            FIELD_NAME => {
                config_input.name = value.intern();
            }
            FIELD_USERNAME => {
                config_input.username = Some(value.to_string());
            }
            FIELD_PASSWORD => {
                config_input.password = Some(value.to_string());
            }
            FIELD_EXP_DATE => {
                config_input.exp_date = parse_timestamp(value).unwrap_or_else(|e| {
                    error!("Failed to parse exp_date '{value}': {e}");
                    None
                });
            }
            FIELD_ENABLED => {
                config_input.enabled = str_to_bool(value);
            }
            FIELD_ACCOUNT_DISABLED_REASON => {
                config_input.account_disabled_reason = Some(if value.eq_ignore_ascii_case("manual") {
                    AccountDisableReason::Manual
                } else if value.eq_ignore_ascii_case("auto") {
                    AccountDisableReason::Auto
                } else {
                    return Err(Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("invalid account_disabled_reason '{value}'"),
                    ));
                });
            }
            FIELD_STALKER_MAC_ADDRESS if input_type == InputType::StalkerBatch => {
                let stalker = config_input.stalker.get_or_insert_with(StalkerInputConfigDto::default);
                let device = stalker.device.get_or_insert_with(StalkerDeviceProfileDto::default);
                device.mac_address = Some(value.to_string());
            }
            FIELD_STALKER_AUTH_MODE if input_type == InputType::StalkerBatch => {
                let auth_mode = value.parse::<StalkerAuthMode>().map_err(to_io_error)?;
                let stalker = config_input.stalker.get_or_insert_with(StalkerInputConfigDto::default);
                stalker.auth_mode = auth_mode;
                stalker.explicit_presets.auth_mode = true;
            }
            FIELD_STALKER_MAG_PRESET if input_type == InputType::StalkerBatch => {
                let mag_preset = value.parse::<StalkerMagPreset>().map_err(to_io_error)?;
                let stalker = config_input.stalker.get_or_insert_with(StalkerInputConfigDto::default);
                stalker.mag_preset = mag_preset;
                stalker.explicit_presets.mag_preset = true;
            }
            FIELD_STALKER_ENDPOINT_PREFERENCE if input_type == InputType::StalkerBatch => {
                let endpoint_preference = value.parse::<StalkerEndpointPreference>().map_err(to_io_error)?;
                let stalker = config_input.stalker.get_or_insert_with(StalkerInputConfigDto::default);
                stalker.endpoint_preference = endpoint_preference;
                stalker.explicit_presets.endpoint_preference = true;
            }
            _ => {}
        }
    }
    Ok(())
}

pub fn csv_read_inputs_from_reader(
    batch_input_type: InputType,
    reader: impl BufRead,
) -> Result<Vec<ConfigInputAliasDto>, Error> {
    let input_type = match batch_input_type {
        InputType::M3uBatch | InputType::M3u => InputType::M3uBatch,
        InputType::XtreamBatch | InputType::Xtream => InputType::XtreamBatch,
        InputType::Stalker | InputType::StalkerBatch => InputType::StalkerBatch,
        InputType::Library => InputType::Library,
        InputType::MusicLibrary => InputType::MusicLibrary,
        InputType::MusicRadio => InputType::MusicRadio,
        InputType::TvChannel => InputType::TvChannel,
        InputType::Emby
        | InputType::Jellyfin
        | InputType::Silo
        | InputType::Plex
        | InputType::Staged
        | InputType::Plugin => batch_input_type,
    };
    let mut result = vec![];
    let mut default_columns = vec![];
    default_columns.extend_from_slice(DEFAULT_COLUMNS);
    let mut header_defined = false;
    let mut quoted = false;
    for (line_idx, line) in reader.lines().enumerate() {
        let line = line?;
        if line.is_empty() {
            continue;
        }
        if has_quoted_fields_marker(&line) {
            quoted = true;
            continue;
        }
        if line.starts_with(HEADER_PREFIX) {
            if !header_defined {
                header_defined = true;
                default_columns = line[1..]
                    .split(CSV_SEPARATOR)
                    .map(|s| match s {
                        FIELD_URL => FIELD_URL,
                        FIELD_MAX_CON => FIELD_MAX_CON,
                        FIELD_PRIO => FIELD_PRIO,
                        FIELD_NAME => FIELD_NAME,
                        FIELD_USERNAME => FIELD_USERNAME,
                        FIELD_PASSWORD => FIELD_PASSWORD,
                        FIELD_EXP_DATE => FIELD_EXP_DATE,
                        FIELD_ENABLED => FIELD_ENABLED,
                        FIELD_ACCOUNT_DISABLED_REASON => FIELD_ACCOUNT_DISABLED_REASON,
                        FIELD_STALKER_MAC_ADDRESS => FIELD_STALKER_MAC_ADDRESS,
                        FIELD_STALKER_AUTH_MODE => FIELD_STALKER_AUTH_MODE,
                        FIELD_STALKER_MAG_PRESET => FIELD_STALKER_MAG_PRESET,
                        FIELD_STALKER_ENDPOINT_PREFERENCE => FIELD_STALKER_ENDPOINT_PREFERENCE,
                        _ => {
                            error!("Field {s} is unsupported for csv input");
                            FIELD_UNKNOWN
                        }
                    })
                    .collect();
            }
            continue;
        }

        let mut config_input = ConfigInputAliasDto {
            id: 0,
            name: "".intern(),
            url: String::new(),
            username: None,
            password: None,
            priority: 0,
            max_connections: 1,
            exp_date: None,
            enabled: true,
            stalker: None,
            account_disabled_reason: None,
        };

        let columns = split_csv_line(&line, CSV_SEPARATOR, quoted);
        // Expand env placeholders per field, after the split, so an expanded separator or quote stays in its field.
        let columns: Vec<String> = columns.iter().map(|field| resolve_env_var(field.as_str())).collect();
        let mut invalid = false;
        for (&header, value) in default_columns.iter().zip(columns.iter()) {
            if let Err(err) = csv_assign_config_input_column(&mut config_input, input_type, header, value) {
                error!("Could not parse input line: {} err: {err}", line_idx + 1);
                invalid = true;
            }
        }
        if invalid {
            continue;
        }
        // An enabled account carries no disable reason; a stale one must not survive.
        if config_input.enabled {
            config_input.account_disabled_reason = None;
        }
        csv_assign_mandatory_fields(&mut config_input, input_type);
        if config_input.url.is_empty() {
            warn!("Skipping CSV line {}: missing or invalid url", line_idx + 1);
            continue;
        }
        result.push(config_input);
    }
    Ok(result)
}

async fn csv_read_inputs_from_path(
    input_type: InputType,
    file_path: &Path,
) -> Result<(PathBuf, Vec<ConfigInputAliasDto>), Error> {
    match get_local_file_content(file_path).await {
        Ok(content) => {
            Ok((file_path.to_path_buf(), csv_read_inputs_from_reader(input_type, file_reader(Cursor::new(content)))?))
        }
        Err(err) => Err(err),
    }
}

pub async fn csv_read_inputs(
    input_type: InputType,
    file_uri: &str,
) -> Result<(PathBuf, Vec<ConfigInputAliasDto>), Error> {
    let file_path = get_csv_file_path(file_uri)?;
    csv_read_inputs_from_path(input_type, &file_path).await
}

// `get_csv_file_path` lives in `utils::file_utils`; re-exported by
// `repository::mod` so existing call sites are unchanged.
pub use tuliprox_core::utils::get_csv_file_path;

pub async fn csv_backup_file(csv_path: &Path, backup_dir: &str) -> Result<PathBuf, TuliproxError> {
    let backup = tuliprox_core::utils::backup_config_file(csv_path, Path::new(backup_dir))
        .await
        .map_err(|err| TuliproxError::ConfigInput(format!("Could not back up alias CSV: {err}")))?;
    if let Err(err) = copy_csv_acl(csv_path, &backup).await {
        let _ = tokio::fs::remove_file(backup).await;
        return Err(TuliproxError::ConfigInput(format!("Could not preserve alias CSV backup ACL: {err}")));
    }
    Ok(backup)
}

async fn csv_write_input_to_path(file_path: &Path, aliases: &[ConfigInputAliasDto]) -> Result<(), Error> {
    csv_write_content_to_path(file_path, csv_render_aliases(aliases)).await
}

fn csv_render_aliases(aliases: &[ConfigInputAliasDto]) -> String {
    let write_stalker_fields = aliases.iter().any(|alias| alias.stalker.is_some());
    let write_reason_field = aliases
        .iter()
        .any(|alias| !alias.enabled && alias.account_disabled_reason == Some(AccountDisableReason::Manual));
    let mut content = String::new();
    content.push(HEADER_PREFIX);
    content.push_str(FIELD_NAME);
    content.push(CSV_SEPARATOR);
    content.push_str(FIELD_USERNAME);
    content.push(CSV_SEPARATOR);
    content.push_str(FIELD_PASSWORD);
    content.push(CSV_SEPARATOR);
    content.push_str(FIELD_URL);
    content.push(CSV_SEPARATOR);
    if write_stalker_fields {
        content.push_str(FIELD_STALKER_MAC_ADDRESS);
        content.push(CSV_SEPARATOR);
        content.push_str(FIELD_STALKER_AUTH_MODE);
        content.push(CSV_SEPARATOR);
        content.push_str(FIELD_STALKER_MAG_PRESET);
        content.push(CSV_SEPARATOR);
        content.push_str(FIELD_STALKER_ENDPOINT_PREFERENCE);
        content.push(CSV_SEPARATOR);
    }
    content.push_str(FIELD_ENABLED);
    content.push(CSV_SEPARATOR);
    if write_reason_field {
        content.push_str(FIELD_ACCOUNT_DISABLED_REASON);
        content.push(CSV_SEPARATOR);
    }
    content.push_str(FIELD_MAX_CON);
    content.push(CSV_SEPARATOR);
    content.push_str(FIELD_PRIO);
    content.push(CSV_SEPARATOR);
    content.push_str(FIELD_EXP_DATE);
    content.push('\n');
    // After the header, so the header stays the first line of the file.
    content.push_str(QUOTED_FIELDS_MARKER);
    content.push('\n');

    for alias in aliases {
        push_csv_field(&mut content, &alias.name, true);
        content.push(CSV_SEPARATOR);
        push_csv_field(&mut content, alias.username.as_deref().unwrap_or(""), true);
        content.push(CSV_SEPARATOR);
        push_csv_field(&mut content, alias.password.as_deref().unwrap_or(""), true);
        content.push(CSV_SEPARATOR);
        push_csv_field(&mut content, &alias.url, true);
        content.push(CSV_SEPARATOR);
        if write_stalker_fields {
            if let Some(stalker) = alias.stalker.as_ref() {
                push_csv_field(
                    &mut content,
                    stalker.device.as_ref().and_then(|device| device.mac_address.as_deref()).unwrap_or(""),
                    true,
                );
                content.push(CSV_SEPARATOR);
                // Presets the alias did not set stay empty, so reading the file back keeps them inherited.
                let explicit = stalker.explicit_presets;
                if explicit.auth_mode || !StalkerAuthMode::is_default(&stalker.auth_mode) {
                    content.push_str(stalker.auth_mode.as_ref());
                }
                content.push(CSV_SEPARATOR);
                if explicit.mag_preset || !StalkerMagPreset::is_default(&stalker.mag_preset) {
                    content.push_str(stalker.mag_preset.as_ref());
                }
                content.push(CSV_SEPARATOR);
                if explicit.endpoint_preference || !StalkerEndpointPreference::is_default(&stalker.endpoint_preference)
                {
                    content.push_str(stalker.endpoint_preference.as_ref());
                }
            } else {
                content.push_str(";;;");
            }
            content.push(CSV_SEPARATOR);
        }
        content.push_str(if alias.enabled { "1" } else { "0" });
        content.push(CSV_SEPARATOR);
        if write_reason_field {
            if !alias.enabled {
                content.push_str(alias.account_disabled_reason.map_or("", |reason| reason.as_str()));
            }
            content.push(CSV_SEPARATOR);
        }
        content.push_str(&alias.max_connections.to_string());
        content.push(CSV_SEPARATOR);
        content.push_str(&alias.priority.to_string());
        content.push(CSV_SEPARATOR);
        if let Some(exp) = alias.exp_date {
            content.push_str(&shared::utils::unix_ts_to_str_with_format(exp, "%Y-%m-%d %H:%M:%S").unwrap_or_default());
        }
        content.push('\n');
    }
    content
}

/// Backs up and replaces the CSV only when `content` differs from the file, then prunes old backups.
/// A failed backup aborts before the original is overwritten.
async fn csv_replace_with_backup(csv_path: &Path, content: String, backup_dir: &str) -> Result<bool, TuliproxError> {
    let current = tokio::fs::read(csv_path)
        .await
        .map_err(|err| TuliproxError::ConfigInput(format!("Could not read alias CSV {}: {err}", csv_path.display())))?;
    if current == content.as_bytes() {
        return Ok(false);
    }
    csv_write_with_backup(csv_path, content, backup_dir).await?;
    Ok(true)
}

async fn csv_write_with_backup(csv_path: &Path, content: String, backup_dir: &str) -> Result<(), TuliproxError> {
    csv_backup_file(csv_path, backup_dir).await?;
    let written = csv_write_content_to_path(csv_path, content).await;
    if let Err(err) = tuliprox_core::utils::prune_config_backups(csv_path, Path::new(backup_dir)).await {
        warn!("Could not prune alias CSV backups: {err}");
    }
    written.map_err(|err| TuliproxError::ConfigInput(err.to_string()))
}

async fn csv_write_content_to_path(file_path: &Path, content: String) -> Result<(), Error> {
    let tmp_path = csv_temp_path(file_path)?;
    tokio::fs::write(&tmp_path, content).await.map_err(to_io_error)?;
    if let Err(err) = preserve_csv_metadata(file_path, &tmp_path).await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(err);
    }
    if let Err(err) = replace_csv_file(&tmp_path, file_path).await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(err);
    }
    Ok(())
}

async fn preserve_csv_metadata(file_path: &Path, tmp_path: &Path) -> Result<(), Error> {
    let metadata = match tokio::fs::metadata(file_path).await {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    tokio::fs::set_permissions(tmp_path, metadata.permissions()).await?;
    copy_csv_acl(file_path, tmp_path).await
}

#[allow(clippy::unused_async)]
async fn copy_csv_acl(source: &Path, target: &Path) -> io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let source = source.to_path_buf();
        let target = target.to_path_buf();
        tokio::task::spawn_blocking(move || copy_platform_acl(&source, &target))
            .await
            .map_err(|err| io::Error::other(format!("ACL copy task failed: {err}")))?
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (source, target);
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn copy_platform_acl(source: &Path, target: &Path) -> io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};

    const ACL_NAME: &[u8] = b"system.posix_acl_access\0";
    let source = CString::new(source.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "source path contains a null byte"))?;
    let target = CString::new(target.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "target path contains a null byte"))?;
    let acl = match read_acl_value(|buffer, size| {
        // SAFETY: The paths are null-terminated and buffer is either null for a size probe or valid for size bytes.
        let result = unsafe { libc::getxattr(source.as_ptr(), ACL_NAME.as_ptr().cast(), buffer, size) };
        if result < 0 {
            Err(io::Error::last_os_error())
        } else {
            usize::try_from(result).map_err(|_| io::Error::other("ACL size is invalid"))
        }
    }) {
        Ok(acl) => acl,
        Err(err) if acl_is_missing_or_unsupported(&err) => {
            // SAFETY: Both pointers are valid null-terminated strings.
            let removed = unsafe { libc::removexattr(target.as_ptr(), ACL_NAME.as_ptr().cast()) };
            if removed != 0 {
                let remove_err = io::Error::last_os_error();
                if !acl_is_missing_or_unsupported(&remove_err) {
                    return Err(remove_err);
                }
            }
            return Ok(());
        }
        Err(err) => return Err(err),
    };
    // SAFETY: The target path, attribute name, and ACL buffer are valid for the duration of the call.
    let written =
        unsafe { libc::setxattr(target.as_ptr(), ACL_NAME.as_ptr().cast(), acl.as_ptr().cast(), acl.len(), 0) };
    if written == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "linux")]
fn read_acl_value(mut getxattr: impl FnMut(*mut libc::c_void, usize) -> io::Result<usize>) -> io::Result<Vec<u8>> {
    const MAX_ATTEMPTS: usize = 3;

    for _ in 0..MAX_ATTEMPTS {
        let size = getxattr(std::ptr::null_mut(), 0)?;
        let mut acl = vec![0_u8; size];
        let buffer = if acl.is_empty() { std::ptr::null_mut() } else { acl.as_mut_ptr().cast() };
        match getxattr(buffer, acl.len()) {
            Ok(read) => {
                acl.truncate(read);
                return Ok(acl);
            }
            Err(err) if err.raw_os_error() == Some(libc::ERANGE) => {}
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::from_raw_os_error(libc::ERANGE))
}

#[cfg(target_os = "macos")]
fn copy_platform_acl(source: &Path, target: &Path) -> io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};

    let source = CString::new(source.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "source path contains a null byte"))?;
    let target = CString::new(target.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "target path contains a null byte"))?;
    // SAFETY: Both paths are valid null-terminated strings; COPYFILE_ACL copies metadata without replacing file data.
    let result = unsafe { libc::copyfile(source.as_ptr(), target.as_ptr(), std::ptr::null_mut(), libc::COPYFILE_ACL) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "linux")]
fn acl_is_missing_or_unsupported(err: &io::Error) -> bool {
    err.raw_os_error() == Some(libc::ENODATA) || err.raw_os_error() == Some(libc::ENOTSUP)
}

async fn replace_csv_file(source: &Path, target: &Path) -> io::Result<()> {
    match tokio::fs::rename(source, target).await {
        Ok(()) => Ok(()),
        Err(err) => {
            #[cfg(windows)]
            if matches!(tokio::fs::try_exists(target).await, Ok(true)) {
                return replace_existing_csv_windows(source, target).await;
            }
            Err(err)
        }
    }
}

#[cfg(windows)]
async fn replace_existing_csv_windows(source: &Path, target: &Path) -> io::Result<()> {
    use std::{iter::once, os::windows::ffi::OsStrExt};
    use windows_sys::Win32::Storage::FileSystem::ReplaceFileW;

    let backup_path = target.with_extension(format!("replace-backup-{}", Uuid::new_v4()));
    let source_wide = source.as_os_str().encode_wide().chain(once(0)).collect::<Vec<_>>();
    let target_wide = target.as_os_str().encode_wide().chain(once(0)).collect::<Vec<_>>();
    let backup_wide = backup_path.as_os_str().encode_wide().chain(once(0)).collect::<Vec<_>>();
    let replace_result = tokio::task::spawn_blocking(move || {
        // SAFETY: All path buffers are null-terminated and remain alive for the complete system call.
        let result = unsafe {
            ReplaceFileW(
                target_wide.as_ptr(),
                source_wide.as_ptr(),
                backup_wide.as_ptr(),
                0,
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        if result == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    })
    .await
    .map_err(|err| io::Error::other(format!("Windows file replacement task failed: {err}")))?;

    match replace_result {
        Ok(()) => {
            let _ = tokio::fs::remove_file(&backup_path).await;
            Ok(())
        }
        Err(replace_err) => {
            if !matches!(tokio::fs::try_exists(target).await, Ok(true))
                && matches!(tokio::fs::try_exists(&backup_path).await, Ok(true))
            {
                tokio::fs::rename(&backup_path, target).await.map_err(|restore_err| {
                    io::Error::other(format!(
                        "File replacement failed ({replace_err}); restoring the original failed: {restore_err}"
                    ))
                })?;
            }
            Err(replace_err)
        }
    }
}

fn csv_temp_path(file_path: &Path) -> Result<PathBuf, Error> {
    let file_name = file_path.file_name().and_then(|name| name.to_str()).ok_or_else(|| {
        string_to_io_error(format!("Could not derive filename for alias CSV {}", file_path.display()))
    })?;
    let suffix = CSV_TEMP_SUFFIX.fetch_add(1, Ordering::Relaxed);
    Ok(file_path.with_file_name(format!(".{file_name}.tmp-{}-{suffix}", std::process::id())))
}

pub async fn csv_write_inputs(file_uri: &str, aliases: &[ConfigInputAliasDto]) -> Result<(), Error> {
    let file_path = get_csv_file_path(file_uri)?;
    csv_write_input_to_path(&file_path, aliases).await
}

#[allow(clippy::too_many_arguments)]
pub async fn csv_patch_batch_append(
    csv_path: &Path,
    input_type: InputType,
    alias_name: &str,
    base_url: &str,
    username: &str,
    password: &str,
    exp_date: Option<i64>,
    backup_dir: &str,
) -> Result<(), TuliproxError> {
    // TODO check if alias name exists in any config ?

    let (file_path, mut aliases) = csv_read_inputs_from_path(input_type, csv_path)
        .map_err(|err| TuliproxError::ConfigInput(format!("{err}")))
        .await?;

    let url = if input_type == InputType::M3uBatch {
        let base = Url::parse(base_url).map_err(|e| TuliproxError::Config(format!("{e}")))?;
        build_m3u_url(&base, Some(username), Some(password))
            .map_err(|e| TuliproxError::ConfigInput(format!("{e}")))?
            .to_string()
    } else {
        base_url.to_string()
    };

    let alias = ConfigInputAliasDto {
        id: 0,
        name: alias_name.intern(),
        url,
        username: Some(username.to_string()),
        password: Some(password.to_string()),
        priority: 0,
        max_connections: 1,
        exp_date,
        enabled: true,
        stalker: None,
        account_disabled_reason: None,
    };
    aliases.push(alias);

    csv_replace_with_backup(&file_path, csv_render_aliases(&aliases), backup_dir).await?;
    Ok(())
}

fn csv_alias_has_credentials(alias: &ConfigInputAliasDto, username: &str, password: &str) -> bool {
    (alias.username.as_deref() == Some(username) && alias.password.as_deref() == Some(password))
        || matches!(get_credentials_from_url_str(&alias.url), (Some(u), Some(p)) if u == username && p == password)
}

pub async fn csv_patch_batch_update_exp_date(
    input_type: InputType,
    csv_path: &Path,
    account_name: &Arc<str>,
    username: &str,
    password: &str,
    exp_date: i64,
    backup_dir: &str,
) -> Result<(), TuliproxError> {
    let mut matched = false;
    let (file_path, mut aliases) = csv_read_inputs_from_path(input_type, csv_path)
        .map_err(|err| TuliproxError::ConfigInput(format!("{err}")))
        .await?;
    let name_matches = aliases.iter().any(|alias| &alias.name == account_name);
    for alias in &mut aliases {
        if &alias.name == account_name || (!name_matches && csv_alias_has_credentials(alias, username, password)) {
            // A panel renewal updates the account; it lifts an automatic exclusion but never a manual one.
            let manually_disabled = alias.is_manually_disabled();
            alias.exp_date = Some(exp_date);
            alias.max_connections = 1;
            if !manually_disabled {
                alias.enabled = true;
                alias.account_disabled_reason = None;
            }
            matched = true;
        }
    }

    if matched {
        csv_replace_with_backup(&file_path, csv_render_aliases(&aliases), backup_dir).await?;
    } else {
        warn!("panel_api: could not find batch csv row for account {account_name}");
    }
    Ok(())
}

pub struct CsvAccountPatchResult {
    pub changed: bool,
    pub matched: Vec<ProviderAccountIdentity>,
}

fn match_csv_account_credentials<'a>(
    columns: &[String],
    values: &[String],
    updates: &'a [BatchAccountStateUpdate],
) -> Option<&'a BatchAccountStateUpdate> {
    let username = columns.iter().position(|column| column == FIELD_USERNAME).and_then(|index| values.get(index))?;
    let password = columns.iter().position(|column| column == FIELD_PASSWORD).and_then(|index| values.get(index))?;
    let url = columns.iter().position(|column| column == FIELD_URL).and_then(|index| values.get(index));
    let username = resolve_env_var(username);
    let password = resolve_env_var(password);
    let url = url.map(|url| resolve_env_var(url));
    updates.iter().find(|update| {
        update.username.as_deref() == Some(username.as_str())
            && update.password.as_deref() == Some(password.as_str())
            && update.url.as_ref().is_none_or(|expected| url.as_ref().is_some_and(|url| url.trim() == expected))
    })
}

pub async fn csv_patch_batch_update_account_states(
    _input_type: InputType,
    csv_path: &Path,
    updates: &[BatchAccountStateUpdate],
    backup_dir: &str,
) -> Result<CsvAccountPatchResult, TuliproxError> {
    if updates.is_empty() {
        return Ok(CsvAccountPatchResult { changed: false, matched: Vec::new() });
    }

    let content = get_local_file_content(csv_path).await.map_err(|err| TuliproxError::ConfigInput(format!("{err}")))?;
    let updates_by_name =
        updates.iter().map(|update| (update.account_name.as_ref(), update)).collect::<HashMap<_, _>>();
    let mut columns = DEFAULT_COLUMNS.iter().map(|column| (*column).to_string()).collect::<Vec<_>>();
    let mut header_defined = false;
    let mut header_extended = false;
    let mut matched = Vec::new();
    let mut changed = false;
    let mut patched = String::with_capacity(content.len());
    let quoted = content.lines().any(has_quoted_fields_marker);
    for raw_line in content.split_inclusive('\n') {
        let has_newline = raw_line.ends_with('\n');
        let line_with_cr = raw_line.strip_suffix('\n').unwrap_or(raw_line);
        let has_carriage_return = line_with_cr.ends_with('\r');
        let line = line_with_cr.strip_suffix('\r').unwrap_or(line_with_cr);
        if line.starts_with(HEADER_PREFIX) {
            let header_columns = line[1..].split(CSV_SEPARATOR).collect::<Vec<_>>();
            let is_header = !header_defined && header_columns.contains(&FIELD_NAME);
            if is_header {
                header_defined = true;
                columns = header_columns.into_iter().map(ToString::to_string).collect();
                for required in [FIELD_ENABLED, FIELD_EXP_DATE] {
                    if !columns.iter().any(|column| column == required) {
                        columns.push(required.to_string());
                        header_extended = true;
                    }
                }
            }
            if is_header && header_extended {
                patched.push(HEADER_PREFIX);
                push_csv_row(&mut patched, &columns, quoted);
                push_line_ending(&mut patched, has_newline, has_carriage_return);
            } else {
                patched.push_str(raw_line);
            }
            continue;
        }
        if line.is_empty() {
            patched.push_str(raw_line);
            continue;
        }

        let name_index = columns.iter().position(|column| column == FIELD_NAME);
        let exp_index = columns.iter().position(|column| column == FIELD_EXP_DATE);
        let enabled_index = columns.iter().position(|column| column == FIELD_ENABLED);
        let mut values = split_csv_line(line, CSV_SEPARATOR, quoted);
        if header_extended && values.len() < columns.len() {
            values.resize(columns.len(), String::new());
        }
        let update = name_index
            .and_then(|index| values.get(index))
            .map(|name| resolve_env_var(name.as_str()))
            .and_then(|name| updates_by_name.get(name.as_str()).copied())
            .filter(|update| {
                (update.username.is_none() && update.password.is_none())
                    || match_csv_account_credentials(&columns, &values, std::slice::from_ref(*update)).is_some()
            })
            .or_else(|| match_csv_account_credentials(&columns, &values, updates));
        if let Some(update) = update {
            if values.len() < columns.len() {
                values.resize(columns.len(), String::new());
            }
            matched.push(update.identity);
            if let (Some(index), Some(exp_date)) = (exp_index, update.exp_date) {
                let expiration = shared::utils::unix_ts_to_str_with_format(exp_date, "%Y-%m-%d %H:%M:%S")
                    .unwrap_or_else(|| exp_date.to_string());
                if values[index] != expiration {
                    values[index] = expiration;
                    changed = true;
                }
            }
            if update.disable {
                // Resolve env placeholders for the decision only; the raw field stays untouched
                // unless the disable itself has to write it.
                let resolved_enabled = enabled_index
                    .and_then(|index| values.get(index))
                    .map(|value| resolve_env_var(value.trim()).trim().to_owned());
                let was_enabled = resolved_enabled.as_deref().is_some_and(str_to_bool);
                if let Some(index) = enabled_index.filter(|_| resolved_enabled.as_deref() != Some("0")) {
                    values[index] = "0".to_string();
                    changed = true;
                }
                // An automatic disable of an enabled row carries no reason; only
                // an already disabled row keeps its reason.
                if was_enabled && clear_csv_disable_reason(&mut values, &columns) {
                    changed = true;
                }
            }
        }
        if update.is_some() || header_extended {
            push_csv_row(&mut patched, &values, quoted);
            push_line_ending(&mut patched, has_newline, has_carriage_return);
        } else {
            patched.push_str(raw_line);
        }
    }
    if changed {
        csv_write_with_backup(csv_path, patched, backup_dir).await?;
    }
    Ok(CsvAccountPatchResult { changed, matched })
}

/// Clears the disable reason of a row that an automatic update just disabled.
fn clear_csv_disable_reason(values: &mut [String], columns: &[String]) -> bool {
    if let Some(index) = columns.iter().position(|column| column == FIELD_ACCOUNT_DISABLED_REASON) {
        if !values[index].trim().is_empty() {
            values[index].clear();
            return true;
        }
    }
    false
}

fn push_csv_row(content: &mut String, values: &[String], quoted: bool) {
    if let Some((first, remaining)) = values.split_first() {
        push_csv_field(content, first, quoted);
        for value in remaining {
            content.push(CSV_SEPARATOR);
            push_csv_field(content, value, quoted);
        }
    }
}

fn push_line_ending(content: &mut String, has_newline: bool, has_carriage_return: bool) {
    if has_carriage_return {
        content.push('\r');
    }
    if has_newline {
        content.push('\n');
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn csv_patch_batch_update_credentials(
    input_type: InputType,
    csv_path: &Path,
    account_name: &Arc<str>,
    old_username: &str,
    old_password: &str,
    new_username: &str,
    new_password: &str,
    exp_date: Option<i64>,
    backup_dir: &str,
) -> Result<(), TuliproxError> {
    let mut matched = false;
    let (file_path, mut aliases) = csv_read_inputs_from_path(input_type, csv_path)
        .map_err(|err| TuliproxError::ConfigInput(format!("{err}")))
        .await?;
    // Exactly one row changes: a parked row further down can still hold the old credentials.
    // The main account of a batch goes by the name of its input. That name may belong to no row, or to a row of
    // another account, so a name alone counts least. The main account is an enabled row, so a disabled row
    // is taken only when nothing else matches.
    let rank = |alias: &ConfigInputAliasDto| {
        let named = &alias.name == account_name;
        let has_new = csv_alias_has_credentials(alias, new_username, new_password);
        let has_old = csv_alias_has_credentials(alias, old_username, old_password);
        let class = match (named, has_new, has_old) {
            (true, true, _) | (true, _, true) => 0,
            (_, true, _) => 1,
            (_, _, true) => 2,
            (true, ..) => 3,
            _ => return None,
        };
        Some((!alias.enabled, class))
    };
    let row = aliases
        .iter()
        .enumerate()
        .filter_map(|(index, alias)| rank(alias).map(|rank| (rank, index)))
        .min()
        .map(|(_, index)| index);

    if let Some(alias) = row.and_then(|row| aliases.get_mut(row)) {
        alias.username = Some(new_username.to_string());
        alias.password = Some(new_password.to_string());
        if !alias.is_manually_disabled() {
            alias.enabled = true;
            alias.account_disabled_reason = None;
        }
        alias.max_connections = 1;
        if let Some(exp_date) = exp_date {
            alias.exp_date = Some(exp_date);
        }

        if matches!(input_type, InputType::M3uBatch | InputType::M3u) {
            if let Ok(mut url) = Url::parse(alias.url.as_str()) {
                let mut pairs: Vec<(String, String)> =
                    url.query_pairs().map(|(k, v)| (k.to_string(), v.to_string())).collect();
                let mut has_user = false;
                let mut has_pass = false;
                for (k, v) in &mut pairs {
                    if k.eq_ignore_ascii_case("username") {
                        *v = new_username.to_string();
                        has_user = true;
                    } else if k.eq_ignore_ascii_case("password") {
                        *v = new_password.to_string();
                        has_pass = true;
                    }
                }
                if has_user || has_pass {
                    if !has_user {
                        pairs.push(("username".to_string(), new_username.to_string()));
                    }
                    if !has_pass {
                        pairs.push(("password".to_string(), new_password.to_string()));
                    }
                    url.query_pairs_mut().clear();
                    {
                        let mut qp = url.query_pairs_mut();
                        for (k, v) in pairs {
                            qp.append_pair(k.as_str(), v.as_str());
                        }
                    }
                    alias.url = url.to_string();
                }
            }
        }

        matched = true;
    }

    if matched {
        csv_replace_with_backup(&file_path, csv_render_aliases(&aliases), backup_dir).await?;
    } else {
        warn!("panel_api: could not find batch csv row to update credentials for account {account_name}");
    }
    Ok(())
}

pub async fn csv_patch_batch_remove_expired(
    input_type: InputType,
    csv_path: &Path,
    backup_dir: &str,
) -> Result<bool, TuliproxError> {
    let (file_path, mut aliases) = csv_read_inputs_from_path(input_type, csv_path)
        .map_err(|err| TuliproxError::ConfigInput(format!("{err}")))
        .await?;
    let before_len = aliases.len();
    aliases.retain(|alias| !is_input_expired(alias.exp_date));
    if before_len == aliases.len() {
        return Ok(false);
    }
    csv_replace_with_backup(&file_path, csv_render_aliases(&aliases), backup_dir).await
}

pub async fn csv_patch_batch_sort_by_exp_date(
    input_type: InputType,
    csv_path: &Path,
    order: AliasExpDateSortOrder,
    backup_dir: &str,
) -> Result<bool, TuliproxError> {
    let (file_path, mut aliases) = csv_read_inputs_from_path(input_type, csv_path)
        .map_err(|err| TuliproxError::ConfigInput(format!("{err}")))
        .await?;
    if aliases.len() < 2 {
        return Ok(false);
    }
    let compare = |a: &ConfigInputAliasDto, b: &ConfigInputAliasDto| compare_alias_exp_date_with_order(a, b, order);
    if aliases.windows(2).all(|pair| compare(&pair[0], &pair[1]) != std::cmp::Ordering::Greater) {
        return Ok(false);
    }
    aliases.sort_by(compare);
    csv_replace_with_backup(&file_path, csv_render_aliases(&aliases), backup_dir).await
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use super::read_acl_value;
    use super::{
        csv_backup_file, csv_patch_batch_sort_by_exp_date, csv_patch_batch_update_account_states,
        csv_read_inputs_from_path, csv_temp_path, csv_write_input_to_path, AliasExpDateSortOrder,
        BatchAccountStateUpdate, CsvAccountPatchResult,
    };
    use crate::csv_read_inputs_from_reader;
    use shared::model::{
        InputType, ProviderAccountIdentity, StalkerAuthMode, StalkerEndpointPreference, StalkerMagPreset,
    };
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::{io::Cursor, path::PathBuf, sync::Arc};
    use tuliprox_core::utils::file_reader;

    #[test]
    fn field_starting_with_the_comment_prefix_is_quoted_and_survives_a_reload() {
        let mut row = String::new();
        super::push_csv_field(&mut row, "#acct", true);
        assert_eq!(row, "\"#acct\"");
        assert_eq!(super::split_csv_line(&row, super::CSV_SEPARATOR, true), vec!["#acct".to_string()]);
    }

    #[test]
    fn split_csv_line_keeps_quoted_separators_and_unescapes_quotes() {
        assert_eq!(
            super::split_csv_line(r#"a;"p;w""d";"x""y""#, super::CSV_SEPARATOR, true),
            vec!["a", r#"p;w"d"#, r#"x"y"#]
        );
        assert_eq!(super::split_csv_line("a;b;", super::CSV_SEPARATOR, true), vec!["a", "b", ""]);
    }

    #[test]
    fn file_without_the_quoted_fields_marker_keeps_quotes_literal() {
        let legacy = "#name;username;password;url\nacct;user;\"abc\";http://p.example/get.php\n";
        let aliases = csv_read_inputs_from_reader(InputType::XtreamBatch, legacy.as_bytes()).unwrap();
        assert_eq!(aliases[0].password.as_deref(), Some("\"abc\""), "legacy quotes are part of the password");

        let marked = format!("{}\n{legacy}", super::QUOTED_FIELDS_MARKER);
        let aliases = csv_read_inputs_from_reader(InputType::XtreamBatch, marked.as_bytes()).unwrap();
        assert_eq!(aliases[0].password.as_deref(), Some("abc"), "a marked file reads quotes as CSV quoting");

        // Rewriting a legacy file migrates it: the literal quotes survive a round trip through the marked format.
        let legacy_aliases = csv_read_inputs_from_reader(InputType::XtreamBatch, legacy.as_bytes()).unwrap();
        let rendered = super::csv_render_aliases(&legacy_aliases);
        assert_eq!(rendered.lines().nth(1), Some(super::QUOTED_FIELDS_MARKER));
        let reread = csv_read_inputs_from_reader(InputType::XtreamBatch, rendered.as_bytes()).unwrap();
        assert_eq!(reread[0].password.as_deref(), Some("\"abc\""));
    }

    #[test]
    fn split_csv_line_falls_back_to_plain_split_on_unterminated_quote() {
        assert_eq!(super::split_csv_line(r#"a;"b;c"#, super::CSV_SEPARATOR, true), vec!["a", "\"b", "c"]);
    }

    #[test]
    fn quoted_env_template_expands_after_the_field_split() {
        std::env::set_var("TULIPROX_TEST_CSV1_PASS_7F3A", "p;w");
        let content = "#name;username;password;url\n#!quoted-fields\nacct;user;\"${env:TULIPROX_TEST_CSV1_PASS_7F3A}\";http://p.example:8080\n";
        let aliases = csv_read_inputs_from_reader(InputType::XtreamBatch, content.as_bytes())
            .expect("marked batch with env template reads");
        assert_eq!(aliases.len(), 1);
        assert_eq!(aliases[0].password.as_deref(), Some("p;w"));
        assert_eq!(aliases[0].url, "http://p.example:8080");
        std::env::remove_var("TULIPROX_TEST_CSV1_PASS_7F3A");
    }

    #[test]
    fn env_value_with_a_quote_stays_a_literal_password_character() {
        std::env::set_var("TULIPROX_TEST_CSV3_PASS_9C5D", "p\"w;q");
        let content = "#name;username;password;url\n#!quoted-fields\nacct;user;\"${env:TULIPROX_TEST_CSV3_PASS_9C5D}\";http://p.example:8080\n";
        let aliases = csv_read_inputs_from_reader(InputType::XtreamBatch, content.as_bytes())
            .expect("marked batch with quoted env value reads");
        assert_eq!(aliases.len(), 1);
        assert_eq!(aliases[0].password.as_deref(), Some("p\"w;q"));
        assert_eq!(aliases[0].url, "http://p.example:8080");
        std::env::remove_var("TULIPROX_TEST_CSV3_PASS_9C5D");
    }

    #[tokio::test]
    async fn expiry_patch_keeps_quoted_env_template_and_reloads_password() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let csv_path = dir.path().join("aliases.csv");
        let backup_dir = dir.path().join("backups");
        std::env::set_var("TULIPROX_TEST_CSV2_PASS_8E4B", "p;w");
        let raw = "#name;username;password;url;enabled;exp_date\n#!quoted-fields\nacct;user;\"${env:TULIPROX_TEST_CSV2_PASS_8E4B}\";http://p.example:8080;1;2020-01-01 00:00:00\n";
        tokio::fs::write(&csv_path, raw).await?;
        let update = BatchAccountStateUpdate {
            identity: ProviderAccountIdentity::new("provider/acct", None, None),
            account_name: "acct".into(),
            username: None,
            password: None,
            url: None,
            exp_date: Some(2_000_000_000),
            disable: false,
        };
        let result = csv_patch_batch_update_account_states(
            InputType::XtreamBatch,
            &csv_path,
            &[update],
            backup_dir.to_string_lossy().as_ref(),
        )
        .await?;
        assert!(result.changed);
        assert_eq!(result.matched, vec![ProviderAccountIdentity::new("provider/acct", None, None)]);
        let written = tokio::fs::read_to_string(&csv_path).await?;
        assert!(written.contains("\"${env:TULIPROX_TEST_CSV2_PASS_8E4B}\""));
        let (_, aliases) = csv_read_inputs_from_path(InputType::XtreamBatch, &csv_path).await?;
        assert_eq!(aliases.len(), 1);
        assert_eq!(aliases[0].password.as_deref(), Some("p;w"));
        assert_eq!(aliases[0].url, "http://p.example:8080");
        std::env::remove_var("TULIPROX_TEST_CSV2_PASS_8E4B");
        Ok(())
    }

    #[test]
    fn batch_csv_round_trips_values_with_separators_and_quotes() -> Result<(), Box<dyn std::error::Error>> {
        let alias = shared::model::ConfigInputAliasDto {
            id: 0,
            name: "tricky".into(),
            url: "http://h.example:8080".to_string(),
            username: Some("u;1".to_string()),
            password: Some("p\"w;d".to_string()),
            priority: 0,
            max_connections: 2,
            exp_date: None,
            enabled: true,
            stalker: None,
            account_disabled_reason: None,
        };
        let content = super::csv_render_aliases(std::slice::from_ref(&alias));
        let read = csv_read_inputs_from_reader(InputType::XtreamBatch, Cursor::new(content))?;
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].username, alias.username);
        assert_eq!(read[0].password, alias.password);
        assert_eq!(read[0].url, alias.url);
        Ok(())
    }

    #[test]
    fn disable_reason_column_parses_and_renders_only_when_manual() -> Result<(), Box<dyn std::error::Error>> {
        use shared::model::AccountDisableReason;
        let content = "#name;username;password;url;enabled;account_disabled_reason\n\
manual;u;p;http://h.example:8080;0;manual\n\
auto;u2;p2;http://h.example:8080;0;\n";
        let aliases = csv_read_inputs_from_reader(InputType::XtreamBatch, Cursor::new(content))?;
        assert_eq!(aliases.len(), 2);
        assert_eq!(aliases[0].account_disabled_reason, Some(AccountDisableReason::Manual));
        assert_eq!(aliases[1].account_disabled_reason, None);

        let rendered = super::csv_render_aliases(&aliases);
        assert!(rendered.lines().next().is_some_and(|header| header.contains("account_disabled_reason")), "{rendered}");
        let reread = csv_read_inputs_from_reader(InputType::XtreamBatch, Cursor::new(rendered))?;
        assert_eq!(reread[0].account_disabled_reason, Some(AccountDisableReason::Manual));

        let rendered_auto = super::csv_render_aliases(&aliases[1..]);
        assert!(!rendered_auto.contains("account_disabled_reason"), "{rendered_auto}");

        let legacy = "#name;username;password;url;enabled\nold;u;p;http://h.example:8080;0\n";
        let legacy_aliases = csv_read_inputs_from_reader(InputType::XtreamBatch, Cursor::new(legacy))?;
        assert_eq!(legacy_aliases[0].account_disabled_reason, None);
        assert!(!legacy_aliases[0].enabled);
        Ok(())
    }

    #[test]
    fn stale_manual_reason_of_enabled_row_is_dropped_on_read_and_render() -> Result<(), Box<dyn std::error::Error>> {
        use shared::model::AccountDisableReason;
        let content = "#name;username;password;url;enabled;account_disabled_reason\n\
stale;u;p;http://h.example:8080;1;manual\n\
manual;u2;p2;http://h.example:8080;0;manual\n";
        let aliases = csv_read_inputs_from_reader(InputType::XtreamBatch, Cursor::new(content))?;
        assert_eq!(aliases.len(), 2);
        assert!(aliases[0].enabled);
        assert_eq!(aliases[0].account_disabled_reason, None);
        assert_eq!(aliases[1].account_disabled_reason, Some(AccountDisableReason::Manual));

        let mut stale_only = aliases[0].clone();
        stale_only.account_disabled_reason = Some(AccountDisableReason::Manual);
        let rendered_stale = super::csv_render_aliases(std::slice::from_ref(&stale_only));
        assert!(!rendered_stale.contains("account_disabled_reason"), "{rendered_stale}");

        let mut with_manual = aliases;
        with_manual[0].account_disabled_reason = Some(AccountDisableReason::Manual);
        let rendered = super::csv_render_aliases(&with_manual);
        let reread = csv_read_inputs_from_reader(InputType::XtreamBatch, Cursor::new(rendered))?;
        assert_eq!(reread[0].account_disabled_reason, None);
        assert_eq!(reread[1].account_disabled_reason, Some(AccountDisableReason::Manual));
        Ok(())
    }

    #[tokio::test]
    async fn batch_disable_of_stale_enabled_row_then_renewal_reenables() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let csv_path = dir.path().join("aliases.csv");
        let backup_dir = dir.path().join("backups");
        let raw = "#name;username;password;url;enabled;exp_date;account_disabled_reason\n\
acct;user;pass;http://p.example:8080;1;2020-01-01 00:00:00;manual\n";
        tokio::fs::write(&csv_path, raw).await?;
        let update = BatchAccountStateUpdate {
            identity: ProviderAccountIdentity::new("provider/acct", None, None),
            account_name: "acct".into(),
            username: None,
            password: None,
            url: None,
            exp_date: Some(2_000_000_000),
            disable: true,
        };
        let result = csv_patch_batch_update_account_states(
            InputType::XtreamBatch,
            &csv_path,
            std::slice::from_ref(&update),
            backup_dir.to_string_lossy().as_ref(),
        )
        .await?;
        assert!(result.changed);
        let (_, aliases) = csv_read_inputs_from_path(InputType::XtreamBatch, &csv_path).await?;
        assert_eq!(aliases.len(), 1);
        assert!(!aliases[0].enabled);
        assert_eq!(aliases[0].account_disabled_reason, None);
        super::csv_patch_batch_update_exp_date(
            InputType::XtreamBatch,
            &csv_path,
            &Arc::from("acct"),
            "user",
            "pass",
            2_000_000_100,
            backup_dir.to_string_lossy().as_ref(),
        )
        .await?;
        let (_, aliases) = csv_read_inputs_from_path(InputType::XtreamBatch, &csv_path).await?;
        assert!(aliases[0].enabled);
        assert_eq!(aliases[0].account_disabled_reason, None);
        Ok(())
    }

    #[tokio::test]
    async fn batch_auto_disable_preserves_manual_reason_for_false_and_zero_enabled_rows(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let csv_path = dir.path().join("aliases.csv");
        let backup_dir = dir.path().join("backups");
        let raw = "#name;username;password;url;enabled;exp_date;account_disabled_reason\n\
acct-false;user;pass;http://p.example:8080;false;2020-01-01 00:00:00;manual\n\
acct-zero;user2;pass2;http://p.example:8080;0;2020-01-01 00:00:00;manual\n";
        tokio::fs::write(&csv_path, raw).await?;
        let updates = [
            BatchAccountStateUpdate {
                identity: ProviderAccountIdentity::new("provider/acct-false", None, None),
                account_name: "acct-false".into(),
                username: None,
                password: None,
                url: None,
                exp_date: Some(2_000_000_000),
                disable: true,
            },
            BatchAccountStateUpdate {
                identity: ProviderAccountIdentity::new("provider/acct-zero", None, None),
                account_name: "acct-zero".into(),
                username: None,
                password: None,
                url: None,
                exp_date: Some(2_000_000_000),
                disable: true,
            },
        ];
        let result = csv_patch_batch_update_account_states(
            InputType::XtreamBatch,
            &csv_path,
            &updates,
            backup_dir.to_string_lossy().as_ref(),
        )
        .await?;
        assert!(result.changed);
        let (_, aliases) = csv_read_inputs_from_path(InputType::XtreamBatch, &csv_path).await?;
        assert_eq!(aliases.len(), 2);
        assert!(!aliases[0].enabled);
        assert_eq!(aliases[0].account_disabled_reason, Some(shared::model::AccountDisableReason::Manual));
        assert!(!aliases[1].enabled);
        assert_eq!(aliases[1].account_disabled_reason, Some(shared::model::AccountDisableReason::Manual));
        for (name, user, pass) in [("acct-false", "user", "pass"), ("acct-zero", "user2", "pass2")] {
            super::csv_patch_batch_update_exp_date(
                InputType::XtreamBatch,
                &csv_path,
                &Arc::from(name),
                user,
                pass,
                2_000_000_100,
                backup_dir.to_string_lossy().as_ref(),
            )
            .await?;
        }
        let (_, aliases) = csv_read_inputs_from_path(InputType::XtreamBatch, &csv_path).await?;
        assert!(!aliases[0].enabled);
        assert_eq!(aliases[0].account_disabled_reason, Some(shared::model::AccountDisableReason::Manual));
        assert!(!aliases[1].enabled);
        assert_eq!(aliases[1].account_disabled_reason, Some(shared::model::AccountDisableReason::Manual));
        Ok(())
    }

    #[tokio::test]
    async fn batch_auto_disable_preserves_manual_reason_for_env_disabled_row() -> Result<(), Box<dyn std::error::Error>>
    {
        std::env::set_var("TULIPROX_TEST_CSV_ENABLED_9Z", "0");
        let dir = tempfile::tempdir()?;
        let csv_path = dir.path().join("aliases.csv");
        let backup_dir = dir.path().join("backups");
        let raw = "#name;username;password;url;enabled;exp_date;account_disabled_reason\n\
acct-env;user;pass;http://p.example:8080;${env:TULIPROX_TEST_CSV_ENABLED_9Z};2020-01-01 00:00:00;manual\n";
        tokio::fs::write(&csv_path, raw).await?;
        let update = BatchAccountStateUpdate {
            identity: ProviderAccountIdentity::new("provider/acct-env", None, None),
            account_name: "acct-env".into(),
            username: None,
            password: None,
            url: None,
            exp_date: Some(2_000_000_000),
            disable: true,
        };
        let result = csv_patch_batch_update_account_states(
            InputType::XtreamBatch,
            &csv_path,
            std::slice::from_ref(&update),
            backup_dir.to_string_lossy().as_ref(),
        )
        .await?;
        assert!(result.changed);
        let (_, aliases) = csv_read_inputs_from_path(InputType::XtreamBatch, &csv_path).await?;
        assert_eq!(aliases.len(), 1);
        assert!(!aliases[0].enabled);
        assert_eq!(aliases[0].account_disabled_reason, Some(shared::model::AccountDisableReason::Manual));
        // The placeholder itself stays in the file; only the reason decision resolves it.
        let patched = tokio::fs::read_to_string(&csv_path).await?;
        assert!(
            patched.contains("${env:TULIPROX_TEST_CSV_ENABLED_9Z}") || patched.contains(";0;"),
            "patched: {patched}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn batch_auto_disable_keeps_manual_reason_for_padded_env_disabled_row(
    ) -> Result<(), Box<dyn std::error::Error>> {
        std::env::set_var("TULIPROX_TEST_CSV_ENABLED_PADDED_9Z", " 0 ");
        let dir = tempfile::tempdir()?;
        let csv_path = dir.path().join("aliases.csv");
        let backup_dir = dir.path().join("backups");
        let raw = "#name;username;password;url;enabled;exp_date;account_disabled_reason\n\
acct-env;user;pass;http://p.example:8080;${env:TULIPROX_TEST_CSV_ENABLED_PADDED_9Z};2020-01-01 00:00:00;manual\n";
        tokio::fs::write(&csv_path, raw).await?;
        let update = BatchAccountStateUpdate {
            identity: ProviderAccountIdentity::new("provider/acct-env", None, None),
            account_name: "acct-env".into(),
            username: None,
            password: None,
            url: None,
            exp_date: Some(2_000_000_000),
            disable: true,
        };
        let result = csv_patch_batch_update_account_states(
            InputType::XtreamBatch,
            &csv_path,
            std::slice::from_ref(&update),
            backup_dir.to_string_lossy().as_ref(),
        )
        .await?;
        assert!(result.changed);
        let (_, aliases) = csv_read_inputs_from_path(InputType::XtreamBatch, &csv_path).await?;
        assert_eq!(aliases.len(), 1);
        assert!(!aliases[0].enabled);
        assert_eq!(aliases[0].account_disabled_reason, Some(shared::model::AccountDisableReason::Manual));
        Ok(())
    }

    #[tokio::test]
    async fn csv_exp_date_renewal_keeps_manually_disabled_alias() -> Result<(), Box<dyn std::error::Error>> {
        use shared::model::AccountDisableReason;
        let dir = tempfile::tempdir()?;
        let csv_path = dir.path().join("aliases.csv");
        let backup_dir = dir.path().join("backups");
        let raw = "#name;username;password;url;enabled;exp_date;account_disabled_reason\n\
acct;user;pass;http://p.example:8080;0;2020-01-01 00:00:00;manual\n\
auto-acct;user2;pass2;http://p.example:8080;0;2020-01-01 00:00:00;\n";
        tokio::fs::write(&csv_path, raw).await?;
        super::csv_patch_batch_update_exp_date(
            InputType::XtreamBatch,
            &csv_path,
            &Arc::from("acct"),
            "user",
            "pass",
            2_000_000_000,
            backup_dir.to_string_lossy().as_ref(),
        )
        .await?;
        super::csv_patch_batch_update_exp_date(
            InputType::XtreamBatch,
            &csv_path,
            &Arc::from("auto-acct"),
            "user2",
            "pass2",
            2_000_000_000,
            backup_dir.to_string_lossy().as_ref(),
        )
        .await?;
        let (_, aliases) = csv_read_inputs_from_path(InputType::XtreamBatch, &csv_path).await?;
        assert_eq!(aliases.len(), 2);
        assert!(!aliases[0].enabled);
        assert_eq!(aliases[0].account_disabled_reason, Some(AccountDisableReason::Manual));
        assert_eq!(aliases[0].exp_date, Some(2_000_000_000));
        assert!(aliases[1].enabled);
        assert_eq!(aliases[1].account_disabled_reason, None);
        assert_eq!(aliases[1].exp_date, Some(2_000_000_000));
        Ok(())
    }

    const M3U_BATCH: &str = r"
#url;name;max_connections;priority
http://hd.providerline.com:8080/get.php?username=user1&password=user1&type=m3u_plus;input_1
http://hd.providerline.com/get.php?username=user2&password=user2&type=m3u_plus;input_2;1;2
http://hd.providerline.com/get.php?username=user3&password=user3&type=m3u_plus;input_3;1;2
http://hd.providerline.com/get.php?username=user4&password=user4&type=m3u_plus;input_4
";

    const XTREAM_BATCH: &str = r"
#name;username;password;url;max_connections;exp_date
input_1;de566567;de2345f43g5;http://provider_1.tv:80;1;2028-11-23 13:12:34
input_2;de566567;de2345f43g5;http://provider_2.tv:8080;1;2028-12-23 13:12:34
";

    #[test]
    fn stalker_batch_keeps_portal_path() -> Result<(), std::io::Error> {
        let input = "http://portal.example/c/;1;0;portal;;;1\n";
        let aliases = csv_read_inputs_from_reader(InputType::StalkerBatch, Cursor::new(input))?;

        assert_eq!(aliases[0].url, "http://portal.example/c/");
        Ok(())
    }

    #[test]
    fn stalker_batch_reads_optional_alias_fields_by_header() -> Result<(), std::io::Error> {
        let input = "#endpoint_preference;url;mac_address;auth_mode;name;mag_preset\n\
portal;http://portal.example/c/;00:1A:79:12:34:56;mac_plus_credentials;primary;mag254_strict\n\
;http://backup.example/c/;;;backup;\n";
        let aliases = csv_read_inputs_from_reader(InputType::StalkerBatch, Cursor::new(input))?;

        let stalker = aliases
            .first()
            .ok_or_else(|| std::io::Error::other("missing primary Stalker alias"))?
            .stalker
            .as_ref()
            .ok_or_else(|| std::io::Error::other("missing Stalker alias configuration"))?;
        assert_eq!(stalker.auth_mode, StalkerAuthMode::MacPlusCredentials);
        assert_eq!(stalker.mag_preset, StalkerMagPreset::Mag254Strict);
        assert_eq!(stalker.endpoint_preference, StalkerEndpointPreference::Portal);
        assert_eq!(stalker.device.as_ref().and_then(|device| device.mac_address.as_deref()), Some("00:1A:79:12:34:56"));
        assert!(aliases.get(1).ok_or_else(|| std::io::Error::other("missing backup Stalker alias"))?.stalker.is_none());
        Ok(())
    }

    #[test]
    fn stalker_batch_skips_alias_with_invalid_enum() -> Result<(), std::io::Error> {
        let input = "#url;auth_mode\nhttp://portal.example/c/;invalid\n";
        let aliases = csv_read_inputs_from_reader(InputType::StalkerBatch, Cursor::new(input))?;

        assert_eq!(aliases, [] as [shared::model::ConfigInputAliasDto; 0]);
        Ok(())
    }

    #[tokio::test]
    async fn stalker_batch_write_preserves_alias_fields() -> Result<(), std::io::Error> {
        let input = "#name;url;mac_address;auth_mode;mag_preset;endpoint_preference\n\
primary;http://portal.example/c/;00:1A:79:12:34:56;mac_only;mag254_strict;portal\n";
        let aliases = csv_read_inputs_from_reader(InputType::StalkerBatch, Cursor::new(input))?;
        let path = temp_csv_path("stalker-round-trip");

        csv_write_input_to_path(&path, &aliases).await?;
        let (_, written_aliases) = csv_read_inputs_from_path(InputType::StalkerBatch, &path).await?;
        let _ = std::fs::remove_file(path);

        let stalker = written_aliases
            .first()
            .ok_or_else(|| std::io::Error::other("missing persisted Stalker alias"))?
            .stalker
            .as_ref()
            .ok_or_else(|| std::io::Error::other("missing persisted Stalker alias configuration"))?;
        assert_eq!(stalker.auth_mode, StalkerAuthMode::MacOnly);
        assert_eq!(stalker.mag_preset, StalkerMagPreset::Mag254Strict);
        assert_eq!(stalker.endpoint_preference, StalkerEndpointPreference::Portal);
        assert_eq!(stalker.device.as_ref().and_then(|device| device.mac_address.as_deref()), Some("00:1A:79:12:34:56"));
        Ok(())
    }

    #[test]
    fn test_read_inputs_xtream_as_m3u() {
        let reader = file_reader(Cursor::new(XTREAM_BATCH));
        let result = csv_read_inputs_from_reader(InputType::M3uBatch, reader);
        assert!(result.is_ok());
        let aliases = result.unwrap();
        assert_ne!(aliases, [] as [shared::model::ConfigInputAliasDto; 0]);
        for config in aliases {
            assert!(config.url.contains("username"));
        }
    }

    #[test]
    fn test_read_inputs_m3u_as_m3u() {
        let reader = file_reader(Cursor::new(M3U_BATCH));
        let result = csv_read_inputs_from_reader(InputType::M3uBatch, reader);
        assert!(result.is_ok());
        let aliases = result.unwrap();
        assert_ne!(aliases, [] as [shared::model::ConfigInputAliasDto; 0]);
        for config in aliases {
            assert!(config.url.contains("username"));
        }
    }

    #[test]
    fn test_read_inputs_xtream_as_xtream() {
        let reader = file_reader(Cursor::new(XTREAM_BATCH));
        let result = csv_read_inputs_from_reader(InputType::XtreamBatch, reader);
        assert!(result.is_ok());
        let aliases = result.unwrap();
        assert_ne!(aliases, [] as [shared::model::ConfigInputAliasDto; 0]);
        for config in aliases {
            assert!(!config.url.contains("username"));
        }
    }

    #[test]
    fn test_read_inputs_m3u_as_xtream() {
        let reader = file_reader(Cursor::new(M3U_BATCH));
        let result = csv_read_inputs_from_reader(InputType::XtreamBatch, reader);
        assert!(result.is_ok());
        let aliases = result.unwrap();
        assert_ne!(aliases, [] as [shared::model::ConfigInputAliasDto; 0]);
        for config in aliases {
            assert!(!config.url.contains("username"));
        }
    }

    #[test]
    fn test_read_inputs_xtream_as_stalker_batch() {
        let reader = file_reader(Cursor::new(XTREAM_BATCH));
        let aliases = csv_read_inputs_from_reader(InputType::StalkerBatch, reader).expect("stalker batch aliases");
        assert_eq!(aliases.len(), 2);
        // Aliases must NOT materialize a stalker block of their own — they
        // inherit the parent input's stalker configuration in `as_input`.
        assert!(aliases.iter().all(|alias| alias.stalker.is_none()));
        assert!(aliases.iter().all(|alias| !alias.url.contains("username")));
    }

    fn temp_csv_path(test_name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "tuliprox-{test_name}-{}-{}.csv",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("system time").as_nanos()
        ))
    }

    #[tokio::test]
    async fn csv_sort_by_exp_date_newest_first_keeps_existing_rows() {
        let path = temp_csv_path("csv-sort-newest-first");
        std::fs::write(
            &path,
            "#name;username;password;url;max_connections;exp_date\n\
old;old-user;old-pass;http://old.example;1;2026-01-01 00:00:00\n\
new;new-user;new-pass;http://new.example;1;2027-01-01 00:00:00\n\
missing;missing-user;missing-pass;http://missing.example;1;\n",
        )
        .expect("write csv fixture");

        let backup_dir = tempfile::tempdir().expect("backup dir");
        let backup_dir_str = backup_dir.path().to_string_lossy();
        let sort = || {
            csv_patch_batch_sort_by_exp_date(
                InputType::XtreamBatch,
                &path,
                AliasExpDateSortOrder::NewestFirst,
                backup_dir_str.as_ref(),
            )
        };
        assert!(sort().await.expect("sort succeeds"));
        assert_eq!(std::fs::read_dir(backup_dir.path()).expect("backups").count(), 1);
        // A sorted file is neither rewritten nor backed up again.
        assert!(!sort().await.expect("noop sort succeeds"));
        assert_eq!(std::fs::read_dir(backup_dir.path()).expect("backups").count(), 1);
        let (_, aliases) = csv_read_inputs_from_path(InputType::XtreamBatch, &path).await.expect("read sorted csv");
        assert_eq!(aliases.len(), 3);
        assert_eq!(aliases[0].name.as_ref(), "new");
        assert_eq!(aliases[1].name.as_ref(), "old");
        assert_eq!(aliases[2].name.as_ref(), "missing");
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn batch_expiry_update_returns_stable_account_key() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let csv_path = dir.path().join("aliases.csv");
        let backup_dir = dir.path().join("backups");
        tokio::fs::write(&csv_path, XTREAM_BATCH).await?;
        let update = BatchAccountStateUpdate {
            identity: ProviderAccountIdentity::new("provider/input_1", None, None),
            account_name: "input_1".into(),
            username: None,
            password: None,
            url: None,
            exp_date: Some(2_000_000_000),
            disable: true,
        };

        let CsvAccountPatchResult { changed, matched: updated } = csv_patch_batch_update_account_states(
            InputType::XtreamBatch,
            &csv_path,
            &[update],
            backup_dir.to_string_lossy().as_ref(),
        )
        .await?;

        assert!(changed);
        assert_eq!(updated, vec![ProviderAccountIdentity::new("provider/input_1", None, None)]);
        let (_, aliases) = csv_read_inputs_from_path(InputType::XtreamBatch, &csv_path).await?;
        assert!(!aliases[0].enabled);
        Ok(())
    }

    #[tokio::test]
    async fn banned_promoted_root_matches_credentials_without_overwriting_expiry(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("aliases.csv");
        let original = "#name;username;password;url;enabled;exp_date;custom\n#keep this comment\nrow-name;user;pass;http://provider;1;2000000000;keep\n";
        tokio::fs::write(&path, original).await?;
        let updates = [super::BatchAccountStateUpdate {
            identity: ProviderAccountIdentity::new("key", None, None),
            url: Some("http://provider".to_string()),
            account_name: "input-name".into(),
            username: Some("user".to_string()),
            password: Some("pass".to_string()),
            exp_date: None,
            disable: true,
        }];
        let result = super::csv_patch_batch_update_account_states(
            InputType::XtreamBatch,
            &path,
            &updates,
            dir.path().join("backups").to_string_lossy().as_ref(),
        )
        .await?;
        let content = tokio::fs::read(&path).await?;
        assert!(result.changed);
        assert_eq!(result.matched, vec![ProviderAccountIdentity::new("key", None, None)]);
        assert_eq!(String::from_utf8(content)?, original.replace(";1;2000000000;", ";0;2000000000;"));
        Ok(())
    }

    #[tokio::test]
    async fn csv_renewal_prefers_name_and_falls_back_to_credentials() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("aliases.csv");
        let original = "#name;username;password;url;enabled;max_connections;exp_date\n\
target;user;pass;http://provider;0;2;\n\
direct;user;pass;http://other;0;2;\n\
url;other;other;http://third/get.php?username=user&password=pass;0;2;\n";
        for requested_name in ["target", "missing"] {
            tokio::fs::write(&path, original).await?;
            super::csv_patch_batch_update_exp_date(
                InputType::XtreamBatch,
                &path,
                &Arc::from(requested_name),
                "user",
                "pass",
                2_000_000_000,
                dir.path().join("backups").to_string_lossy().as_ref(),
            )
            .await?;
            let (_, aliases) = csv_read_inputs_from_path(InputType::XtreamBatch, &path).await?;
            assert_eq!(aliases.len(), 3);
            for alias in aliases {
                let renewed = requested_name == "missing" || alias.name.as_ref() == "target";
                assert_eq!(alias.enabled, renewed);
                assert_eq!(alias.exp_date, renewed.then_some(2_000_000_000));
                assert_eq!(alias.max_connections, if renewed { 1 } else { 2 });
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn credentials_update_keeps_parked_row_with_old_credentials() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let csv_path = dir.path().join("aliases.csv");
        let backup_dir = dir.path().join("backups");
        let raw = "#name;username;password;url;enabled;max_connections;exp_date\n\
root;old-user;old-pass;http://p.example:8080;1;1;2020-01-01 00:00:00\n\
root-parked;old-user;old-pass;http://p.example:8080;1;1;2028-01-01 00:00:00\n";
        tokio::fs::write(&csv_path, raw).await?;
        let (_, before) = csv_read_inputs_from_path(InputType::XtreamBatch, &csv_path).await?;
        let parked_exp_date = before
            .iter()
            .find(|alias| alias.name.as_ref() == "root-parked")
            .expect("parked row before update")
            .exp_date;
        super::csv_patch_batch_update_credentials(
            InputType::XtreamBatch,
            &csv_path,
            &Arc::from("root"),
            "old-user",
            "old-pass",
            "new-user",
            "new-pass",
            Some(2_000_000_000),
            backup_dir.to_string_lossy().as_ref(),
        )
        .await?;
        let (_, aliases) = csv_read_inputs_from_path(InputType::XtreamBatch, &csv_path).await?;
        assert_eq!(aliases.len(), 2);
        let root = aliases.iter().find(|alias| alias.name.as_ref() == "root").expect("root row");
        assert_eq!(root.username.as_deref(), Some("new-user"));
        assert_eq!(root.password.as_deref(), Some("new-pass"));
        assert_eq!(root.exp_date, Some(2_000_000_000));
        let parked = aliases.iter().find(|alias| alias.name.as_ref() == "root-parked").expect("parked row");
        assert_eq!(parked.username.as_deref(), Some("old-user"));
        assert_eq!(parked.password.as_deref(), Some("old-pass"));
        assert_eq!(parked.exp_date, parked_exp_date);
        Ok(())
    }

    #[tokio::test]
    async fn credentials_update_falls_back_to_old_credentials_without_name_row(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let csv_path = dir.path().join("aliases.csv");
        let backup_dir = dir.path().join("backups");
        let raw = "#name;username;password;url;enabled;max_connections;exp_date\n\
other-name;old-user;old-pass;http://p.example:8080;1;1;2020-01-01 00:00:00\n\
another;old-user;old-pass;http://p.example:8080;1;1;2020-01-01 00:00:00\n";
        tokio::fs::write(&csv_path, raw).await?;
        super::csv_patch_batch_update_credentials(
            InputType::XtreamBatch,
            &csv_path,
            &Arc::from("missing-name"),
            "old-user",
            "old-pass",
            "new-user",
            "new-pass",
            Some(2_000_000_000),
            backup_dir.to_string_lossy().as_ref(),
        )
        .await?;
        let (_, aliases) = csv_read_inputs_from_path(InputType::XtreamBatch, &csv_path).await?;
        assert_eq!(aliases.len(), 2);
        let updated = aliases.iter().find(|alias| alias.name.as_ref() == "other-name").expect("updated row");
        assert_eq!(updated.username.as_deref(), Some("new-user"));
        assert_eq!(updated.password.as_deref(), Some("new-pass"));
        assert_eq!(updated.exp_date, Some(2_000_000_000));
        let untouched = aliases.iter().find(|alias| alias.name.as_ref() == "another").expect("untouched row");
        assert_eq!(untouched.username.as_deref(), Some("old-user"));
        assert_eq!(untouched.password.as_deref(), Some("old-pass"));
        Ok(())
    }

    #[tokio::test]
    async fn credentials_update_picks_the_row_of_the_account_not_of_its_name() -> Result<(), Box<dyn std::error::Error>>
    {
        type Row = (&'static str, &'static str, &'static str, &'static str);
        // Each case: rows as name, enabled, user, password; the index of the one row that changes.
        let cases: [([Row; 2], usize); 6] = [
            ([("iptv", "1", "dead", "dead"), ("slot-2", "1", "old-user", "old-pass")], 1),
            ([("slot-1", "1", "old-user", "old-pass"), ("slot-2", "1", "new-user", "new-pass")], 1),
            ([("slot-1", "1", "old-user", "old-pass"), ("iptv", "1", "old-user", "old-pass")], 1),
            ([("slot-1", "1", "other", "other"), ("iptv", "1", "edited", "edited")], 1),
            ([("slot-1", "0", "old-user", "old-pass"), ("slot-2", "1", "old-user", "old-pass")], 1),
            ([("slot-1", "1", "other", "other"), ("slot-2", "0", "old-user", "old-pass")], 1),
        ];
        for (rows, changed) in cases {
            let dir = tempfile::tempdir()?;
            let csv_path = dir.path().join("aliases.csv");
            let mut raw = String::from("#name;username;password;url;enabled;max_connections;exp_date\n");
            for (name, enabled, user, password) in rows {
                raw.extend([
                    name,
                    ";",
                    user,
                    ";",
                    password,
                    ";http://p.example:8080;",
                    enabled,
                    ";1;2020-01-01 00:00:00\n",
                ]);
            }
            tokio::fs::write(&csv_path, raw).await?;
            super::csv_patch_batch_update_credentials(
                InputType::XtreamBatch,
                &csv_path,
                &Arc::from("iptv"),
                "old-user",
                "old-pass",
                "new-user",
                "new-pass",
                Some(2_000_000_000),
                dir.path().join("backups").to_string_lossy().as_ref(),
            )
            .await?;
            let (_, aliases) = csv_read_inputs_from_path(InputType::XtreamBatch, &csv_path).await?;
            assert_eq!(aliases.len(), rows.len());
            for (index, (name, _, user, password)) in rows.iter().enumerate() {
                let alias = aliases.iter().find(|alias| alias.name.as_ref() == *name).expect("row");
                let (user, password) = if index == changed { ("new-user", "new-pass") } else { (*user, *password) };
                assert_eq!(alias.username.as_deref(), Some(user), "rows={rows:?} row={name}");
                assert_eq!(alias.password.as_deref(), Some(password), "rows={rows:?} row={name}");
                assert_eq!(alias.exp_date == Some(2_000_000_000), index == changed, "rows={rows:?} row={name}");
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn named_account_with_renewed_credentials_ignores_old_ban() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("aliases.csv");
        let original = "#name;username;password;url;enabled;exp_date\naccount;user;renewed;http://provider;1;\n";
        tokio::fs::write(&path, original).await?;
        let update = super::BatchAccountStateUpdate {
            identity: ProviderAccountIdentity::new("old", None, None),
            account_name: Arc::from("account"),
            username: Some("user".to_string()),
            password: Some("pass".to_string()),
            url: Some("http://provider".to_string()),
            exp_date: None,
            disable: true,
        };
        let receipt = super::csv_patch_batch_update_account_states(
            InputType::XtreamBatch,
            &path,
            &[update],
            dir.path().join("backups").to_string_lossy().as_ref(),
        )
        .await?;
        assert!(!receipt.changed);
        assert_eq!(receipt.matched.len(), 0);
        assert_eq!(tokio::fs::read_to_string(&path).await?, original);
        Ok(())
    }

    #[tokio::test]
    async fn batch_expiry_update_preserves_raw_csv_fields() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let csv_path = dir.path().join("aliases.csv");
        let backup_dir = dir.path().join("backups");
        let raw = "# retained comment\n\
#name;username;password;url;enabled;max_connections;priority;exp_date;custom\n\
input_1;${env:PATH};${env:XTREAM_PASSWORD};http://provider.tv;1;1;0;2028-11-23 13:12:34;keep-me;trailing-a;trailing-b\n";
        tokio::fs::write(&csv_path, raw).await?;
        let update = BatchAccountStateUpdate {
            identity: ProviderAccountIdentity::new("provider/input_1", None, None),
            account_name: "input_1".into(),
            username: None,
            password: None,
            url: None,
            exp_date: Some(2_000_000_000),
            disable: true,
        };

        csv_patch_batch_update_account_states(
            InputType::XtreamBatch,
            &csv_path,
            &[update],
            backup_dir.to_string_lossy().as_ref(),
        )
        .await?;

        let written = tokio::fs::read_to_string(csv_path).await?;
        assert!(written.contains("# retained comment"));
        assert!(written.contains("${env:PATH};${env:XTREAM_PASSWORD}"));
        assert!(written.contains(";keep-me;trailing-a;trailing-b"));
        Ok(())
    }

    #[tokio::test]
    async fn batch_expiry_header_extension_preserves_trailing_fields() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let csv_path = dir.path().join("aliases.csv");
        let backup_dir = dir.path().join("backups");
        let raw = "#name;username;password;url;max_connections;priority;custom\n\
input_1;user;password;http://provider.tv;1;0;keep-me;old-enabled;old-expiry;trailing\n";
        tokio::fs::write(&csv_path, raw).await?;
        let update = BatchAccountStateUpdate {
            identity: ProviderAccountIdentity::new("provider/input_1", None, None),
            account_name: "input_1".into(),
            username: None,
            password: None,
            url: None,
            exp_date: Some(2_000_000_000),
            disable: true,
        };

        csv_patch_batch_update_account_states(
            InputType::XtreamBatch,
            &csv_path,
            &[update],
            backup_dir.to_string_lossy().as_ref(),
        )
        .await?;

        let written = tokio::fs::read_to_string(csv_path).await?;
        assert!(written.contains(";trailing"));
        Ok(())
    }

    #[tokio::test]
    async fn unmatched_batch_expiry_update_creates_no_backup() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let csv_path = dir.path().join("aliases.csv");
        let backup_dir = dir.path().join("backups");
        tokio::fs::write(&csv_path, XTREAM_BATCH).await?;
        let update = BatchAccountStateUpdate {
            identity: ProviderAccountIdentity::new("provider/missing", None, None),
            account_name: "missing".into(),
            username: None,
            password: None,
            url: None,
            exp_date: Some(2_000_000_000),
            disable: true,
        };

        let CsvAccountPatchResult { changed, matched: updated } = csv_patch_batch_update_account_states(
            InputType::XtreamBatch,
            &csv_path,
            &[update],
            backup_dir.to_string_lossy().as_ref(),
        )
        .await?;

        assert!(!changed);
        assert_eq!(updated.len(), 0);
        assert!(!backup_dir.exists());
        Ok(())
    }

    #[tokio::test]
    async fn alias_backups_do_not_overwrite_each_other() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let csv_path = dir.path().join("aliases.csv");
        let backup_dir = dir.path().join("backups");
        tokio::fs::write(&csv_path, XTREAM_BATCH).await?;

        let backup_dir_str = backup_dir.to_string_lossy();
        let backups = (0..16).map(|_| csv_backup_file(&csv_path, backup_dir_str.as_ref()));
        futures::future::try_join_all(backups).await?;

        let mut entries = tokio::fs::read_dir(&backup_dir).await?;
        let mut count = 0;
        while entries.next_entry().await?.is_some() {
            count += 1;
        }
        assert_eq!(count, 16);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn alias_backup_preserves_posix_acl() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let csv_path = dir.path().join("aliases.csv");
        let backup_dir = dir.path().join("backups");
        tokio::fs::write(&csv_path, XTREAM_BATCH).await?;
        let status = std::process::Command::new("setfacl")
            .args(["-m", "u:12345:r", csv_path.to_string_lossy().as_ref()])
            .status();
        let Ok(status) = status else { return Ok(()) };
        if !status.success() {
            return Ok(());
        }
        let before =
            std::process::Command::new("getfacl").args(["-cp", csv_path.to_string_lossy().as_ref()]).output()?;

        csv_backup_file(&csv_path, backup_dir.to_string_lossy().as_ref()).await?;

        let backup_path =
            tokio::fs::read_dir(&backup_dir).await?.next_entry().await?.ok_or("alias backup is missing")?.path();
        let after =
            std::process::Command::new("getfacl").args(["-cp", backup_path.to_string_lossy().as_ref()]).output()?;
        assert_eq!(after.stdout, before.stdout);
        Ok(())
    }

    #[test]
    fn alias_csv_temp_paths_are_unique_and_stay_next_to_destination() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let csv_path = dir.path().join("aliases.csv");
        let first = csv_temp_path(&csv_path)?;
        let second = csv_temp_path(&csv_path)?;

        assert_eq!(first.parent(), csv_path.parent());
        assert_eq!(second.parent(), csv_path.parent());
        assert_ne!(first, second);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn alias_csv_rewrite_preserves_file_mode() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let csv_path = dir.path().join("aliases.csv");
        tokio::fs::write(&csv_path, XTREAM_BATCH).await?;
        tokio::fs::set_permissions(&csv_path, std::fs::Permissions::from_mode(0o640)).await?;

        csv_write_input_to_path(&csv_path, &[]).await?;

        assert_eq!(tokio::fs::metadata(csv_path).await?.permissions().mode() & 0o777, 0o640);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn acl_size_race_reprobes_and_retries() -> Result<(), Box<dyn std::error::Error>> {
        let mut calls = 0;
        let acl = read_acl_value(|_, _| {
            calls += 1;
            match calls {
                1 => Ok(2),
                2 => Err(std::io::Error::from_raw_os_error(libc::ERANGE)),
                3 | 4 => Ok(4),
                _ => Err(std::io::Error::other("unexpected ACL read")),
            }
        })?;

        assert_eq!(calls, 4);
        assert_eq!(acl.len(), 4);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn alias_csv_rewrite_preserves_posix_acl() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let csv_path = dir.path().join("aliases.csv");
        tokio::fs::write(&csv_path, XTREAM_BATCH).await?;
        let status = std::process::Command::new("setfacl")
            .args(["-m", "u:12345:r", csv_path.to_string_lossy().as_ref()])
            .status();
        let Ok(status) = status else { return Ok(()) };
        if !status.success() {
            return Ok(());
        }
        let before =
            std::process::Command::new("getfacl").args(["-cp", csv_path.to_string_lossy().as_ref()]).output()?;

        csv_write_input_to_path(&csv_path, &[]).await?;

        let after =
            std::process::Command::new("getfacl").args(["-cp", csv_path.to_string_lossy().as_ref()]).output()?;
        assert_eq!(after.stdout, before.stdout);
        Ok(())
    }
}
