use crate::{
    check_provider_scheme_url,
    error::TuliproxError,
    foundation::prepare_templates,
    model::{
        config::target::ConfigTargetDto, output_media_violation, ConfigInputDto, ConfigProviderDto, EpgSourceDto,
        EpgSourceTypeDto, HdHomeRunDeviceOverview, InputType, NamedEpgSourceDto, OutputMediaViolation, PatternTemplate,
    },
    utils::{
        arc_str_vec_serde, is_sanitize_sensitive_info_enabled, parse_provider_scheme_url_parts,
        sanitize_sensitive_info, Internable, PROVIDER_SCHEME_PREFIX,
    },
};
use log::warn;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

const MAX_STAGE_CHAIN_DEPTH: usize = 2;

#[derive(Clone, Copy)]
struct CredentialOwner<'a> {
    kind: &'static str,
    name: &'a str,
    url: &'a str,
}

/// The input types one source connects to its targets, in source order.
/// Unknown names were already rejected by the caller.
fn source_input_types(inputs: &[ConfigInputDto], source_inputs: &[Arc<str>]) -> Vec<InputType> {
    source_inputs
        .iter()
        .filter_map(|name| inputs.iter().find(|input| &input.name == name).map(|input| input.input_type))
        .collect()
}

/// The media fit of one target: a `subsonic` output needs an input that
/// feeds Subsonic (`music_library` or `music_radio`), an IPTV output needs
/// an input that feeds IPTV (any input except a lone `music_library`), and
/// at most one `subsonic` output may sit on a target. Plugin outputs fit
/// every target.
fn validate_target_output_media(target: &ConfigTargetDto, input_types: &[InputType]) -> Result<(), TuliproxError> {
    match output_media_violation(input_types, &target.output) {
        Some(OutputMediaViolation::SubsonicWithoutMusicInput) => Err(TuliproxError::ConfigTarget(format!(
            "subsonic output requires a music input (music_library or music_radio): {}",
            target.name
        ))),
        Some(OutputMediaViolation::IptvOutputOnMusicOnly(output_type)) => Err(TuliproxError::ConfigTarget(format!(
            "{} output is not allowed on a music-only target, only subsonic and plugin outputs are allowed: {}",
            output_type.as_str(),
            target.name
        ))),
        Some(OutputMediaViolation::MultipleSubsonicOutputs) => Err(TuliproxError::ConfigTarget(format!(
            "multiple subsonic outputs are not allowed on one target: {}",
            target.name
        ))),
        None => Ok(()),
    }
}

fn sensitive_url_for_log(url: &str, sanitize: bool) -> &str {
    if sanitize {
        "***"
    } else {
        url
    }
}

fn duplicate_credentials_warning(
    current: CredentialOwner<'_>,
    previous: CredentialOwner<'_>,
    sanitize: bool,
) -> String {
    let current_url = sensitive_url_for_log(current.url, sanitize);
    if current.url == previous.url {
        format!(
            "The {} '{}' uses the same URL and credentials as the {} '{}' (URL: '{current_url}', username: '***', password: '***'). Tuliprox tracks provider connection limits separately for each input or alias, so the provider's actual connection limit may be exceeded. Reuse the existing provider account definition across multiple targets instead of defining it twice.",
            current.kind, current.name, previous.kind, previous.name
        )
    } else {
        let previous_url = sensitive_url_for_log(previous.url, sanitize);
        format!(
            "The {} '{}' uses the same credentials as the {} '{}', but their URLs differ (URLs: '{current_url}' and '{previous_url}', username: '***', password: '***'). Tuliprox cannot determine whether both URLs point to the same provider account. If they do, connection limits are tracked separately for each input or alias, so the provider's actual connection limit may be exceeded.",
            current.kind, current.name, previous.kind, previous.name
        )
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ConfigSourceDto {
    #[serde(with = "arc_str_vec_serde")]
    pub inputs: Vec<Arc<str>>,
    pub targets: Vec<ConfigTargetDto>,
}

impl ConfigSourceDto {
    pub fn prepare(&mut self, index: u16, _include_computed: bool) -> Result<u16, TuliproxError> {
        let current_index = index;
        if self.inputs.is_empty() {
            return Err(TuliproxError::ConfigSource(format!(
                "At least one input should be defined at source: {index}"
            )));
        }
        // Trim all input names
        for input in &mut self.inputs {
            *input = input.trim().intern();
        }
        Ok(current_index)
    }
}

#[derive(Default, Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SourcesConfigDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub templates: Option<Vec<PatternTemplate>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<Vec<ConfigProviderDto>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epg_sources: Option<Vec<NamedEpgSourceDto>>,
    pub inputs: Vec<ConfigInputDto>,
    pub sources: Vec<ConfigSourceDto>,
}

impl SourcesConfigDto {
    pub fn prepare(
        &mut self,
        include_computed: bool,
        hdhr_config: Option<&HdHomeRunDeviceOverview>,
        prepared_templates: Option<&[PatternTemplate]>,
    ) -> Result<(), TuliproxError> {
        let local_prepared_templates =
            if prepared_templates.is_none() { self.prepare_local_templates()? } else { None };
        let templates_to_use = prepared_templates.or(local_prepared_templates.as_deref());
        let provider_names = self.prepare_providers()?;
        self.prepare_epg_sources(&provider_names, templates_to_use)?;
        self.prepare_sources(include_computed, hdhr_config, &provider_names, templates_to_use)?;
        self.check_unique_target_names()?;
        Ok(())
    }

    fn prepare_providers(&mut self) -> Result<HashSet<String>, TuliproxError> {
        let mut names = HashSet::new();
        if let Some(providers) = &mut self.provider {
            for provider in providers {
                provider.prepare()?;
                if names.contains(provider.name.as_ref()) {
                    return Err(TuliproxError::ConfigSource(format!(
                        "Provider names should be unique: {}",
                        provider.name
                    )));
                }
                names.insert(provider.name.to_string());
            }
        }
        Ok(names)
    }

    /// Checks the named EPG sources and every link to them, so that a bad reference is refused before a save.
    fn prepare_epg_sources(
        &mut self,
        provider_names: &HashSet<String>,
        templates: Option<&[PatternTemplate]>,
    ) -> Result<(), TuliproxError> {
        let mut names = HashSet::new();
        for source in self.epg_sources.iter_mut().flatten() {
            source.prepare(templates)?;
            if let Some(account) = source.input.as_deref() {
                let reason = match self.inputs.iter().find(|input| input.name.trim() == account) {
                    None => "is not defined",
                    Some(input) if input.input_type.is_library() => "has no EPG address",
                    Some(_) => "",
                };
                if !reason.is_empty() {
                    let name = &source.name;
                    return Err(TuliproxError::ConfigEpg(format!("EPG source '{name}': input '{account}' {reason}")));
                }
            }
            let url = source.url.trim();
            check_provider_scheme_url!(url, provider_names);
            if !names.insert(source.name.as_str()) {
                return Err(TuliproxError::ConfigEpg(format!("EPG source names should be unique: {}", source.name)));
            }
        }
        let named = self.epg_sources.as_deref().unwrap_or_default();
        for input in &mut self.inputs {
            for source in input.epg.iter().flat_map(|epg| epg.sources.iter().flatten()) {
                let refused = |reason: &str| TuliproxError::ConfigInput(format!("Input '{}': {reason}", input.name));
                let linked = source.resolve_link(named).map_err(|err| refused(&err.to_string()))?;
                match linked {
                    None if source.source_type == EpgSourceTypeDto::Generated => {
                        return Err(refused("type: generated is only possible in epg_sources, link it with 'source'"));
                    }
                    Some(linked) if source.logo_override && linked.source_type == EpgSourceTypeDto::Generated => {
                        warn!("Input '{}': logo_override has no effect on a generated EPG source", input.name);
                    }
                    _ => {}
                }
            }
            if let Some(epg) = input.epg.as_mut() {
                epg.adopt_generated(named);
            }
        }
        Ok(())
    }

    /// Builds the address of every `auto` source that an input uses from the account of its input. The aliases must
    /// be loaded. A source without a link needs no address, so an account without credentials is no error there.
    pub fn resolve_auto_epg_sources(&mut self) -> Result<(), TuliproxError> {
        let inputs = self.inputs.iter().filter(|input| !input.input_type.is_library());
        let linked: HashSet<&str> = inputs
            .flat_map(|input| input.epg.iter().flat_map(|epg| epg.sources.iter().flatten()))
            .filter_map(EpgSourceDto::link_name)
            .collect();
        let is_used = |source: &NamedEpgSourceDto| source.is_auto() && linked.contains(source.name.trim());
        for source in self.epg_sources.iter_mut().flatten().filter(|source| is_used(source)) {
            let account = source.input.as_deref().map(str::trim).unwrap_or_default();
            let url = self
                .inputs
                .iter()
                .find(|input| input.name.trim() == account)
                .ok_or_else(|| format!("input '{account}' is not defined"))
                .and_then(ConfigInputDto::generate_auto_epg_url)
                .map_err(|err| TuliproxError::ConfigEpg(format!("EPG source '{}': {err}", source.name)))?;
            source.t_url = Some(url);
        }
        Ok(())
    }

    fn prepare_sources(
        &mut self,
        include_computed: bool,
        hdhr_config: Option<&HdHomeRunDeviceOverview>,
        provider_names: &HashSet<String>,
        prepared_templates: Option<&[PatternTemplate]>,
    ) -> Result<(), TuliproxError> {
        // prepare sources and set id's
        let mut source_index: u16 = 0;
        let mut input_index: u16 = 0;
        let mut target_index: u16 = 1;
        let mut input_credentials = HashMap::new();
        // Prepare global inputs
        for input in &mut self.inputs {
            input_index = input.prepare(input_index, include_computed, provider_names, prepared_templates)?;
            if let (Some(username), Some(password)) = (input.username.as_ref(), input.password.as_ref()) {
                let key = (username.as_str(), password.as_str());
                let current = CredentialOwner { kind: "input", name: input.name.as_ref(), url: input.url.as_str() };
                if let Some(previous) = input_credentials.get(&key) {
                    warn!(
                        "{}",
                        duplicate_credentials_warning(current, *previous, is_sanitize_sensitive_info_enabled())
                    );
                } else {
                    input_credentials.insert(key, current);
                }
            }

            if let Some(aliases) = &input.aliases {
                for alias in aliases {
                    if let (Some(username), Some(password)) = (alias.username.as_ref(), alias.password.as_ref()) {
                        let key = (username.as_str(), password.as_str());
                        let current =
                            CredentialOwner { kind: "input alias", name: alias.name.as_ref(), url: alias.url.as_str() };
                        if let Some(previous) = input_credentials.get(&key) {
                            warn!(
                                "{}",
                                duplicate_credentials_warning(current, *previous, is_sanitize_sensitive_info_enabled())
                            );
                        } else {
                            input_credentials.insert(key, current);
                        }
                    }
                }
            }
        }

        check_unique_account_names(&self.inputs)?;
        for (input, previous, persist) in shared_persist_paths(&self.inputs) {
            warn!(
                "The inputs '{previous}' and '{input}' share the persist path '{persist}'. Their stored playlists and \
                 EPG files overwrite each other; give each input its own persist path."
            );
        }

        self.validate_staged_providers()?;

        for source in &mut self.sources {
            source_index = source.prepare(source_index, include_computed)?;

            // Validate referenced inputs
            for name in &source.inputs {
                let Some(input) = self.inputs.iter().find(|i| &i.name == name) else {
                    return Err(TuliproxError::ConfigSource(format!("Source references unknown input: '{name}'")));
                };
                if input.input_type.is_staged() {
                    return Err(TuliproxError::ConfigSource(format!(
                        "Source references staged input '{name}' directly; connect staged inputs to an m3u or xtream provider input instead"
                    )));
                }
            }

            for target in &mut source.targets {
                target.prepare(target_index, prepared_templates, hdhr_config)?;
                target_index += 1;
                validate_target_output_media(target, &source_input_types(&self.inputs, &source.inputs))?;
            }
        }
        Ok(())
    }

    fn validate_staged_providers(&self) -> Result<(), TuliproxError> {
        if !self.inputs.iter().any(|input| input.input_type.is_staged()) {
            return Ok(());
        }

        let by_name: std::collections::HashMap<&str, &ConfigInputDto> =
            self.inputs.iter().map(|input| (input.name.as_ref(), input)).collect();
        let mut staged_by_provider = std::collections::HashMap::<&str, &str>::new();

        for input in &self.inputs {
            if !input.input_type.is_staged() {
                continue;
            }
            let Some(staged) = input.staged.as_ref() else {
                continue; // already enforced in ConfigInputDto::prepare
            };
            let Some(provider_name) = staged.for_input.as_deref() else {
                continue;
            };
            if let Some(existing_staged) = staged_by_provider.insert(provider_name, input.name.as_ref()) {
                return Err(TuliproxError::ConfigSource(format!(
                    "provider input '{provider_name}' is referenced by multiple staged inputs: '{existing_staged}' and '{}'",
                    input.name
                )));
            }
            let Some(provider) = by_name.get(provider_name) else {
                return Err(TuliproxError::ConfigSource(format!(
                    "staged input '{}' references unknown provider input '{provider_name}'",
                    input.name
                )));
            };
            if provider.input_type.is_staged() {
                return Err(TuliproxError::ConfigSource(format!(
                    "staged input '{}' cannot use another staged input '{provider_name}' as provider (max chain depth is {MAX_STAGE_CHAIN_DEPTH})",
                    input.name
                )));
            }
            if !(provider.input_type.is_m3u() || provider.input_type.is_xtream()) {
                return Err(TuliproxError::ConfigSource(format!(
                    "staged input '{}' provider '{provider_name}' must be an m3u or xtream input (found: {})",
                    input.name, provider.input_type
                )));
            }
        }
        Ok(())
    }

    fn prepare_local_templates(&self) -> Result<Option<Vec<PatternTemplate>>, TuliproxError> {
        self.templates
            .as_ref()
            .map(|templates| {
                let mut cloned_templates = templates.clone();
                prepare_templates(&mut cloned_templates)
            })
            .transpose()
    }

    fn check_unique_target_names(&self) -> Result<(), TuliproxError> {
        let mut seen_names = HashSet::new();
        for source in &self.sources {
            for target in &source.targets {
                // check the target name is unique
                let target_name = target.name.as_str();
                if seen_names.contains(target_name) {
                    return Err(TuliproxError::ConfigSource(format!("target names should be unique: {target_name}")));
                }
                seen_names.insert(target_name);
            }
        }
        Ok(())
    }

    pub fn get_input(&self, name: &Arc<str>) -> Option<&ConfigInputDto> { self.inputs.iter().find(|i| &i.name == name) }
}

/// Rejects two accounts (an input's root account or one of its aliases) that share a name across all inputs.
/// Connection counters and health are keyed by account name, so duplicates would silently share state.
fn check_unique_account_names(inputs: &[ConfigInputDto]) -> Result<(), TuliproxError> {
    let mut owners: HashMap<&str, &str> = HashMap::new();
    for input in inputs {
        for slot in input.account_slots() {
            let name = slot.name.trim();
            if let Some(owner) = owners.insert(name, input.name.as_ref()) {
                return Err(TuliproxError::ConfigSource(format!(
                    "Duplicate input or alias name '{name}' in inputs '{owner}' and '{}'; all input and alias names must be globally unique",
                    input.name
                )));
            }
        }
    }
    Ok(())
}

/// Inputs that name the same fixed persist path, as (input, earlier input, path). A path with
/// a `{}` timestamp gets a new name on every write, so it is not reported.
fn shared_persist_paths(inputs: &[ConfigInputDto]) -> Vec<(&str, &str, &str)> {
    // `./a.m3u`, `a.m3u` and `x/../a.m3u` name one file.
    let normalized = |persist: &str| {
        let mut path = std::path::PathBuf::new();
        for part in std::path::Path::new(persist).components() {
            match part {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir if path.file_name().is_some() => {
                    path.pop();
                }
                other => path.push(other),
            }
        }
        path
    };
    let mut owners = HashMap::new();
    let mut shared = Vec::new();
    for input in inputs {
        let Some(persist) =
            input.persist.as_deref().map(str::trim).filter(|persist| !persist.is_empty() && !persist.contains("{}"))
        else {
            continue;
        };
        if let Some(previous) = owners.insert(normalized(persist), input.name.as_ref()) {
            shared.push((input.name.as_ref(), previous, persist));
        }
    }
    shared
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::{
            ConfigInputStagedDto, ConfigRenameDto, ConfigTargetDto, InputType, ItemField, M3uTargetOutputDto,
            TargetOutputDto,
        },
        utils::Internable,
    };

    fn staged_overlay(provider: &str) -> ConfigInputDto {
        ConfigInputDto {
            name: "staged".intern(),
            input_type: InputType::Staged,
            url: "http://staged.example/playlist.m3u".to_string(),
            staged: Some(ConfigInputStagedDto { for_input: Some(provider.intern()), ..Default::default() }),
            ..Default::default()
        }
    }

    #[test]
    fn inputs_sharing_an_explicit_persist_path_are_reported() {
        let input = |name: &str, persist: Option<&str>| ConfigInputDto {
            name: name.intern(),
            persist: persist.map(str::to_string),
            ..Default::default()
        };
        let inputs: Box<[_]> = vec![
            input("a", Some("shared.m3u")),
            input("b", Some("own.m3u")),
            input("c", Some(" shared.m3u ")),
            input("d", None),
            input("e", Some("")),
            input("f", Some("")),
            input("g", Some("playlist_{}.m3u")),
            input("h", Some("playlist_{}.m3u")),
            input("i", Some("./own.m3u")),
            input("j", Some("x/../own.m3u")),
        ]
        .into_boxed_slice();
        assert_eq!(
            shared_persist_paths(&inputs),
            [("c", "a", "shared.m3u"), ("i", "b", "./own.m3u"), ("j", "i", "x/../own.m3u")]
        );
    }

    #[test]
    fn legacy_source_yaml_without_update_quality_round_trips_with_disabled_defaults() {
        let yaml = r"
inputs:
  - name: legacy-provider
    type: xtream
    url: https://provider.example
    username: user
    password: password
    options:
      skip_vod: true
sources: []
";

        let parsed: SourcesConfigDto = serde_saphyr::from_str(yaml).expect("legacy source config should parse");
        let options = parsed.inputs[0].options.as_ref().expect("legacy options should be present");
        assert!(options.update_quality.is_disabled());

        let serialized = serde_saphyr::to_string(&parsed).expect("legacy source config should serialize");
        assert!(!serialized.contains("update_quality"));
        let reparsed: SourcesConfigDto =
            serde_saphyr::from_str(&serialized).expect("serialized legacy source config should parse");
        assert_eq!(reparsed, parsed);
    }

    #[test]
    fn plugin_config_round_trips_through_source_yaml_with_its_types() {
        let yaml = r#"
inputs:
  - name: youtube-live
    type: plugin
    plugin: youtube-input
    url: https://www.youtube.com/@tagesschau
    plugin_config:
      mode: live_only
      max_uploads: 5
      notify: true
      groups:
        - News
sources:
  - inputs: [youtube-live]
    targets:
      - name: t
        output:
          - type: plugin
            plugin: csv-writer
            plugin_config:
              delimiter: ";"
              header: false
"#;

        let parsed: SourcesConfigDto = serde_saphyr::from_str(yaml).expect("plugin config should parse");
        let input = &parsed.inputs[0];
        assert_eq!(input.plugin.as_deref(), Some("youtube-input"));
        assert_eq!(input.plugin_config["max_uploads"], serde_json::json!(5), "an integer stays an integer");
        assert_eq!(input.plugin_config["notify"], serde_json::json!(true));
        assert_eq!(input.plugin_config["groups"], serde_json::json!(["News"]));
        let TargetOutputDto::Plugin(output) = &parsed.sources[0].targets[0].output[0] else {
            panic!("a plugin output");
        };
        assert_eq!(output.plugin_config["header"], serde_json::json!(false));

        let serialized = serde_saphyr::to_string(&parsed).expect("plugin config should serialize");
        let reparsed: SourcesConfigDto = serde_saphyr::from_str(&serialized).expect("and parse again");
        assert_eq!(reparsed, parsed);
        assert!(serialized.contains("max_uploads: 5"), "the value keeps its type: {serialized}");
    }

    #[test]
    fn source_yaml_round_trip_preserves_all_update_quality_thresholds() {
        let yaml = r"
inputs:
  - name: guarded-provider
    type: stalker
    url: https://provider.example
    username: user
    password: password
    options:
      update_quality:
        live: 90
        vod: 95
        series: 100
sources: []
";

        let parsed: SourcesConfigDto = serde_saphyr::from_str(yaml).expect("guarded source config should parse");
        let quality = parsed.inputs[0]
            .options
            .as_ref()
            .map(|options| options.update_quality)
            .expect("update quality should be present");
        assert_eq!((quality.live, quality.vod, quality.series), (90, 95, 100));

        let serialized = serde_saphyr::to_string(&parsed).expect("guarded source config should serialize");
        let reparsed: SourcesConfigDto =
            serde_saphyr::from_str(&serialized).expect("serialized guarded source config should parse");
        assert_eq!(reparsed, parsed);
    }

    #[test]
    fn duplicate_credentials_warning_identifies_same_url_account() {
        let previous = CredentialOwner { kind: "input", name: "primary", url: "provider://example" };
        let current = CredentialOwner { kind: "input", name: "duplicate", url: "provider://example" };

        let warning = duplicate_credentials_warning(current, previous, false);

        assert!(warning.contains("same URL and credentials"), "Warning: {warning}");
        assert!(warning.contains("'duplicate'"), "Warning: {warning}");
        assert!(warning.contains("'primary'"), "Warning: {warning}");
        assert!(warning.contains("tracks provider connection limits separately"), "Warning: {warning}");
        assert!(warning.contains("provider://example"), "Warning: {warning}");
        assert!(warning.contains("username: '***', password: '***'"), "Warning: {warning}");
    }

    #[test]
    fn duplicate_credentials_warning_explains_ambiguous_different_urls() {
        let previous = CredentialOwner { kind: "input", name: "primary", url: "https://one.example" };
        let current = CredentialOwner { kind: "input alias", name: "possible-duplicate", url: "https://two.example" };

        let warning = duplicate_credentials_warning(current, previous, false);

        assert!(warning.contains("same credentials"), "Warning: {warning}");
        assert!(warning.contains("URLs differ"), "Warning: {warning}");
        assert!(warning.contains("cannot determine whether both URLs point to the same provider account"));
        assert!(warning.contains("connection limits are tracked separately"), "Warning: {warning}");
        assert!(warning.contains("https://one.example"), "Warning: {warning}");
        assert!(warning.contains("https://two.example"), "Warning: {warning}");
        assert!(warning.contains("username: '***', password: '***'"), "Warning: {warning}");
    }

    #[test]
    fn duplicate_credentials_warning_masks_urls_when_sanitizing_logs() {
        let previous = CredentialOwner { kind: "input", name: "primary", url: "provider://one" };
        let current = CredentialOwner { kind: "input", name: "possible-duplicate", url: "provider://two" };

        let warning = duplicate_credentials_warning(current, previous, true);

        assert!(warning.contains("URLs: '***' and '***'"), "Warning: {warning}");
        assert!(warning.contains("username: '***', password: '***'"), "Warning: {warning}");
        assert!(!warning.contains("provider://"), "Warning must not expose either URL: {warning}");
    }

    #[test]
    fn duplicate_account_names_across_inputs_are_rejected() {
        let input = |name: &str, aliases: &[&str]| ConfigInputDto {
            name: name.into(),
            enabled: true,
            aliases: Some(
                aliases
                    .iter()
                    .map(|alias| crate::model::ConfigInputAliasDto {
                        name: (*alias).into(),
                        url: "http://a".into(),
                        ..Default::default()
                    })
                    .collect(),
            ),
            ..Default::default()
        };

        assert!(check_unique_account_names(&[input("a", &["a_1"]), input("b", &["b_1"])]).is_ok());
        assert!(check_unique_account_names(&[input("a", &["shared"]), input("b", &["shared"])]).is_err());
        assert!(check_unique_account_names(&[input("a", &["a"])]).is_err(), "alias may not reuse its input's name");
    }

    #[test]
    fn duplicate_default_target_names_are_rejected() {
        let sources = SourcesConfigDto {
            sources: vec![
                ConfigSourceDto {
                    inputs: vec!["input-a".intern()],
                    targets: vec![ConfigTargetDto { name: "default".to_string(), ..Default::default() }],
                },
                ConfigSourceDto {
                    inputs: vec!["input-b".intern()],
                    targets: vec![ConfigTargetDto { name: "default".to_string(), ..Default::default() }],
                },
            ],
            ..Default::default()
        };

        assert!(sources.check_unique_target_names().is_err());
    }

    #[test]
    fn input_and_target_may_share_a_name() {
        let sources = SourcesConfigDto {
            inputs: vec![ConfigInputDto { name: "shared-name".intern(), ..Default::default() }],
            sources: vec![ConfigSourceDto {
                inputs: vec!["shared-name".intern()],
                targets: vec![ConfigTargetDto { name: "shared-name".to_string(), ..Default::default() }],
            }],
            ..Default::default()
        };

        assert!(sources.check_unique_target_names().is_ok());
    }

    #[test]
    fn prepare_keeps_template_placeholders_in_sources() {
        let templates = vec![
            PatternTemplate {
                name: "BASE".to_string(),
                value: crate::model::TemplateValue::Single(r#"Group ~ "US""#.to_string()),
                placeholder: String::new(),
            },
            PatternTemplate {
                name: "FILTER_NAME".to_string(),
                value: crate::model::TemplateValue::Single("!BASE! AND Type = live".to_string()),
                placeholder: String::new(),
            },
        ];

        let mut sources = SourcesConfigDto {
            templates: Some(templates.clone()),
            inputs: vec![ConfigInputDto {
                name: "input_1".intern(),
                input_type: InputType::M3u,
                url: "http://example.com/playlist.m3u".to_string(),
                ..Default::default()
            }],
            sources: vec![ConfigSourceDto {
                inputs: vec!["input_1".intern()],
                targets: vec![ConfigTargetDto {
                    name: "target_1".to_string(),
                    filter: "!FILTER_NAME!".into(),
                    output: vec![TargetOutputDto::M3u(M3uTargetOutputDto::default())],
                    rename: Some(vec![ConfigRenameDto {
                        field: ItemField::Name,
                        pattern: "!BASE!".to_string(),
                        new_name: "Renamed".to_string(),
                        t_pattern: None,
                    }]),
                    ..Default::default()
                }],
            }],
            ..Default::default()
        };

        let original_templates = sources.templates.clone();
        let original_filter = sources.sources[0].targets[0].filter.clone();
        let original_rename_pattern =
            sources.sources[0].targets[0].rename.as_ref().expect("rename should exist")[0].pattern.clone();

        sources.prepare(false, None, None).expect("sources prepare should succeed");

        assert_eq!(sources.templates, original_templates);
        assert_eq!(sources.sources[0].targets[0].filter, original_filter);
        assert_eq!(
            sources.sources[0].targets[0].rename.as_ref().expect("rename should exist after prepare")[0].pattern,
            original_rename_pattern
        );
    }

    #[test]
    fn prepare_rejects_multiple_staged_inputs_for_one_provider() {
        let mut sources = SourcesConfigDto {
            inputs: vec![
                ConfigInputDto {
                    name: "provider".intern(),
                    input_type: InputType::M3u,
                    url: "http://example.com/playlist.m3u".to_string(),
                    ..Default::default()
                },
                ConfigInputDto {
                    name: "staged_live".intern(),
                    input_type: InputType::Staged,
                    url: "http://staged.example/live.m3u".to_string(),
                    staged: Some(ConfigInputStagedDto { for_input: Some("provider".intern()), ..Default::default() }),
                    ..Default::default()
                },
                ConfigInputDto {
                    name: "staged_vod".intern(),
                    input_type: InputType::Staged,
                    url: "http://staged.example/vod.m3u".to_string(),
                    staged: Some(ConfigInputStagedDto { for_input: Some("provider".intern()), ..Default::default() }),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let err =
            sources.prepare(false, None, None).expect_err("one provider must not accept multiple staged overlays");
        assert!(err.to_string().contains("referenced by multiple staged inputs"), "Error: {err}");
    }

    #[test]
    fn prepare_rejects_staged_unknown_provider() {
        let mut sources = SourcesConfigDto { inputs: vec![staged_overlay("missing_provider")], ..Default::default() };

        let err = sources.prepare(false, None, None).expect_err("unknown staged provider must be rejected");
        assert!(err.to_string().contains("references unknown provider input 'missing_provider'"), "Error: {err}");
    }

    #[test]
    fn prepare_rejects_staged_provider_that_is_staged() {
        let mut sources = SourcesConfigDto {
            inputs: vec![
                ConfigInputDto {
                    name: "root".intern(),
                    input_type: InputType::M3u,
                    url: "http://root.example/playlist.m3u".to_string(),
                    ..Default::default()
                },
                ConfigInputDto {
                    name: "provider".intern(),
                    input_type: InputType::Staged,
                    url: "http://provider.example/playlist.m3u".to_string(),
                    staged: Some(ConfigInputStagedDto { for_input: Some("root".intern()), ..Default::default() }),
                    ..Default::default()
                },
                staged_overlay("provider"),
            ],
            ..Default::default()
        };

        let err = sources.prepare(false, None, None).expect_err("staged provider must not be staged");
        assert!(err.to_string().contains("cannot use another staged input 'provider' as provider"), "Error: {err}");
    }

    #[test]
    fn prepare_rejects_staged_provider_that_is_not_m3u_or_xtream() {
        let mut sources = SourcesConfigDto {
            inputs: vec![
                ConfigInputDto {
                    name: "provider".intern(),
                    input_type: InputType::Library,
                    url: "/media".to_string(),
                    ..Default::default()
                },
                staged_overlay("provider"),
            ],
            ..Default::default()
        };

        let err = sources.prepare(false, None, None).expect_err("non-provider input must be rejected");
        assert!(err.to_string().contains("provider 'provider' must be an m3u or xtream input"), "Error: {err}");
    }

    #[test]
    fn prepare_rejects_staged_input_referenced_by_source() {
        let mut sources = SourcesConfigDto {
            inputs: vec![
                ConfigInputDto {
                    name: "provider".intern(),
                    input_type: InputType::M3u,
                    url: "http://example.com/playlist.m3u".to_string(),
                    ..Default::default()
                },
                staged_overlay("provider"),
            ],
            sources: vec![ConfigSourceDto {
                inputs: vec!["staged".intern()],
                targets: vec![ConfigTargetDto {
                    filter: r#"name ~ ".*""#.into(),
                    output: vec![TargetOutputDto::M3u(M3uTargetOutputDto::default())],
                    ..Default::default()
                }],
            }],
            ..Default::default()
        };

        let err = sources.prepare(false, None, None).expect_err("sources must not reference staged inputs directly");
        assert!(err.to_string().contains("Source references staged input 'staged'"), "Error: {err}");
    }

    fn sources_yaml(input_block: &str, source_inputs: &str, outputs: &str, target_name: &str) -> String {
        format!(
            "inputs:\n{input_block}sources:\n  - inputs: [{source_inputs}]\n    targets:\n      - name: {target_name}\n        output:\n{outputs}"
        )
    }

    fn prepare_sources_yaml(yaml: &str) -> Result<SourcesConfigDto, TuliproxError> {
        let mut dto: SourcesConfigDto = serde_saphyr::from_str(yaml).unwrap();
        dto.prepare(false, None, None)?;
        Ok(dto)
    }

    const MUSIC_LIBRARY_INPUT: &str = "  - name: musicin\n    type: music_library\n";
    const MUSIC_RADIO_INPUT: &str =
        "  - name: radioin\n    type: music_radio\n    radio:\n      stations:\n        - name: Jazz\n";
    const IPTV_INPUT: &str =
        "  - name: iptvin\n    type: xtream\n    url: \"http://example.com\"\n    username: user\n    password: pass\n";

    #[test]
    fn music_only_target_accepts_the_subsonic_output() {
        let yaml = sources_yaml(MUSIC_LIBRARY_INPUT, "musicin", "          - type: subsonic\n", "music-target");
        assert!(prepare_sources_yaml(&yaml).is_ok());
    }

    #[test]
    fn radio_only_target_accepts_the_subsonic_output() {
        let yaml = sources_yaml(MUSIC_RADIO_INPUT, "radioin", "          - type: subsonic\n", "radio-target");
        assert!(prepare_sources_yaml(&yaml).is_ok());
    }

    #[test]
    fn music_only_target_rejects_an_iptv_output_with_the_exact_message() {
        let yaml = sources_yaml(MUSIC_LIBRARY_INPUT, "musicin", "          - type: m3u\n", "music-target");
        let err = prepare_sources_yaml(&yaml).unwrap_err().to_string();
        assert_eq!(
            err,
            "config target error: m3u output is not allowed on a music-only target, \
             only subsonic and plugin outputs are allowed: music-target"
        );
    }

    #[test]
    fn iptv_only_target_rejects_the_subsonic_output_with_the_exact_message() {
        let yaml = sources_yaml(IPTV_INPUT, "iptvin", "          - type: subsonic\n", "iptv-target");
        let err = prepare_sources_yaml(&yaml).unwrap_err().to_string();
        assert_eq!(
            err,
            "config target error: subsonic output requires a music input (music_library or music_radio): iptv-target"
        );
    }

    #[test]
    fn mixed_target_accepts_every_output_kind() {
        let inputs = format!("{MUSIC_LIBRARY_INPUT}{IPTV_INPUT}");
        let outputs = "          - type: xtream\n          - type: m3u\n          - type: subsonic\n          - type: plugin\n            plugin: my-plugin\n";
        let yaml = sources_yaml(&inputs, "musicin, iptvin", outputs, "mixed-target");
        assert!(prepare_sources_yaml(&yaml).is_ok());
    }

    #[test]
    fn music_only_target_accepts_a_plugin_output() {
        let yaml = sources_yaml(
            MUSIC_LIBRARY_INPUT,
            "musicin",
            "          - type: plugin\n            plugin: my-plugin\n",
            "music-target",
        );
        assert!(prepare_sources_yaml(&yaml).is_ok());
    }

    #[test]
    fn radio_only_target_accepts_an_iptv_output() {
        let yaml = sources_yaml(MUSIC_RADIO_INPUT, "radioin", "          - type: m3u\n", "radio-target");
        assert!(prepare_sources_yaml(&yaml).is_ok());
    }

    #[test]
    fn radio_only_target_accepts_subsonic_and_iptv_outputs() {
        let outputs = "          - type: xtream\n          - type: m3u\n          - type: subsonic\n";
        let yaml = sources_yaml(MUSIC_RADIO_INPUT, "radioin", outputs, "radio-target");
        assert!(prepare_sources_yaml(&yaml).is_ok());
    }

    #[test]
    fn two_subsonic_outputs_are_rejected_with_the_exact_message() {
        let outputs = "          - type: subsonic\n          - type: subsonic\n";
        let yaml = sources_yaml(MUSIC_LIBRARY_INPUT, "musicin", outputs, "music-target");
        let err = prepare_sources_yaml(&yaml).unwrap_err().to_string();
        assert_eq!(err, "config target error: Multiple output formats with same type : music-target");
    }

    #[test]
    fn media_validation_names_a_video_only_subsonic_target_with_the_exact_message() {
        let target = ConfigTargetDto {
            name: "video-target".to_string(),
            output: vec![TargetOutputDto::Subsonic(crate::model::SubsonicTargetOutputDto {})],
            ..Default::default()
        };
        let err = validate_target_output_media(&target, &[InputType::Library]).unwrap_err().to_string();
        assert_eq!(
            err,
            "config target error: subsonic output requires a music input (music_library or music_radio): video-target"
        );
    }

    #[test]
    fn media_validation_names_multiple_subsonic_outputs_with_the_exact_message() {
        let subsonic = TargetOutputDto::Subsonic(crate::model::SubsonicTargetOutputDto {});
        let target = ConfigTargetDto {
            name: "music-target".to_string(),
            output: vec![subsonic.clone(), subsonic],
            ..Default::default()
        };
        let err = validate_target_output_media(&target, &[InputType::MusicLibrary]).unwrap_err().to_string();
        assert_eq!(err, "config target error: multiple subsonic outputs are not allowed on one target: music-target");
    }

    #[test]
    fn media_validation_accepts_a_radio_only_target_with_every_output_kind() {
        let target = ConfigTargetDto {
            name: "radio-target".to_string(),
            output: vec![
                TargetOutputDto::M3u(M3uTargetOutputDto::default()),
                TargetOutputDto::Subsonic(crate::model::SubsonicTargetOutputDto {}),
            ],
            ..Default::default()
        };
        assert!(validate_target_output_media(&target, &[InputType::MusicRadio]).is_ok());
        assert!(validate_target_output_media(&target, &[InputType::MusicLibrary]).is_err());
    }

    fn check_epg_sources(epg_sources: &str, input_source: &str) -> Result<SourcesConfigDto, TuliproxError> {
        prepare_sources_yaml(&format!(
            "epg_sources:\n{epg_sources}\ninputs:\n  - name: tv\n    type: m3u\n    url: http://example.invalid/tv.m3u\n    epg:\n      sources:\n        - {input_source}\nsources: []\n"
        ))
    }

    #[test]
    fn named_epg_sources_are_checked_before_a_save() {
        let guide = "  - {name: guide, url: 'http://example.invalid/guide.xml'}";
        let sources = check_epg_sources(guide, "{source: guide, priority: 1}").expect("a known link is valid");
        assert_eq!(sources.epg_sources.unwrap()[0].name, "guide");

        for (epg_sources, input_source, expected) in [
            (guide.to_string(), "{source: other}", "Input 'tv': "),
            (
                format!("{guide}\n  - {{name: ' guide ', url: 'http://b.invalid/x.xml'}}"),
                "{source: guide}",
                "unique: guide",
            ),
            ("  - {name: guide, url: Auto}".to_string(), "{url: auto}", "url: auto needs the name of an input"),
            (
                "  - {name: guide, url: auto, input: other}".to_string(),
                "{source: guide}",
                "input 'other' is not defined",
            ),
            (
                "  - {name: guide, url: 'http://b.invalid/x.xml', input: tv}".to_string(),
                "{source: guide}",
                "only possible with url: auto",
            ),
            ("  - {name: ' ', url: 'http://b.invalid/x.xml'}".to_string(), "{url: auto}", "has no name"),
            ("  - {name: guide, url: ''}".to_string(), "{source: guide}", "url is empty"),
            ("  - {name: guide, url: 'provider://none/x.xml'}".to_string(), "{source: guide}", "none is not defined"),
            (
                "  - {name: guide, url: 'http://b.invalid/x.xml', cache_duration: soon}".to_string(),
                "{source: guide}",
                "'guide': ",
            ),
        ] {
            let err = check_epg_sources(&epg_sources, input_source).expect_err(expected).to_string();
            assert!(err.contains(expected), "{expected}: {err}");
        }
    }

    #[test]
    fn only_a_linked_auto_source_needs_an_address() {
        let sources = |link: &str| -> SourcesConfigDto {
            let yaml = format!(
                "epg_sources: [{{name: guide, url: auto, input: other}}]\ninputs:\n  - {{name: tv, type: m3u, url: \
                 'http://tv.invalid/tv.m3u', epg: {{sources: [{link}]}}}}\n  - {{name: other, type: xtream, url: \
                 'http://b.invalid'}}\nsources: []\n"
            );
            crate::utils::yaml_from_str(&yaml).expect("sources")
        };
        let mut unused = sources("");
        unused.resolve_auto_epg_sources().expect("nobody needs the address");
        assert_eq!(unused.epg_sources.as_ref().expect("entries")[0].t_url, None);
        let err = sources("{source: guide}").resolve_auto_epg_sources().expect_err("no credentials").to_string();
        assert!(err.contains("EPG source 'guide'"), "{err}");
    }
}
