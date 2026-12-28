use super::setup_helpers::PageLocation;
use shared::{
    model::{
        ApiProxyConfigDto, ApiProxyServerInfoDto, AppConfigDto, ConfigInputDto, ConfigSourceDto, ConfigTargetDto,
        EpgConfigDto, EpgSourceDto, InputType, M3uTargetOutputDto, ProxyUserCredentialsDto, ScheduleConfigDto,
        ScheduleTaskType, SourcesConfigDto, StalkerDeviceProfileDto, StalkerInputConfigDto, TargetOutputDto,
        TargetUserDto, XtreamTargetOutputDto,
    },
    utils::{percent_encode_unreserved, Internable},
};

/// Fixed input name for a source created by the Easy form. The form never asks for a name.
pub const DEFAULT_EASY_INPUT_NAME: &str = "provider";
/// Fixed target name for a source created by the Easy form. An Xtream output refuses the name "default".
pub const DEFAULT_EASY_TARGET_NAME: &str = "provider";
/// Default name of the one player user of the Easy form.
pub const DEFAULT_PLAYER_USERNAME: &str = "player";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EasySourceKind {
    #[default]
    Xtream,
    M3u,
    Stalker,
}

impl EasySourceKind {
    pub const fn input_type(self) -> InputType {
        match self {
            Self::Xtream => InputType::Xtream,
            Self::M3u => InputType::M3u,
            Self::Stalker => InputType::Stalker,
        }
    }

    pub fn from_input_type(input_type: InputType) -> Option<Self> {
        match input_type {
            InputType::Xtream => Some(Self::Xtream),
            InputType::M3u => Some(Self::M3u),
            InputType::Stalker => Some(Self::Stalker),
            _ => None,
        }
    }
}

/// The short source form. It is read from and written to the first input DTO,
/// so no second copy of the configuration exists.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EasySourceForm {
    pub kind: EasySourceKind,
    pub url: String,
    pub username: String,
    pub password: String,
    pub mac_address: String,
    pub epg_url: String,
}

/// Source fields the current kind does not use.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct KeptSourceFields {
    username: Option<String>,
    password: Option<String>,
    stalker: Option<StalkerInputConfigDto>,
}

fn mac_address(stalker: Option<&StalkerInputConfigDto>) -> String {
    stalker
        .and_then(|stalker| stalker.device.as_ref())
        .and_then(|device| device.mac_address.clone())
        .unwrap_or_default()
}

impl EasySourceForm {
    pub fn from_input(input: &ConfigInputDto) -> Option<Self> {
        let kind = EasySourceKind::from_input_type(input.input_type)?;
        Some(Self {
            kind,
            url: input.url.clone(),
            username: input.username.clone().unwrap_or_default(),
            password: input.password.clone().unwrap_or_default(),
            mac_address: mac_address(input.stalker.as_ref()),
            epg_url: own_epg_url(input),
        })
    }

    pub fn from_sources(sources: &SourcesConfigDto) -> Self {
        sources.inputs.first().and_then(Self::from_input).unwrap_or_default()
    }

    /// Whether the form can be sent to the test endpoint and saved.
    pub fn is_valid(&self) -> bool {
        if !is_valid_address(&self.url) {
            return false;
        }
        if !self.epg_url.trim().is_empty() && !is_valid_address(&self.epg_url) {
            return false;
        }
        match self.kind {
            EasySourceKind::Xtream => !self.username.trim().is_empty() && !self.password.is_empty(),
            EasySourceKind::M3u => true,
            EasySourceKind::Stalker => is_valid_mac_address(&self.mac_address),
        }
    }

    /// Writes only the fields the form shows into `input`; everything else of the DTO stays.
    pub fn apply_to_input(&self, input: &mut ConfigInputDto) {
        if input.name.trim().is_empty() {
            input.name = DEFAULT_EASY_INPUT_NAME.intern();
        }
        input.input_type = self.kind.input_type();
        input.url = self.url.trim().to_string();
        match self.kind {
            EasySourceKind::Xtream => {
                input.username = non_empty_trimmed(&self.username);
                input.password = (!self.password.is_empty()).then(|| self.password.clone());
                input.stalker = None;
            }
            // The form does not show a login for a playlist; one entered in Expert mode stays.
            EasySourceKind::M3u => input.stalker = None,
            EasySourceKind::Stalker => {
                input.username = non_empty_trimmed(&self.username);
                input.password = (!self.password.is_empty()).then(|| self.password.clone());
                let stalker = input.stalker.get_or_insert_with(StalkerInputConfigDto::default);
                let device = stalker.device.get_or_insert_with(StalkerDeviceProfileDto::default);
                device.mac_address = non_empty_trimmed(&self.mac_address);
            }
        }
        apply_epg_url(input, &self.epg_url);
    }

    /// Changes the kind of the first input. What the new kind does not use goes to `kept` and comes back with a kind
    /// that uses it, so a look at another kind loses nothing.
    pub fn switch_kind(sources: &mut SourcesConfigDto, kind: EasySourceKind, kept: &mut KeptSourceFields) {
        let mut form = Self::from_sources(sources);
        if form.kind == kind {
            return;
        }
        if let Some(input) = sources.inputs.first_mut() {
            kept.username = input.username.take().or(kept.username.take());
            kept.password = input.password.take().or(kept.password.take());
            kept.stalker = input.stalker.take().or(kept.stalker.take());
            if kind == EasySourceKind::Stalker {
                input.stalker.clone_from(&kept.stalker);
            }
        }
        form.kind = kind;
        form.username = kept.username.clone().unwrap_or_default();
        form.password = kept.password.clone().unwrap_or_default();
        form.mac_address = mac_address(kept.stalker.as_ref());
        form.write_to_sources(sources);
    }

    /// The input the test endpoint receives: the stored first input with the form applied,
    /// or a new input when none exists yet.
    pub fn input_for_sources(&self, sources: &SourcesConfigDto) -> ConfigInputDto {
        let mut input =
            sources.inputs.first().cloned().unwrap_or_else(|| ConfigInputDto::new_with_type(self.kind.input_type()));
        self.apply_to_input(&mut input);
        input
    }

    /// Writes the form into the sources DTO, creating the one input, source and target when missing.
    pub fn write_to_sources(&self, sources: &mut SourcesConfigDto) {
        if sources.inputs.is_empty() {
            sources.inputs.push(ConfigInputDto::new_with_type(self.kind.input_type()));
        }
        let Some(input) = sources.inputs.first_mut() else {
            return;
        };
        self.apply_to_input(input);
        let input_name = input.name.clone();

        if sources.sources.is_empty() {
            sources.sources.push(ConfigSourceDto { inputs: vec![input_name], targets: vec![default_easy_target()] });
            return;
        }
        let source = &mut sources.sources[0];
        if !source.inputs.contains(&input_name) {
            source.inputs = vec![input_name];
        }
        if source.targets.is_empty() {
            source.targets.push(default_easy_target());
        }
    }
}

/// The name of the one target the player user belongs to.
pub fn easy_target_name(sources: &SourcesConfigDto) -> &str {
    sources
        .sources
        .iter()
        .flat_map(|source| &source.targets)
        .map(|target| target.name.as_str())
        .find(|name| !name.trim().is_empty())
        .unwrap_or(DEFAULT_EASY_TARGET_NAME)
}

/// The target the source editor creates by default, as one target with an Xtream and an M3U output.
pub fn default_easy_target() -> ConfigTargetDto {
    ConfigTargetDto {
        name: DEFAULT_EASY_TARGET_NAME.to_string(),
        output: vec![
            TargetOutputDto::Xtream(XtreamTargetOutputDto::default()),
            TargetOutputDto::M3u(M3uTargetOutputDto::default()),
        ],
        ..ConfigTargetDto::default()
    }
}

fn own_epg_source_count(input: &ConfigInputDto) -> usize {
    input
        .epg
        .as_ref()
        .and_then(|epg| epg.sources.as_ref())
        .map_or(0, |sources| sources.iter().filter(|source| source.source.is_none()).count())
}

fn own_epg_url(input: &ConfigInputDto) -> String {
    let Some(epg) = input.epg.as_ref() else {
        return String::new();
    };
    epg.sources
        .as_ref()
        .and_then(|sources| sources.iter().find(|source| source.source.is_none() && !source.url.trim().is_empty()))
        .map_or_else(String::new, |source| source.url.clone())
}

fn apply_epg_url(input: &mut ConfigInputDto, epg_url: &str) {
    let epg_url = epg_url.trim();
    if epg_url.is_empty() {
        if let Some(epg) = input.epg.as_mut() {
            if let Some(sources) = epg.sources.as_mut() {
                sources.retain(|source| source.source.is_some());
            }
            if epg.sources.as_ref().is_some_and(Vec::is_empty) && epg.smart_match.is_none() {
                input.epg = None;
            }
        }
        return;
    }
    let epg = input.epg.get_or_insert_with(|| EpgConfigDto { sources: Some(Vec::new()), ..EpgConfigDto::default() });
    let sources = epg.sources.get_or_insert_with(Vec::new);
    if let Some(existing) = sources.iter_mut().find(|source| source.source.is_none()) {
        existing.url = epg_url.to_string();
    } else {
        sources.push(EpgSourceDto { url: epg_url.to_string(), ..EpgSourceDto::default() });
    }
}

fn non_empty_trimmed(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// An http(s) address with a host. Userinfo before the host is allowed.
pub fn is_valid_address(value: &str) -> bool {
    let value = value.trim();
    if value.is_empty() || value.chars().any(char::is_whitespace) {
        return false;
    }
    let lower = value.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .filter(|_| value.len() > 7)
        .map(|_| &value[value.find("://").map_or(0, |index| index + 3)..]);
    let Some(rest) = rest else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = host.rsplit('@').next().unwrap_or_default();
    !host.is_empty()
}

/// Six hex byte pairs, with `:`, `-` or `.` separators or none.
pub fn is_valid_mac_address(value: &str) -> bool {
    let cleaned: String = value.chars().filter(|c| !matches!(c, ':' | '-' | '.')).collect();
    cleaned.len() == 12 && cleaned.chars().all(|c| c.is_ascii_hexdigit())
}

/// The time of the daily playlist update that Easy mode sets up, in server time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DailyUpdateTime {
    hour: u8,
    minute: u8,
}

impl DailyUpdateTime {
    /// A random time from 03:00 to 05:59, so that installations do not ask the providers all at once.
    pub fn random() -> Self { Self { hour: fastrand::u8(3..6), minute: fastrand::u8(0..60) } }

    pub fn label(self) -> String { format!("{:02}:{:02}", self.hour, self.minute) }

    /// Adds the update unless the configuration has a schedule already.
    pub fn add_to(self, schedules: &mut Option<Vec<ScheduleConfigDto>>) {
        if schedules.as_ref().is_none_or(Vec::is_empty) {
            *schedules = Some(vec![ScheduleConfigDto {
                schedule: format!("0 {} {} * * * *", self.minute, self.hour),
                task_type: ScheduleTaskType::PlaylistUpdate,
                ..ScheduleConfigDto::default()
            }]);
        }
    }
}

/// The server address form of the player step: protocol, host and port as text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServerAddressForm {
    pub protocol: String,
    pub host: String,
    pub port: String,
}

impl ServerAddressForm {
    /// Address parts of the page the wizard runs on, as the form prefill.
    pub fn from_location_parts(protocol: &str, host: &str, port: &str) -> Self {
        Self {
            protocol: protocol.trim().trim_end_matches(':').trim_end_matches('/').to_string(),
            host: host.trim().to_string(),
            port: port.trim().to_string(),
        }
    }

    pub fn is_valid(&self) -> bool {
        let protocol = self.protocol.trim().to_ascii_lowercase();
        let host = self.host.trim();
        let port = self.port.trim();
        (protocol == "http" || protocol == "https")
            && !host.is_empty()
            && !host.chars().any(|c| c.is_whitespace() || c == '/')
            && (port.is_empty() || port.parse::<u16>().is_ok_and(|port| port != 0))
    }
}

/// Whether a host name reaches only the computer it is used on.
pub fn is_loopback_host(host: &str) -> bool {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']').trim_end_matches('.').to_ascii_lowercase();
    host == "localhost"
        || host.ends_with(".localhost")
        || host.parse::<std::net::IpAddr>().is_ok_and(|address| address.is_loopback())
}

/// The player access form: the one player user and its assigned api proxy server entry.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EasyPlayerForm {
    pub username: String,
    pub password: String,
    pub server: ServerAddressForm,
}

impl EasyPlayerForm {
    /// The first values for a player user that does not exist yet. The address the browser uses works for sure;
    /// the one the server found out by itself can be the inner address of a container.
    pub fn new_player(password: String, page: &ServerAddressForm, current: Self) -> Self {
        let server = if page.is_valid() { page.clone() } else { current.server };
        Self { username: current.username, password, server }
    }

    /// Reads the form from the DTOs. `defaults` fills the gaps of a missing or wildcard server entry.
    pub fn from_dtos(
        api_users: &[TargetUserDto],
        api_proxy: Option<&ApiProxyConfigDto>,
        defaults: &ServerAddressForm,
    ) -> Self {
        let credential = first_credential(api_users);
        let username = credential
            .map(|credential| credential.username.trim().to_string())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| DEFAULT_PLAYER_USERNAME.to_string());
        let password = credential.map_or_else(String::new, |credential| credential.password.clone());

        let entry = api_proxy.and_then(|proxy| find_player_server(&proxy.server, api_users));
        let protocol = entry
            .map(|entry| entry.protocol.trim().to_string())
            .filter(|protocol| !protocol.is_empty())
            .unwrap_or_else(|| defaults.protocol.clone());
        let entry_host = entry.map(|entry| entry.host.trim().to_string()).filter(|host| !host.is_empty());
        let host = match entry_host.as_deref() {
            Some("0.0.0.0" | "::" | "[::]") | None => {
                if defaults.host.trim().is_empty() {
                    entry_host.unwrap_or_default()
                } else {
                    defaults.host.clone()
                }
            }
            Some(host) => host.to_string(),
        };
        let port = entry
            .and_then(|entry| entry.port.clone())
            .filter(|port| !port.trim().is_empty())
            .unwrap_or_else(|| defaults.port.clone());

        Self { username, password, server: ServerAddressForm { protocol, host, port } }
    }

    pub fn is_valid(&self) -> bool {
        !self.username.trim().is_empty() && !self.password.is_empty() && self.server.is_valid()
    }

    /// Writes only the shown fields: the first credential and the server entry it is assigned to.
    /// Everything else of both DTOs stays untouched.
    pub fn write_to(&self, target: &str, api_users: &mut Vec<TargetUserDto>, api_proxy: &mut ApiProxyConfigDto) {
        write_player_credential(&self.username, &self.password, target, api_users);
        let server_name = player_server_name(api_users);
        write_server_entry(&self.server, server_name, api_proxy);
    }

    /// Whether a player credential exists already. The form generates a password only then not.
    pub fn has_credential(api_users: &[TargetUserDto]) -> bool { first_credential(api_users).is_some() }
}

fn first_credential(api_users: &[TargetUserDto]) -> Option<&ProxyUserCredentialsDto> {
    api_users.iter().flat_map(|user| user.credentials.iter()).next()
}

fn player_server_name(api_users: &[TargetUserDto]) -> &str {
    first_credential(api_users).and_then(|credential| credential.server.as_deref()).unwrap_or("default")
}

fn find_player_server<'a>(
    servers: &'a [ApiProxyServerInfoDto],
    api_users: &[TargetUserDto],
) -> Option<&'a ApiProxyServerInfoDto> {
    let name = player_server_name(api_users);
    servers.iter().find(|server| server.name == name).or_else(|| servers.first())
}

fn write_player_credential(username: &str, password: &str, target: &str, api_users: &mut Vec<TargetUserDto>) {
    let username = username.trim();
    if api_users.is_empty() {
        api_users.push(TargetUserDto {
            target: target.to_string(),
            credentials: vec![ProxyUserCredentialsDto {
                username: username.to_string(),
                password: password.to_string(),
                ..ProxyUserCredentialsDto::default()
            }],
        });
        return;
    }
    // The form reads the first existing credential, which can belong to a later entry.
    let index = api_users.iter().position(|user| !user.credentials.is_empty()).unwrap_or_default();
    if let Some(first) = api_users.get_mut(index) {
        if first.credentials.is_empty() {
            first.credentials.push(ProxyUserCredentialsDto {
                username: username.to_string(),
                password: password.to_string(),
                ..ProxyUserCredentialsDto::default()
            });
        } else if let Some(credential) = first.credentials.first_mut() {
            credential.username = username.to_string();
            credential.password = password.to_string();
        }
        if first.target.trim().is_empty() {
            first.target = target.to_string();
        }
    }
}

fn write_server_entry(server: &ServerAddressForm, server_name: &str, api_proxy: &mut ApiProxyConfigDto) {
    let port = non_empty_trimmed(&server.port);
    if api_proxy.server.is_empty() {
        api_proxy.server.push(ApiProxyServerInfoDto {
            name: "default".to_string(),
            protocol: server.protocol.trim().to_string(),
            host: server.host.trim().to_string(),
            port,
            timezone: "UTC".to_string(),
            message: "Welcome to tuliprox".to_string(),
            path: None,
        });
        return;
    }
    let idx = api_proxy.server.iter().position(|entry| entry.name == server_name).unwrap_or(0);
    if let Some(entry) = api_proxy.server.get_mut(idx) {
        entry.protocol = server.protocol.trim().to_string();
        entry.host = server.host.trim().to_string();
        entry.port = port;
    }
}

/// Whether the entries fit the short forms: at most one plain input without aliases and with at most one own guide,
/// at most one source with at most one target, at most one player user.
pub fn easy_fits(sources: &SourcesConfigDto, api_users: &[TargetUserDto]) -> bool {
    let input_fits = sources.inputs.len() <= 1
        && sources.inputs.iter().all(|input| {
            EasySourceKind::from_input_type(input.input_type).is_some()
                && input.aliases.as_ref().is_none_or(Vec::is_empty)
                && own_epg_source_count(input) <= 1
        });
    let source_fits = sources.sources.len() <= 1 && sources.sources.iter().all(|source| source.targets.len() <= 1);
    let player_count: usize = api_users.iter().map(|user| user.credentials.len()).sum();
    input_fits && source_fits && player_count <= 1
}

/// The data a player needs after the setup, built from the saved server entry and user.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlayerData {
    pub xtream_server: String,
    pub username: String,
    pub password: String,
    pub m3u_url: String,
    pub guide_url: String,
}

/// A host as it stands in an address: an IPv6 address needs brackets.
fn url_host(host: &str) -> String {
    let host = host.trim().trim_end_matches('/');
    if host.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

/// `protocol://host[:port][/path]` from a server entry, without a trailing slash.
pub fn server_base_url(protocol: &str, host: &str, port: Option<&str>, path: Option<&str>) -> String {
    let protocol = protocol.trim().trim_end_matches(':').trim_end_matches('/').to_ascii_lowercase();
    let host = url_host(host);
    let port = port.map(str::trim).filter(|port| !port.is_empty());
    let path = path.map(normalize_web_path).filter(|path| path != "/");
    let mut url = format!("{protocol}://{host}");
    if let Some(port) = port {
        url.push(':');
        url.push_str(port);
    }
    if let Some(path) = path {
        url.push_str(&path);
    }
    url
}

pub fn player_data(server: &ApiProxyServerInfoDto, username: &str, password: &str) -> PlayerData {
    let base = server_base_url(&server.protocol, &server.host, server.port.as_deref(), server.path.as_deref());
    let user = percent_encode_unreserved(username);
    let pass = percent_encode_unreserved(password);
    PlayerData {
        xtream_server: base.clone(),
        username: username.to_string(),
        password: password.to_string(),
        m3u_url: format!("{base}/get.php?username={user}&password={pass}&type=m3u_plus"),
        guide_url: format!("{base}/xmltv.php?username={user}&password={pass}"),
    }
}

/// The player data of a saved configuration: its first server entry and first player user.
pub fn player_data_from_config(config: &AppConfigDto) -> Option<PlayerData> {
    let api_proxy = config.api_proxy.as_ref()?;
    player_data_of_first_user(&api_proxy.server, &api_proxy.user)
}

/// The login of the first player user with the server entry this user is assigned to.
pub fn player_data_of_first_user(servers: &[ApiProxyServerInfoDto], users: &[TargetUserDto]) -> Option<PlayerData> {
    let credential = first_credential(users)?;
    let server = find_player_server(servers, users)?;
    Some(player_data(server, &credential.username, &credential.password))
}

/// A web path with a leading slash and no trailing slash, except the root path itself.
pub fn normalize_web_path(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == "/" {
        return "/".to_string();
    }
    let with_leading = if trimmed.starts_with('/') { trimmed.to_string() } else { format!("/{trimmed}") };
    with_leading.trim_end_matches('/').to_string()
}

/// The port a page without an explicit port uses for its protocol.
pub fn default_port_for(protocol: &str) -> u16 {
    if protocol.trim().trim_end_matches(':').eq_ignore_ascii_case("https") {
        443
    } else {
        80
    }
}

/// Where the web UI is found once the normal server runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebAddress {
    /// The address of this page.
    Unchanged,
    /// The same server address with another path.
    Path(String),
    /// Another port, which this page cannot check.
    Port(String),
}

/// The ports compared are those the server listens on. The port of the page can differ from both, behind a port
/// mapping or a reverse proxy.
pub fn web_address_after_setup(page: &PageLocation, setup_port: u16, new_port: u16, new_path: &str) -> WebAddress {
    let new_path = normalize_web_path(new_path);
    if setup_port != new_port {
        WebAddress::Port(web_ui_url(&page.protocol, &page.host, new_port, &new_path))
    } else if new_path == normalize_web_path(&page.pathname) {
        WebAddress::Unchanged
    } else {
        WebAddress::Path(format!("{}{new_path}", page.origin))
    }
}

/// The web UI address after the setup, on the host the wizard page was reached at.
pub fn web_ui_url(protocol: &str, host: &str, port: u16, path: &str) -> String {
    let protocol = protocol.trim().trim_end_matches(':').trim_end_matches('/').to_ascii_lowercase();
    let host = url_host(host);
    let normalized = normalize_web_path(path);
    let port_part = if port == 0 || port == default_port_for(&protocol) { String::new() } else { format!(":{port}") };
    format!("{protocol}://{host}{port_part}{normalized}")
}

/// The expiry date of a tested source as `YYYY-MM-DD`; empty for an invalid timestamp.
pub fn format_expiry_date(expires_at: i64) -> String {
    chrono::DateTime::from_timestamp(expires_at, 0).map(|date| date.format("%Y-%m-%d").to_string()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::{ConfigInputAliasDto, ConfigTargetDto};
    use std::collections::HashMap;

    fn input(input_type: InputType) -> ConfigInputDto {
        ConfigInputDto {
            name: "mine".intern(),
            input_type,
            url: "http://provider.example".to_string(),
            username: Some("user".to_string()),
            password: Some("pass".to_string()),
            headers: HashMap::from([("X-Test".to_string(), "yes".to_string())]),
            priority: 7,
            enabled: false,
            ..ConfigInputDto::default()
        }
    }

    fn fitting_sources() -> SourcesConfigDto {
        SourcesConfigDto {
            inputs: vec![input(InputType::Xtream)],
            sources: vec![ConfigSourceDto {
                inputs: vec!["mine".intern()],
                targets: vec![ConfigTargetDto { name: "mine".to_string(), ..ConfigTargetDto::default() }],
            }],
            ..SourcesConfigDto::default()
        }
    }

    fn fitting_users() -> Vec<TargetUserDto> {
        vec![TargetUserDto {
            target: "mine".to_string(),
            credentials: vec![ProxyUserCredentialsDto {
                username: "player".to_string(),
                password: "secret".to_string(),
                token: Some("tok".to_string()),
                exp_date: Some(42),
                ..ProxyUserCredentialsDto::default()
            }],
        }]
    }

    #[test]
    fn easy_fits_accepts_one_plain_input_one_source_one_target_one_player() {
        assert!(easy_fits(&fitting_sources(), &fitting_users()));
        assert!(easy_fits(&SourcesConfigDto::default(), &[]));
    }

    #[test]
    fn easy_fits_rejects_a_batch_input() {
        let mut sources = fitting_sources();
        sources.inputs[0].input_type = InputType::XtreamBatch;
        assert!(!easy_fits(&sources, &fitting_users()));
    }

    #[test]
    fn easy_fits_rejects_an_input_with_aliases() {
        let mut sources = fitting_sources();
        sources.inputs[0].aliases =
            Some(vec![ConfigInputAliasDto { name: "alias".intern(), ..ConfigInputAliasDto::default() }]);
        assert!(!easy_fits(&sources, &fitting_users()));
    }

    #[test]
    fn easy_fits_rejects_two_inputs() {
        let mut sources = fitting_sources();
        sources.inputs.push(input(InputType::M3u));
        assert!(!easy_fits(&sources, &fitting_users()));
    }

    #[test]
    fn easy_fits_rejects_an_unsupported_input_type() {
        let mut sources = fitting_sources();
        sources.inputs[0].input_type = InputType::Library;
        assert!(!easy_fits(&sources, &fitting_users()));
    }

    #[test]
    fn easy_fits_rejects_two_sources() {
        let mut sources = fitting_sources();
        sources.sources.push(fitting_sources().sources[0].clone());
        assert!(!easy_fits(&sources, &fitting_users()));
    }

    #[test]
    fn easy_fits_rejects_a_source_with_two_targets() {
        let mut sources = fitting_sources();
        sources.sources[0].targets.push(ConfigTargetDto::default());
        assert!(!easy_fits(&sources, &fitting_users()));
    }

    #[test]
    fn easy_fits_rejects_two_player_users() {
        let mut users = fitting_users();
        users[0].credentials.push(ProxyUserCredentialsDto::default());
        assert!(!easy_fits(&fitting_sources(), &users));
    }

    #[test]
    fn xtream_form_round_trip_keeps_hidden_fields() {
        let mut original = input(InputType::Xtream);
        original.epg = Some(EpgConfigDto {
            sources: Some(vec![EpgSourceDto { url: "http://guide.example/x.xml".to_string(), ..Default::default() }]),
            ..EpgConfigDto::default()
        });
        let mut form = EasySourceForm::from_input(&original).expect("xtream input fits the form");
        form.url = "https://new.example".to_string();
        form.epg_url = String::new();
        let mut written = original.clone();
        form.apply_to_input(&mut written);

        assert_eq!(written.url, "https://new.example");
        assert_eq!(written.name, original.name);
        assert_eq!(written.headers, original.headers);
        assert_eq!(written.priority, 7);
        assert!(!written.enabled);
        assert_eq!(written.epg, None);
    }

    #[test]
    fn m3u_form_round_trip_keeps_hidden_fields() {
        let original = input(InputType::M3u);
        let form = EasySourceForm::from_input(&original).expect("m3u input fits the form");
        let mut written = original.clone();
        form.apply_to_input(&mut written);

        assert_eq!(written.input_type, InputType::M3u);
        assert_eq!(written.username, original.username);
        assert_eq!(written.password, original.password);
        assert_eq!(written.headers, original.headers);
        assert_eq!(written.priority, 7);
    }

    #[test]
    fn stalker_form_round_trip_keeps_device_fields() {
        let mut original = input(InputType::Stalker);
        original.stalker = Some(StalkerInputConfigDto {
            device: Some(StalkerDeviceProfileDto {
                mac_address: Some("AA:BB:CC:DD:EE:FF".to_string()),
                serial_number: Some("serial-1".to_string()),
                ..StalkerDeviceProfileDto::default()
            }),
            ..StalkerInputConfigDto::default()
        });
        let mut form = EasySourceForm::from_input(&original).expect("stalker input fits the form");
        assert_eq!(form.mac_address, "AA:BB:CC:DD:EE:FF");
        form.mac_address = "00-11-22-33-44-55".to_string();
        let mut written = original.clone();
        form.apply_to_input(&mut written);

        let device = written.stalker.expect("stalker config kept").device.expect("device kept");
        assert_eq!(device.mac_address.as_deref(), Some("00-11-22-33-44-55"));
        assert_eq!(device.serial_number.as_deref(), Some("serial-1"));
        assert_eq!(written.priority, 7);
    }

    #[test]
    fn write_to_sources_creates_input_source_and_default_target() {
        let form = EasySourceForm {
            kind: EasySourceKind::M3u,
            url: "http://p.example/list.m3u".to_string(),
            ..Default::default()
        };
        let mut sources = SourcesConfigDto::default();
        form.write_to_sources(&mut sources);

        assert_eq!(sources.inputs.len(), 1);
        assert_eq!(sources.inputs[0].name.as_ref(), DEFAULT_EASY_INPUT_NAME);
        assert_eq!(sources.sources.len(), 1);
        assert_eq!(sources.sources[0].inputs, vec![DEFAULT_EASY_INPUT_NAME.intern()]);
        assert_eq!(sources.sources[0].targets.len(), 1);
        let target = &sources.sources[0].targets[0];
        assert_eq!(target.name, DEFAULT_EASY_TARGET_NAME);
        assert!(matches!(target.output[0], TargetOutputDto::Xtream(_)));
        assert!(matches!(target.output[1], TargetOutputDto::M3u(_)));
    }

    #[test]
    fn source_form_validity_per_kind() {
        let xtream = EasySourceForm {
            kind: EasySourceKind::Xtream,
            url: "http://p.example".to_string(),
            username: "user".to_string(),
            password: "pass".to_string(),
            ..Default::default()
        };
        assert!(xtream.is_valid());
        assert!(!EasySourceForm { password: String::new(), ..xtream.clone() }.is_valid());
        assert!(!EasySourceForm { url: "p.example".to_string(), ..xtream.clone() }.is_valid());
        assert!(!EasySourceForm { url: "http://".to_string(), ..xtream.clone() }.is_valid());
        assert!(!EasySourceForm { epg_url: "not a url".to_string(), ..xtream.clone() }.is_valid());

        let m3u = EasySourceForm {
            kind: EasySourceKind::M3u,
            url: "https://p.example/x.m3u".to_string(),
            ..Default::default()
        };
        assert!(m3u.is_valid());

        let stalker = EasySourceForm {
            kind: EasySourceKind::Stalker,
            url: "http://portal.example".to_string(),
            mac_address: "AA:BB:CC:DD:EE:FF".to_string(),
            ..Default::default()
        };
        assert!(stalker.is_valid());
        assert!(!EasySourceForm { mac_address: "AA:BB:CC".to_string(), ..stalker.clone() }.is_valid());
        assert!(!EasySourceForm { mac_address: "GGHHIIJJKKLL".to_string(), ..stalker }.is_valid());
    }

    #[test]
    fn player_form_write_keeps_other_entries_and_hidden_credential_fields() {
        let mut users = fitting_users();
        let mut proxy = ApiProxyConfigDto {
            server: vec![
                ApiProxyServerInfoDto {
                    name: "first".to_string(),
                    protocol: "http".to_string(),
                    host: "old.example".to_string(),
                    port: Some("8000".to_string()),
                    timezone: "Europe/Berlin".to_string(),
                    message: "hi".to_string(),
                    path: Some("/iptv".to_string()),
                },
                ApiProxyServerInfoDto { name: "second".to_string(), ..ApiProxyServerInfoDto::default() },
            ],
            ..ApiProxyConfigDto::default()
        };
        let second_server = proxy.server[1].clone();
        let form = EasyPlayerForm {
            username: "viewer".to_string(),
            password: "new-secret".to_string(),
            server: ServerAddressForm {
                protocol: "https".to_string(),
                host: "tv.example".to_string(),
                port: "8443".to_string(),
            },
        };
        form.write_to("provider", &mut users, &mut proxy);

        let credential = &users[0].credentials[0];
        assert_eq!(credential.username, "viewer");
        assert_eq!(credential.password, "new-secret");
        assert_eq!(credential.token.as_deref(), Some("tok"));
        assert_eq!(credential.exp_date, Some(42));
        let first = &proxy.server[0];
        assert_eq!(first.protocol, "https");
        assert_eq!(first.host, "tv.example");
        assert_eq!(first.port.as_deref(), Some("8443"));
        assert_eq!(first.timezone, "Europe/Berlin");
        assert_eq!(first.path.as_deref(), Some("/iptv"));
        assert_eq!(proxy.server[1], second_server);
    }

    #[test]
    fn player_form_reads_and_writes_the_server_entry_assigned_to_the_player() {
        let mut users = fitting_users();
        users[0].credentials[0].server = Some("second".to_string());
        let mut proxy = ApiProxyConfigDto {
            server: vec![
                ApiProxyServerInfoDto {
                    name: "first".to_string(),
                    protocol: "http".to_string(),
                    host: "first.example".to_string(),
                    port: Some("8000".to_string()),
                    timezone: "UTC".to_string(),
                    message: "first".to_string(),
                    path: None,
                },
                ApiProxyServerInfoDto {
                    name: "second".to_string(),
                    protocol: "https".to_string(),
                    host: "second.example".to_string(),
                    port: Some("8443".to_string()),
                    timezone: "Europe/Berlin".to_string(),
                    message: "second".to_string(),
                    path: Some("/iptv".to_string()),
                },
            ],
            ..ApiProxyConfigDto::default()
        };
        let first_before = proxy.server[0].clone();
        let defaults = ServerAddressForm::from_location_parts("http:", "127.0.0.1", "8901");

        let read = EasyPlayerForm::from_dtos(&users, Some(&proxy), &defaults);
        assert_eq!(
            read.server,
            ServerAddressForm {
                protocol: "https".to_string(),
                host: "second.example".to_string(),
                port: "8443".to_string(),
            }
        );

        let updated = EasyPlayerForm {
            username: "viewer".to_string(),
            password: "new-secret".to_string(),
            server: ServerAddressForm {
                protocol: "http".to_string(),
                host: "updated.example".to_string(),
                port: "9000".to_string(),
            },
        };
        updated.write_to("provider", &mut users, &mut proxy);

        assert_eq!(proxy.server[0], first_before);
        assert_eq!(proxy.server[1].protocol, "http");
        assert_eq!(proxy.server[1].host, "updated.example");
        assert_eq!(proxy.server[1].port.as_deref(), Some("9000"));
        assert_eq!(proxy.server[1].timezone, "Europe/Berlin");
        assert_eq!(proxy.server[1].path.as_deref(), Some("/iptv"));
    }

    #[test]
    fn player_form_reads_dtos_and_falls_back_to_location_defaults() {
        let defaults = ServerAddressForm::from_location_parts("http:", "127.0.0.1", "8901");
        let empty = EasyPlayerForm::from_dtos(&[], None, &defaults);
        assert_eq!(empty.username, DEFAULT_PLAYER_USERNAME);
        assert_eq!(empty.password, "");
        assert_eq!(empty.server, defaults);

        let proxy = ApiProxyConfigDto {
            server: vec![ApiProxyServerInfoDto {
                protocol: "http".to_string(),
                host: "0.0.0.0".to_string(),
                port: None,
                ..ApiProxyServerInfoDto::default()
            }],
            ..ApiProxyConfigDto::default()
        };
        let wildcard = EasyPlayerForm::from_dtos(&fitting_users(), Some(&proxy), &defaults);
        assert_eq!(wildcard.username, "player");
        assert_eq!(wildcard.password, "secret");
        assert_eq!(wildcard.server.host, "127.0.0.1");
        assert_eq!(wildcard.server.port, "8901");
    }

    #[test]
    fn player_form_validity() {
        let form = EasyPlayerForm {
            username: "player".to_string(),
            password: "secret".to_string(),
            server: ServerAddressForm {
                protocol: "http".to_string(),
                host: "127.0.0.1".to_string(),
                port: "8901".to_string(),
            },
        };
        assert!(form.is_valid());
        assert!(!EasyPlayerForm { password: String::new(), ..form.clone() }.is_valid());
        assert!(!EasyPlayerForm {
            server: ServerAddressForm { port: "99999".to_string(), ..form.server.clone() },
            ..form.clone()
        }
        .is_valid());
    }

    #[test]
    fn player_data_urls_are_built_from_the_server_entry() {
        let server = ApiProxyServerInfoDto {
            protocol: "http".to_string(),
            host: "tv.example".to_string(),
            port: Some("8080".to_string()),
            path: Some("/iptv/".to_string()),
            ..ApiProxyServerInfoDto::default()
        };
        let data = player_data(&server, "user name", "p@ss");
        assert_eq!(data.xtream_server, "http://tv.example:8080/iptv");
        assert_eq!(
            data.m3u_url,
            "http://tv.example:8080/iptv/get.php?username=user%20name&password=p%40ss&type=m3u_plus"
        );
        assert_eq!(data.guide_url, "http://tv.example:8080/iptv/xmltv.php?username=user%20name&password=p%40ss");

        let bare = ApiProxyServerInfoDto {
            protocol: "https".to_string(),
            host: "h.example".to_string(),
            ..Default::default()
        };
        assert_eq!(player_data(&bare, "u", "p").xtream_server, "https://h.example");
    }

    #[test]
    fn web_address_comparison_and_url() {
        assert_eq!(web_ui_url("http:", "127.0.0.1", 8901, "/"), "http://127.0.0.1:8901/");
        assert_eq!(web_ui_url("http", "127.0.0.1", 80, "/ui/"), "http://127.0.0.1/ui");
        assert_eq!(web_ui_url("https", "tv.example", 443, ""), "https://tv.example/");
    }

    #[test]
    fn expiry_date_is_formatted_as_iso_day() {
        assert_eq!(format_expiry_date(1_893_456_000), "2030-01-01");
        assert_eq!(format_expiry_date(i64::MAX), "");
    }

    #[test]
    fn a_look_at_another_kind_loses_nothing() {
        let mut stalker = input(InputType::Stalker);
        stalker.username = Some("user".to_string());
        stalker.password = Some("secret".to_string());
        stalker.stalker = Some(StalkerInputConfigDto {
            device: Some(StalkerDeviceProfileDto {
                mac_address: Some("00:1A:79:00:00:01".to_string()),
                ..StalkerDeviceProfileDto::default()
            }),
            ..StalkerInputConfigDto::default()
        });
        let mut sources = SourcesConfigDto { inputs: vec![stalker.clone()], ..SourcesConfigDto::default() };
        let mut kept = KeptSourceFields::default();

        EasySourceForm::switch_kind(&mut sources, EasySourceKind::M3u, &mut kept);
        let playlist = &sources.inputs[0];
        assert_eq!(playlist.input_type, InputType::M3u);
        assert_eq!((&playlist.username, &playlist.password, &playlist.stalker), (&None, &None, &None));

        EasySourceForm::switch_kind(&mut sources, EasySourceKind::Xtream, &mut kept);
        assert_eq!(sources.inputs[0].username.as_deref(), Some("user"));
        assert_eq!(sources.inputs[0].stalker, None);

        EasySourceForm::switch_kind(&mut sources, EasySourceKind::Stalker, &mut kept);
        assert_eq!(sources.inputs[0], stalker);
    }

    #[test]
    fn easy_fits_rejects_a_second_own_guide() {
        let guide = |url: &str| EpgSourceDto { url: url.to_string(), ..EpgSourceDto::default() };
        let mut source = input(InputType::M3u);
        source.epg = Some(EpgConfigDto {
            sources: Some(vec![guide("http://one.example"), guide("http://two.example")]),
            ..EpgConfigDto::default()
        });
        assert!(!easy_fits(&SourcesConfigDto { inputs: vec![source], ..SourcesConfigDto::default() }, &[]));
    }

    #[test]
    fn the_player_is_written_where_it_was_read() {
        let user = |username: &str| ProxyUserCredentialsDto {
            username: username.to_string(),
            ..ProxyUserCredentialsDto::default()
        };
        let mut users = vec![
            TargetUserDto { target: "one".to_string(), credentials: Vec::new() },
            TargetUserDto { target: "two".to_string(), credentials: vec![user("old")] },
        ];
        write_player_credential("new", "secret", "one", &mut users);
        assert_eq!(users[0].credentials, []);
        assert_eq!(users[1].credentials.len(), 1);
        assert_eq!(users[1].credentials[0].username, "new");
    }

    #[test]
    fn addresses_put_ipv6_in_brackets_and_refuse_port_zero() {
        assert_eq!(server_base_url("http", "2001:db8::1", Some("8901"), None), "http://[2001:db8::1]:8901");
        assert_eq!(server_base_url("http", "[2001:db8::1]", None, None), "http://[2001:db8::1]");
        assert_eq!(web_ui_url("http:", "2001:db8::1", 8901, "/"), "http://[2001:db8::1]:8901/");
        assert!(!ServerAddressForm::from_location_parts("http", "nas", "0").is_valid());
    }

    #[test]
    fn the_daily_update_is_added_only_without_a_schedule() {
        let time = DailyUpdateTime { hour: 4, minute: 7 };
        assert_eq!(time.label(), "04:07");
        for mut schedules in [None, Some(Vec::new())] {
            time.add_to(&mut schedules);
            let added = schedules.expect("a schedule is added");
            assert_eq!(added.len(), 1);
            assert_eq!(added[0].schedule, "0 7 4 * * * *");
            assert_eq!(added[0].task_type, ScheduleTaskType::PlaylistUpdate);
            assert_eq!(added[0].targets, None);
        }
        let own = Some(vec![ScheduleConfigDto { schedule: "0 0 8 * * * *".to_string(), ..Default::default() }]);
        let mut schedules = own.clone();
        time.add_to(&mut schedules);
        assert_eq!(schedules, own);
        for _ in 0..500 {
            let time = DailyUpdateTime::random();
            assert!((3..6).contains(&time.hour) && time.minute < 60);
        }
    }

    #[test]
    fn the_player_data_use_the_server_of_the_user() {
        let server = |name: &str| ApiProxyServerInfoDto {
            name: name.to_string(),
            protocol: "http".to_string(),
            host: format!("{name}.example"),
            port: None,
            timezone: "UTC".to_string(),
            message: String::new(),
            path: None,
        };
        let servers = [server("local"), server("default"), server("public")];
        let shown = |name: Option<&str>| {
            let mut users = fitting_users();
            users[0].credentials[0].server = name.map(str::to_string);
            player_data_of_first_user(&servers, &users).map(|data| data.xtream_server)
        };
        assert_eq!(shown(Some("public")).as_deref(), Some("http://public.example"));
        assert_eq!(shown(None).as_deref(), Some("http://default.example"));
        assert_eq!(player_data_of_first_user(&servers, &[]), None);
    }

    #[test]
    fn a_cleared_port_stays_empty_without_defaults() {
        let mut proxy = ApiProxyConfigDto::default();
        write_server_entry(&ServerAddressForm::from_location_parts("https", "tv.example", ""), "default", &mut proxy);
        let form = EasyPlayerForm::from_dtos(&fitting_users(), Some(&proxy), &ServerAddressForm::default());
        assert_eq!(form.server, ServerAddressForm::from_location_parts("https", "tv.example", ""));
    }

    #[test]
    fn only_loopback_hosts_are_local() {
        for host in ["localhost", "LOCALHOST.", "nas.localhost", "127.0.0.1", "127.1.2.3", "::1", "[::1]"] {
            assert!(is_loopback_host(host), "{host}");
        }
        for host in ["", "192.168.1.5", "203.0.113.10", "tv.example", "localhost.example", "[2001:db8::1]"] {
            assert!(!is_loopback_host(host), "{host}");
        }
    }

    #[test]
    fn a_mapped_port_is_no_new_address() {
        let page = PageLocation {
            origin: "http://nas:9000".to_string(),
            protocol: "http:".to_string(),
            host: "nas".to_string(),
            port: "9000".to_string(),
            pathname: "/".to_string(),
        };
        assert_eq!(web_address_after_setup(&page, 8901, 8901, ""), WebAddress::Unchanged);
        assert_eq!(
            web_address_after_setup(&page, 8901, 8901, "ui/"),
            WebAddress::Path("http://nas:9000/ui".to_string())
        );
        assert_eq!(
            web_address_after_setup(&page, 8901, 8080, "ui"),
            WebAddress::Port("http://nas:8080/ui".to_string())
        );
    }

    #[test]
    fn a_new_player_gets_the_address_of_the_page_and_the_existing_target() {
        let page = ServerAddressForm::from_location_parts("http:", "192.168.1.5", "9000");
        let detected = EasyPlayerForm {
            username: "player".to_string(),
            password: String::new(),
            server: ServerAddressForm::from_location_parts("http", "172.17.0.2", "8901"),
        };
        let form = EasyPlayerForm::new_player("secret".to_string(), &page, detected.clone());
        assert_eq!(form.server, page);
        assert_eq!((form.username.as_str(), form.password.as_str()), ("player", "secret"));
        let form = EasyPlayerForm::new_player("secret".to_string(), &ServerAddressForm::default(), detected.clone());
        assert_eq!(form.server, detected.server);

        let mut target = default_easy_target();
        target.name = "living-room".to_string();
        let sources = SourcesConfigDto {
            sources: vec![ConfigSourceDto { inputs: Vec::new(), targets: vec![target] }],
            ..SourcesConfigDto::default()
        };
        let mut users = Vec::new();
        form.write_to(easy_target_name(&sources), &mut users, &mut ApiProxyConfigDto::default());
        assert_eq!(users[0].target, "living-room");
        assert_eq!(easy_target_name(&SourcesConfigDto::default()), DEFAULT_EASY_TARGET_NAME);
    }
}
