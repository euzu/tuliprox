use crate::{
    defaults::{default_as_true, is_false, is_true},
    error::TuliproxError,
    foundation::{get_filter, Filter},
    model::{is_valid_plugin_id, InputType, PatternTemplate, Prepare, StrmExportStyle, TargetType, TraktConfigDto},
    utils::is_blank_optional_string,
};
use serde_json::{Map, Value};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct XtreamTargetOutputDto {
    #[serde(default = "default_as_true", skip_serializing_if = "is_true")]
    pub skip_live_direct_source: bool,
    #[serde(default = "default_as_true", skip_serializing_if = "is_true")]
    pub skip_video_direct_source: bool,
    #[serde(default = "default_as_true", skip_serializing_if = "is_true")]
    pub skip_series_direct_source: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trakt: Option<TraktConfigDto>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub filter: Option<String>,
    #[serde(skip)]
    pub t_filter: Option<Filter>,
}

impl Default for XtreamTargetOutputDto {
    fn default() -> Self {
        XtreamTargetOutputDto {
            skip_live_direct_source: default_as_true(),
            skip_video_direct_source: default_as_true(),
            skip_series_direct_source: default_as_true(),
            trakt: None,
            filter: None,
            t_filter: None,
        }
    }
}

impl XtreamTargetOutputDto {
    pub fn has_any_option(&self) -> bool {
        self.skip_live_direct_source
            || self.skip_video_direct_source
            || self.skip_series_direct_source
            || self.trakt.is_some()
            || self.filter.is_some()
    }
}

impl Prepare for XtreamTargetOutputDto {
    type Ctx<'a> = Option<&'a [PatternTemplate]>;

    fn prepare(&mut self, templates: Self::Ctx<'_>) -> Result<(), TuliproxError> {
        if let Some(raw_filter) = &self.filter {
            self.t_filter = Some(get_filter(raw_filter, templates)?);
        }
        if let Some(trakt) = &mut self.trakt {
            trakt.prepare()?;
        }
        Ok(())
    }
}

#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct M3uTargetOutputDto {
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub filename: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub include_type_in_url: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub mask_redirect_url: bool,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub filter: Option<String>,
    #[serde(skip)]
    pub t_filter: Option<Filter>,
}

impl M3uTargetOutputDto {
    pub fn has_any_option(&self) -> bool {
        self.filename.is_some() || self.include_type_in_url || self.mask_redirect_url || self.filter.is_some()
    }
}

impl Prepare for M3uTargetOutputDto {
    type Ctx<'a> = Option<&'a [PatternTemplate]>;

    fn prepare(&mut self, templates: Self::Ctx<'_>) -> Result<(), TuliproxError> {
        if let Some(raw_filter) = &self.filter {
            self.t_filter = Some(get_filter(raw_filter, templates)?);
        }
        Ok(())
    }
}

#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct StrmTargetOutputDto {
    pub directory: String,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub username: Option<String>,
    #[serde(default)]
    pub style: StrmExportStyle,
    #[serde(default, skip_serializing_if = "is_false")]
    pub flat: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub underscore_whitespace: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub cleanup: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strm_props: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub filter: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub add_quality_to_filename: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub use_metadata: bool,

    // New Fields for Metadata and Probe
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_probe_size_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_analyze_duration: Option<u64>,

    #[serde(skip)]
    pub t_filter: Option<Filter>,
}

impl Prepare for StrmTargetOutputDto {
    type Ctx<'a> = Option<&'a [PatternTemplate]>;

    fn prepare(&mut self, templates: Self::Ctx<'_>) -> Result<(), TuliproxError> {
        if let Some(raw_filter) = &self.filter {
            self.t_filter = Some(get_filter(raw_filter, templates)?);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HdHomeRunTargetOutputDto {
    pub device: String,
    pub username: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_output: Option<TargetType>,
}

impl Default for HdHomeRunTargetOutputDto {
    fn default() -> Self { Self { device: String::new(), username: String::new(), use_output: Some(TargetType::M3u) } }
}

/// A custom output format rendered by a plugin: `type: plugin` + `plugin: <id>`
/// (plan §18 Q6). The host applies `filter`, then streams the items through
/// the plugin's `begin-output -> render-batch… -> finish-output` into one file
/// in the target's storage directory.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PluginTargetOutputDto {
    /// Id of the plugin that renders this output.
    pub plugin: String,
    /// The plugin's `provides.output_format`. Optional: when set it must equal
    /// it, which is checked after plugin load.
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub format: Option<String>,
    /// File name in the target's storage directory (a bare name, no path);
    /// `<plugin>.out` when unset.
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub filename: Option<String>,
    /// The plugin's settings for this output only, as the plugin's
    /// `ui.output_form` schemas describe them. Handed to the plugin as
    /// `output-request.options` in key order.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub plugin_config: Map<String, Value>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub filter: Option<String>,
    #[serde(skip)]
    pub t_filter: Option<Filter>,
}

impl PluginTargetOutputDto {
    /// The file name this output writes, [`Self::filename`] or `<plugin>.out`.
    #[must_use]
    pub fn file_name(&self) -> String { self.filename.clone().unwrap_or_else(|| format!("{}.out", self.plugin)) }
}

impl Prepare for PluginTargetOutputDto {
    type Ctx<'a> = Option<&'a [PatternTemplate]>;

    fn prepare(&mut self, templates: Self::Ctx<'_>) -> Result<(), TuliproxError> {
        self.plugin = self.plugin.trim().to_string();
        if !is_valid_plugin_id(&self.plugin) {
            return Err(TuliproxError::ConfigTarget(format!(
                "plugin output requires a valid `plugin` id, got '{}'",
                self.plugin
            )));
        }
        self.format = self.format.take().map(|format| format.trim().to_string()).filter(|format| !format.is_empty());
        self.filename =
            self.filename.take().map(|filename| filename.trim().to_string()).filter(|filename| !filename.is_empty());
        if let Some(filename) = self.filename.as_deref() {
            if filename.starts_with('.') || filename.contains(['/', '\\', '\0']) {
                return Err(TuliproxError::ConfigTarget(format!(
                    "plugin output filename must be a plain file name inside the target directory, got '{filename}'"
                )));
            }
        }
        // A dot is the nesting separator of `plugin_options`, so a key holding one would be
        // indistinguishable from a nested property.
        if let Some(bad) = self
            .plugin_config
            .keys()
            .find(|key| key.trim().is_empty() || key.trim() != key.as_str() || key.contains('.'))
        {
            return Err(TuliproxError::ConfigTarget(format!(
                "plugin output of {} has an invalid plugin_config key '{bad}': no dots, no surrounding spaces",
                self.plugin
            )));
        }
        if let Some(raw_filter) = &self.filter {
            self.t_filter = Some(get_filter(raw_filter, templates)?);
        }
        Ok(())
    }
}

#[derive(
    Debug,
    Default,
    Copy,
    Clone,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    strum_macros::Display,
    strum_macros::EnumIter,
    strum_macros::EnumString,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase", ascii_case_insensitive)]
pub enum StremioStreamFormat {
    Hls,
    #[default]
    Ts,
}

impl StremioStreamFormat {
    pub const fn is_default(&self) -> bool { matches!(self, Self::Ts) }
}

#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct StremioTargetOutputDto {
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub logo: Option<String>,
    #[serde(default, skip_serializing_if = "StremioStreamFormat::is_default")]
    pub stream_format: StremioStreamFormat,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_output: Option<TargetType>,
}

impl Prepare for StremioTargetOutputDto {
    type Ctx<'a> = ();

    fn prepare(&mut self, _ctx: Self::Ctx<'_>) -> Result<(), TuliproxError> {
        fn trimmed(value: Option<String>) -> Option<String> {
            value.and_then(|text| {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            })
        }
        self.name = trimmed(self.name.take());
        self.description = trimmed(self.description.take());
        self.logo = trimmed(self.logo.take());
        Ok(())
    }
}

/// The `type: subsonic` output. A marker with no options: the target run
/// writes no playlist file for it, and the music APIs (Subsonic `/rest`,
/// the Web UI music API and the radio lists) serve this target's music
/// only when this output is present next to a music input.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SubsonicTargetOutputDto {}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields, tag = "type", rename_all = "lowercase")]
pub enum TargetOutputDto {
    Xtream(XtreamTargetOutputDto),
    M3u(M3uTargetOutputDto),
    Strm(StrmTargetOutputDto),
    HdHomeRun(HdHomeRunTargetOutputDto),
    Plugin(PluginTargetOutputDto),
    Subsonic(SubsonicTargetOutputDto),
    Stremio(StremioTargetOutputDto),
}

/// Why a target's outputs do not fit its inputs. One rule for the config
/// validation, the source editor warning and the runtime music gate:
/// a `subsonic` output needs an input that feeds Subsonic, an IPTV output
/// needs an input that feeds IPTV, and at most one `subsonic` output may
/// sit on a target. Plugin outputs fit every target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputMediaViolation {
    /// A `subsonic` output without any `music_library` or `music_radio` input.
    SubsonicWithoutMusicInput,
    /// An IPTV output without an input that feeds IPTV: the target reads
    /// only `music_library` inputs, or no inputs at all.
    IptvOutputOnMusicOnly(TargetType),
    /// More than one `subsonic` output on one target.
    MultipleSubsonicOutputs,
}

/// The output/input media mismatch of one target, if any. IPTV outputs are
/// `xtream`, `m3u`, `strm` and `hdhomerun`; `plugin` outputs always fit.
/// `music_library` feeds Subsonic only, `music_radio` feeds both worlds,
/// and every other input feeds IPTV only (see [`InputType::feeds_subsonic`]
/// and [`InputType::feeds_iptv`]).
#[must_use]
pub fn output_media_violation(input_types: &[InputType], outputs: &[TargetOutputDto]) -> Option<OutputMediaViolation> {
    let subsonic_count = outputs.iter().filter(|output| matches!(output, TargetOutputDto::Subsonic(_))).count();
    if subsonic_count > 1 {
        return Some(OutputMediaViolation::MultipleSubsonicOutputs);
    }
    if subsonic_count == 1 && !input_types.iter().any(|input_type| input_type.feeds_subsonic()) {
        return Some(OutputMediaViolation::SubsonicWithoutMusicInput);
    }
    if !input_types.iter().any(|input_type| input_type.feeds_iptv()) {
        for output in outputs {
            let iptv_type = match output {
                TargetOutputDto::Xtream(_) => Some(TargetType::Xtream),
                TargetOutputDto::M3u(_) => Some(TargetType::M3u),
                TargetOutputDto::Strm(_) => Some(TargetType::Strm),
                TargetOutputDto::HdHomeRun(_) => Some(TargetType::HdHomeRun),
                TargetOutputDto::Stremio(_) => Some(TargetType::Stremio),
                TargetOutputDto::Plugin(_) | TargetOutputDto::Subsonic(_) => None,
            };
            if let Some(iptv_type) = iptv_type {
                return Some(OutputMediaViolation::IptvOutputOnMusicOnly(iptv_type));
            }
        }
    }
    None
}

impl Prepare for TargetOutputDto {
    type Ctx<'a> = Option<&'a [PatternTemplate]>;

    fn prepare(&mut self, templates: Self::Ctx<'_>) -> Result<(), TuliproxError> {
        match self {
            TargetOutputDto::Xtream(output) => output.prepare(templates),
            TargetOutputDto::M3u(output) => output.prepare(templates),
            TargetOutputDto::Strm(output) => output.prepare(templates),
            TargetOutputDto::HdHomeRun(_) => Ok(()),
            TargetOutputDto::Plugin(output) => output.prepare(templates),
            TargetOutputDto::Subsonic(_) => Ok(()),
            TargetOutputDto::Stremio(output) => output.prepare(()),
        }
    }
}

#[cfg(test)]
mod subsonic_output_tests {
    use super::*;
    use crate::model::{ConfigTargetDto, OutputMediaViolation};

    #[test]
    fn subsonic_shape_round_trips_in_json_and_yaml() {
        let dto: TargetOutputDto = serde_json::from_value(serde_json::json!({"type": "subsonic"})).unwrap();
        assert_eq!(dto, TargetOutputDto::Subsonic(SubsonicTargetOutputDto {}));
        let json = serde_json::to_value(&dto).unwrap();
        assert_eq!(json, serde_json::json!({"type": "subsonic"}));
        assert_eq!(serde_json::from_value::<TargetOutputDto>(json).unwrap(), dto);

        let yaml: TargetOutputDto = serde_saphyr::from_str("type: subsonic\n").unwrap();
        assert_eq!(yaml, dto);
        let rendered = serde_saphyr::to_string(&dto).unwrap();
        assert!(rendered.contains("type: subsonic"), "{rendered}");
        assert_eq!(serde_saphyr::from_str::<TargetOutputDto>(&rendered).unwrap(), dto);
    }

    #[test]
    fn subsonic_rejects_unknown_keys() {
        assert!(
            serde_json::from_value::<TargetOutputDto>(serde_json::json!({"type": "subsonic", "filter": "x"})).is_err()
        );
    }

    #[test]
    fn a_target_may_have_subsonic_alone_but_not_twice() {
        let mut alone: ConfigTargetDto =
            serde_json::from_value(serde_json::json!({"name": "music", "output": [{"type": "subsonic"}]})).unwrap();
        alone.prepare(1, None, None).unwrap();

        let mut twice: ConfigTargetDto = serde_json::from_value(
            serde_json::json!({"name": "music", "output": [{"type": "subsonic"}, {"type": "subsonic"}]}),
        )
        .unwrap();
        let err = twice.prepare(1, None, None).unwrap_err().to_string();
        assert_eq!(err, "config target error: Multiple output formats with same type : music");
    }

    #[test]
    fn media_violation_matrix() {
        let subsonic = TargetOutputDto::Subsonic(SubsonicTargetOutputDto {});
        let iptv_outputs: [(TargetOutputDto, TargetType); 5] = [
            (TargetOutputDto::Xtream(XtreamTargetOutputDto::default()), TargetType::Xtream),
            (TargetOutputDto::M3u(M3uTargetOutputDto::default()), TargetType::M3u),
            (TargetOutputDto::Strm(StrmTargetOutputDto::default()), TargetType::Strm),
            (TargetOutputDto::HdHomeRun(HdHomeRunTargetOutputDto::default()), TargetType::HdHomeRun),
            (TargetOutputDto::Stremio(StremioTargetOutputDto::default()), TargetType::Stremio),
        ];
        let plugin = TargetOutputDto::Plugin(PluginTargetOutputDto {
            plugin: "p1".to_string(),
            ..PluginTargetOutputDto::default()
        });
        let library_only = [InputType::MusicLibrary];
        let radio_only = [InputType::MusicRadio];
        let video_only = [InputType::Library];
        let provider_only = [InputType::Xtream];
        let mixed = [InputType::MusicLibrary, InputType::Xtream];
        let radio_and_library = [InputType::MusicRadio, InputType::MusicLibrary];
        let no_inputs: [InputType; 0] = [];

        // music_library feeds Subsonic only: no IPTV output fits.
        assert_eq!(output_media_violation(&library_only, std::slice::from_ref(&subsonic)), None);
        for (output, output_type) in &iptv_outputs {
            assert_eq!(
                output_media_violation(&library_only, std::slice::from_ref(output)),
                Some(OutputMediaViolation::IptvOutputOnMusicOnly(*output_type)),
                "{output_type:?} on library-only",
            );
        }
        assert_eq!(output_media_violation(&library_only, std::slice::from_ref(&plugin)), None);

        // music_radio feeds both: every output fits a radio-only target.
        assert_eq!(output_media_violation(&radio_only, std::slice::from_ref(&subsonic)), None);
        for (output, output_type) in &iptv_outputs {
            assert_eq!(
                output_media_violation(&radio_only, std::slice::from_ref(output)),
                None,
                "{output_type:?} on radio-only",
            );
        }
        assert_eq!(output_media_violation(&radio_only, std::slice::from_ref(&plugin)), None);
        assert_eq!(
            output_media_violation(&radio_only, &[subsonic.clone(), iptv_outputs[1].0.clone(), plugin.clone()],),
            None,
        );

        // Every other input feeds IPTV only: no subsonic output fits.
        for inputs in [&video_only, &provider_only] {
            assert_eq!(
                output_media_violation(inputs, std::slice::from_ref(&subsonic)),
                Some(OutputMediaViolation::SubsonicWithoutMusicInput),
                "{inputs:?} without a music input",
            );
            for (output, output_type) in &iptv_outputs {
                assert_eq!(
                    output_media_violation(inputs, std::slice::from_ref(output)),
                    None,
                    "{output_type:?} on {inputs:?}",
                );
            }
            assert_eq!(output_media_violation(inputs, std::slice::from_ref(&plugin)), None);
        }

        // Mixed inputs feed both worlds.
        for inputs in [&mixed, &radio_and_library] {
            assert_eq!(output_media_violation(inputs, std::slice::from_ref(&subsonic)), None, "{inputs:?}");
            for (output, output_type) in &iptv_outputs {
                assert_eq!(
                    output_media_violation(inputs, std::slice::from_ref(output)),
                    None,
                    "{output_type:?} on {inputs:?}",
                );
            }
        }
        assert_eq!(
            output_media_violation(&mixed, &[iptv_outputs[1].0.clone(), subsonic.clone(), plugin.clone()],),
            None,
        );

        // No inputs: only a plugin output fits.
        assert_eq!(
            output_media_violation(&no_inputs, std::slice::from_ref(&subsonic)),
            Some(OutputMediaViolation::SubsonicWithoutMusicInput),
        );
        for (output, output_type) in &iptv_outputs {
            assert_eq!(
                output_media_violation(&no_inputs, std::slice::from_ref(output)),
                Some(OutputMediaViolation::IptvOutputOnMusicOnly(*output_type)),
                "{output_type:?} without inputs",
            );
        }
        assert_eq!(output_media_violation(&no_inputs, std::slice::from_ref(&plugin)), None);

        // At most one subsonic output per target, checked before the media fit.
        assert_eq!(
            output_media_violation(&library_only, &[subsonic.clone(), subsonic.clone()]),
            Some(OutputMediaViolation::MultipleSubsonicOutputs),
        );
        assert_eq!(
            output_media_violation(&provider_only, &[subsonic.clone(), subsonic]),
            Some(OutputMediaViolation::MultipleSubsonicOutputs),
        );
    }
}

#[cfg(test)]
mod stremio_output_tests {
    use super::*;

    #[test]
    fn stremio_shape_round_trips_in_json_and_yaml() {
        let dto: TargetOutputDto = serde_json::from_value(serde_json::json!({"type": "stremio"})).unwrap();
        assert_eq!(dto, TargetOutputDto::Stremio(StremioTargetOutputDto::default()));
        if let TargetOutputDto::Stremio(output) = &dto {
            assert_eq!(output.stream_format, StremioStreamFormat::Ts);
        }
        let json = serde_json::to_value(&dto).unwrap();
        assert_eq!(json, serde_json::json!({"type": "stremio"}));
        assert_eq!(serde_json::from_value::<TargetOutputDto>(json.clone()).unwrap(), dto);

        let yaml: TargetOutputDto = serde_saphyr::from_str("type: stremio\n").unwrap();
        assert_eq!(yaml, dto);
        let rendered = serde_saphyr::to_string(&dto).unwrap();
        assert!(rendered.contains("type: stremio"), "{rendered}");
        assert!(!rendered.contains("stream_format"), "default stream_format must be omitted: {rendered}");
        assert_eq!(serde_saphyr::from_str::<TargetOutputDto>(&rendered).unwrap(), dto);

        let full: TargetOutputDto = serde_json::from_value(serde_json::json!({
            "type": "stremio", "name": "Sport", "description": "Desc", "logo": "https://example/logo.png",
            "stream_format": "hls", "use_output": "m3u"
        }))
        .unwrap();
        let json = serde_json::to_value(&full).unwrap();
        assert_eq!(json["stream_format"], "hls");
        assert_eq!(json["use_output"], "m3u");
        assert_eq!(serde_json::from_value::<TargetOutputDto>(json).unwrap(), full);
        let yaml_full: TargetOutputDto =
            serde_saphyr::from_str("type: stremio\nname: Sport\nstream_format: hls\nuse_output: xtream\n").unwrap();
        if let TargetOutputDto::Stremio(output) = yaml_full {
            assert_eq!(output.stream_format, StremioStreamFormat::Hls);
            assert_eq!(output.use_output, Some(TargetType::Xtream));
        }
    }

    #[test]
    fn stremio_rejects_unknown_keys() {
        assert!(serde_json::from_value::<TargetOutputDto>(serde_json::json!({"type": "stremio", "bogus": 1})).is_err());
    }

    #[test]
    fn stremio_prepare_trims_and_blanks_to_none() {
        let mut output = StremioTargetOutputDto {
            name: Some("  Sport  ".to_string()),
            description: Some("   ".to_string()),
            logo: Some(" https://example/logo.png ".to_string()),
            stream_format: StremioStreamFormat::Ts,
            use_output: Some(TargetType::M3u),
        };
        output.prepare(()).unwrap();
        assert_eq!(output.name.as_deref(), Some("Sport"));
        assert_eq!(output.description, None);
        assert_eq!(output.logo.as_deref(), Some("https://example/logo.png"));
        assert_eq!(output.stream_format, StremioStreamFormat::Ts);
    }

    #[test]
    fn stremio_stream_format_defaults_to_ts() {
        assert_eq!(StremioStreamFormat::default(), StremioStreamFormat::Ts);
        assert!(StremioStreamFormat::Ts.is_default());
        assert!(!StremioStreamFormat::Hls.is_default());
        assert_eq!(StremioStreamFormat::Ts.to_string(), "ts");
        assert_eq!("hls".parse::<StremioStreamFormat>().unwrap(), StremioStreamFormat::Hls);
    }
}

#[cfg(test)]
mod plugin_output_tests {
    use super::*;
    use crate::model::ConfigTargetDto;

    fn target(outputs: serde_json::Value) -> ConfigTargetDto {
        serde_json::from_value(serde_json::json!({"name": "t1", "output": outputs})).unwrap()
    }

    fn plugin_output(value: serde_json::Value) -> PluginTargetOutputDto {
        match serde_json::from_value::<TargetOutputDto>(value).unwrap() {
            TargetOutputDto::Plugin(output) => output,
            other => panic!("not a plugin output: {other:?}"),
        }
    }

    #[test]
    fn the_shape_round_trips_with_type_plugin() {
        let value = serde_json::json!({
            "type": "plugin", "plugin": "my-plugin", "format": "my-format", "filename": "out.txt",
            "plugin_config": {"b": "2", "a": 1, "flag": true}, "filter": "Group ~ \"News\""
        });
        let dto = plugin_output(value.clone());
        assert_eq!(dto.plugin, "my-plugin");
        assert_eq!(dto.plugin_config.len(), 3);
        assert_eq!(dto.plugin_config["b"], serde_json::json!("2"));
        assert_eq!(dto.plugin_config["flag"], serde_json::json!(true));
        assert_eq!(dto.plugin_config["a"], serde_json::json!(1), "values keep their type");

        let json = serde_json::to_value(TargetOutputDto::Plugin(dto.clone())).unwrap();
        assert_eq!(json["type"], "plugin");
        assert_eq!(serde_json::from_value::<TargetOutputDto>(json).unwrap(), TargetOutputDto::Plugin(dto));

        // Only `plugin` is required; the rest is not serialized when unset.
        let minimal = serde_json::to_value(TargetOutputDto::Plugin(plugin_output(
            serde_json::json!({"type": "plugin", "plugin": "my-plugin"}),
        )))
        .unwrap();
        assert_eq!(minimal, serde_json::json!({"type": "plugin", "plugin": "my-plugin"}));
    }

    #[test]
    fn yaml_unknown_keys_and_a_missing_plugin_are_rejected() {
        assert!(serde_json::from_value::<TargetOutputDto>(serde_json::json!({"type": "plugin"})).is_err());
        assert!(serde_json::from_value::<TargetOutputDto>(
            serde_json::json!({"type": "plugin", "plugin": "my-plugin", "directory": "x"})
        )
        .is_err());
    }

    #[test]
    fn prepare_checks_the_id_trims_and_validates_the_file_name() {
        let mut ok = plugin_output(serde_json::json!(
            {"type": "plugin", "plugin": " my-plugin ", "format": " ", "filename": " out.txt "}
        ));
        ok.prepare(None).unwrap();
        assert_eq!(ok.plugin, "my-plugin");
        assert_eq!(ok.format, None, "a blank format is no format");
        assert_eq!(ok.file_name(), "out.txt");

        let mut defaulted = plugin_output(serde_json::json!({"type": "plugin", "plugin": "my-plugin"}));
        defaulted.prepare(None).unwrap();
        assert_eq!(defaulted.file_name(), "my-plugin.out");

        for bad_id in ["", "X", "no way"] {
            let mut dto = plugin_output(serde_json::json!({"type": "plugin", "plugin": bad_id}));
            assert!(dto.prepare(None).is_err(), "{bad_id:?}");
        }
        for bad_name in ["../up.txt", "a/b.txt", "a\\b.txt", ".hidden"] {
            let mut dto =
                plugin_output(serde_json::json!({"type": "plugin", "plugin": "my-plugin", "filename": bad_name}));
            let err = dto.prepare(None).unwrap_err().to_string();
            assert!(err.contains("plain file name"), "{bad_name:?}: {err}");
        }
    }

    #[test]
    fn prepare_compiles_the_output_filter() {
        let mut dto = plugin_output(serde_json::json!(
            {"type": "plugin", "plugin": "my-plugin", "filter": "Group ~ \"News\""}
        ));
        dto.prepare(None).unwrap();
        assert!(dto.t_filter.is_some());
        let mut broken = plugin_output(serde_json::json!({"type": "plugin", "plugin": "my-plugin", "filter": "((("}));
        assert!(broken.prepare(None).is_err());
    }

    #[test]
    fn a_target_may_have_a_plugin_output_alone_but_not_two_for_one_file() {
        let mut alone = target(serde_json::json!([{"type": "plugin", "plugin": "my-plugin"}]));
        alone.prepare(1, None, None).unwrap();

        let mut two_files = target(serde_json::json!([
            {"type": "plugin", "plugin": "my-plugin"},
            {"type": "plugin", "plugin": "my-plugin", "filename": "second.out"},
        ]));
        two_files.prepare(1, None, None).unwrap();

        let mut clash = target(serde_json::json!([
            {"type": "plugin", "plugin": "my-plugin"},
            {"type": "plugin", "plugin": "my-plugin"},
        ]));
        let err = clash.prepare(1, None, None).unwrap_err().to_string();
        assert!(err.contains("same filename"), "{err}");
    }
}
