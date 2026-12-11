use crate::{
    defaults::{default_as_true, is_false, is_true},
    model::{ClusterFlags, PluginRef},
};
use std::collections::BTreeSet;

#[derive(Default, Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ConfigTargetShareLiveStreams {
    #[serde(default, skip_serializing_if = "is_false")]
    pub hls: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub mpeg_ts: bool,
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum ConfigTargetShareLiveStreamsCompat {
    Legacy(bool),
    Structured(ConfigTargetShareLiveStreams),
}

fn deserialize_share_live_streams<'de, D>(deserializer: D) -> Result<ConfigTargetShareLiveStreams, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(match <ConfigTargetShareLiveStreamsCompat as serde::Deserialize>::deserialize(deserializer)? {
        ConfigTargetShareLiveStreamsCompat::Legacy(enabled) => {
            ConfigTargetShareLiveStreams { hls: false, mpeg_ts: enabled }
        }
        ConfigTargetShareLiveStreamsCompat::Structured(config) => config,
    })
}

impl ConfigTargetShareLiveStreams {
    pub fn is_empty(&self) -> bool { !self.hls && !self.mpeg_ts }
}

/// Which channels in the target's Xtream guide may show the viewer's movie edition.
/// An empty selection is off. Only the scalar `all` means the whole guide; `[all]` selects an ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogMovieMetadataScope {
    All,
    Channels(BTreeSet<String>),
}

impl Default for CatalogMovieMetadataScope {
    fn default() -> Self { Self::Channels(Default::default()) }
}

impl<T: Into<String>, const N: usize> From<[T; N]> for CatalogMovieMetadataScope {
    fn from(ids: [T; N]) -> Self { Self::Channels(ids.into_iter().map(Into::into).collect()) }
}

impl CatalogMovieMetadataScope {
    pub const fn selected_channels(&self) -> Option<&BTreeSet<String>> {
        match self {
            Self::All => None,
            Self::Channels(ids) => Some(ids),
        }
    }

    pub fn is_disabled(&self) -> bool { matches!(self, Self::Channels(ids) if ids.is_empty()) }

    pub fn covers(&self, published_id: &str) -> bool {
        match self {
            Self::All => true,
            Self::Channels(ids) => ids.contains(published_id),
        }
    }
}

impl serde::Serialize for CatalogMovieMetadataScope {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::All => serializer.serialize_str("all"),
            Self::Channels(ids) => ids.serialize(serializer),
        }
    }
}

impl<'de> serde::Deserialize<'de> for CatalogMovieMetadataScope {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::{self, value::SeqAccessDeserializer};
        struct ScopeVisitor;
        impl<'de> de::Visitor<'de> for ScopeVisitor {
            type Value = CatalogMovieMetadataScope;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("`all` or a list of published guide IDs")
            }
            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                match value {
                    "all" => Ok(Self::Value::All),
                    _ => Err(E::invalid_value(de::Unexpected::Str(value), &self)),
                }
            }
            fn visit_seq<A: de::SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
                serde::Deserialize::deserialize(SeqAccessDeserializer::new(seq)).map(Self::Value::Channels)
            }
        }
        deserializer.deserialize_any(ScopeVisitor)
    }
}

/// Controls EPG data emitted for a target.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct EpgOutputOptions {
    /// Clears a live channel EPG id that does not resolve to the processed EPG data.
    #[serde(default, skip_serializing_if = "is_false")]
    pub clear_invalid_ids: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub lowercase_ids: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub lowercase_xmltv_display_names: bool,
    /// Rewrites a playlist EPG id that matches a guide channel only case-insensitively to the
    /// guide's exact `<channel id>` spelling.
    #[serde(default = "default_as_true", skip_serializing_if = "is_true")]
    pub adopt_guide_id_case: bool,
    /// Xtream guide channel ID -> archive window in days. Only these channels use the VOD catalogue for replay.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub vod_catchup: std::collections::BTreeMap<String, std::num::NonZeroU16>,
    #[serde(default, skip_serializing_if = "CatalogMovieMetadataScope::is_disabled")]
    pub catalog_movie_metadata: CatalogMovieMetadataScope,
}

impl Default for EpgOutputOptions {
    fn default() -> Self {
        Self {
            clear_invalid_ids: false,
            lowercase_ids: false,
            lowercase_xmltv_display_names: false,
            adopt_guide_id_case: true,
            vod_catchup: Default::default(),
            catalog_movie_metadata: Default::default(),
        }
    }
}

impl EpgOutputOptions {
    /// A Live ID may use an ASCII-case alias only when the playlist keeps its own spelling.
    pub const fn allows_playlist_id_aliases(&self) -> bool { !self.adopt_guide_id_case && !self.lowercase_ids }

    fn validate_movie_guide_ids(&self) -> Result<(), crate::error::TuliproxError> {
        use crate::error::TuliproxError;

        let mut aliases = std::collections::BTreeMap::new();
        let catchup = self.vod_catchup.keys().map(|id| ("vod_catchup", id));
        let metadata = self.catalog_movie_metadata.selected_channels().into_iter().flatten();
        for (option, id) in catchup.chain(metadata.map(|id| ("catalog_movie_metadata", id))) {
            if id.is_empty() || id.trim() != id {
                return Err(TuliproxError::Config(format!(
                    "epg_output.{option}: expected a guide ID without surrounding whitespace, got {id:?}"
                )));
            }
            if self.lowercase_ids && id.bytes().any(|b| b.is_ascii_uppercase()) {
                return Err(TuliproxError::Config(format!(
                    "epg_output.{option}: use {:?} instead of {id:?} with lowercase_ids enabled",
                    id.to_ascii_lowercase()
                )));
            }
            if self.allows_playlist_id_aliases() {
                if let Some(other) = aliases.insert(id.to_ascii_lowercase(), id).filter(|other| *other != id) {
                    return Err(TuliproxError::Config(format!(
                        "epg_output.{option}: {other:?} and {id:?} match the same playlist ID with adopt_guide_id_case disabled"
                    )));
                }
            }
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        !self.clear_invalid_ids
            && !self.lowercase_ids
            && !self.lowercase_xmltv_display_names
            && self.adopt_guide_id_case
            && self.vod_catchup.is_empty()
            && self.catalog_movie_metadata.is_disabled()
    }
}

#[derive(Debug, Copy, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DeduplicateMatchBy {
    #[default]
    Caption,
    Name,
    Title,
    Tmdb,
    TmdbThenCaption,
}

/// Which member of a duplicate group survives. Spelled `best_quality`,
/// `first` or `plugin:<id>` in the config.
///
/// `Plugin` lets the plugin choose per group (`resolve-duplicates`); a group
/// it leaves undecided falls back to [`DeduplicateKeep::BestQuality`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum DeduplicateKeep {
    #[default]
    BestQuality,
    First,
    Plugin(PluginRef),
}

impl DeduplicateKeep {
    /// The plugin that decides, if the config names one.
    #[must_use]
    pub const fn plugin(&self) -> Option<&PluginRef> {
        match self {
            Self::Plugin(plugin) => Some(plugin),
            Self::BestQuality | Self::First => None,
        }
    }
}

impl std::fmt::Display for DeduplicateKeep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BestQuality => f.write_str("best_quality"),
            Self::First => f.write_str("first"),
            Self::Plugin(plugin) => write!(f, "{plugin}"),
        }
    }
}

impl serde::Serialize for DeduplicateKeep {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> { serializer.collect_str(self) }
}

impl<'de> serde::Deserialize<'de> for DeduplicateKeep {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = <String as serde::Deserialize>::deserialize(deserializer)?;
        match value.trim() {
            "best_quality" => Ok(Self::BestQuality),
            "first" => Ok(Self::First),
            other if other.starts_with("plugin:") => other.parse().map(Self::Plugin).map_err(serde::de::Error::custom),
            other => Err(serde::de::Error::custom(format!(
                "unknown deduplicate keep `{other}`, expected best_quality, first or plugin:<id>"
            ))),
        }
    }
}

/// Quality-aware duplicate removal: channels with the same normalized match
/// value (quality tokens stripped) collapse to a single entry.
///
/// Matching by caption, name, or title operates target-wide across each cluster,
/// whereas TMDB modes (`tmdb` and `tmdb_then_caption`) are scoped to individual
/// playlist groups.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DeduplicateConfig {
    #[serde(default)]
    pub match_by: DeduplicateMatchBy,
    #[serde(default)]
    pub keep: DeduplicateKeep,
    /// Normalize accented characters in match keys ("Café HD" matches "Cafe FHD").
    #[serde(default)]
    pub match_as_ascii: bool,
}

#[derive(Default, Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ConfigTargetOptions {
    #[serde(default, skip_serializing_if = "is_false")]
    pub ignore_logo: bool,
    #[serde(
        default,
        deserialize_with = "deserialize_share_live_streams",
        skip_serializing_if = "ConfigTargetShareLiveStreams::is_empty"
    )]
    pub share_live_streams: ConfigTargetShareLiveStreams,
    #[serde(default, skip_serializing_if = "is_false")]
    pub remove_duplicates: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deduplicate: Option<DeduplicateConfig>,
    #[serde(default, skip_serializing_if = "EpgOutputOptions::is_empty")]
    pub epg_output: EpgOutputOptions,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub force_redirect: Option<ClusterFlags>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failover_groups: Option<super::failover_groups::FailoverGroupsTargetConfig>,
}

impl ConfigTargetOptions {
    pub fn is_empty(&self) -> bool {
        !self.ignore_logo
            && self.share_live_streams.is_empty()
            && !self.remove_duplicates
            && self.deduplicate.is_none()
            && self.epg_output.is_empty()
            && self.force_redirect.is_none_or(|f| f.has_full_flags() || f.is_empty())
            && self.failover_groups.is_none()
    }

    pub fn prepare(&mut self) -> Result<(), crate::error::TuliproxError> { self.epg_output.validate_movie_guide_ids() }

    pub const fn lowercase_epg_ids(&self) -> bool { self.epg_output.lowercase_ids }

    pub const fn lowercase_xmltv_display_names(&self) -> bool { self.epg_output.lowercase_xmltv_display_names }

    pub const fn adopt_guide_epg_id_case(&self) -> bool { self.epg_output.adopt_guide_id_case }

    pub const fn clear_invalid_epg_ids(&self) -> bool { self.epg_output.clear_invalid_ids }

    pub fn share_live_hls_enabled(&self) -> bool { self.share_live_streams.hls }

    pub fn share_live_mpeg_ts_enabled(&self) -> bool { self.share_live_streams.mpeg_ts }

    pub fn share_live_any_enabled(&self) -> bool { self.share_live_hls_enabled() || self.share_live_mpeg_ts_enabled() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vod_catchup_validates_published_keys_and_only_rejects_ambiguous_aliases() {
        let mut options = ConfigTargetOptions::default();
        let days = std::num::NonZeroU16::new(7).unwrap();
        for invalid in ["", " ", " festival"] {
            options.epg_output.vod_catchup.insert(invalid.into(), days);
            assert!(options.prepare().unwrap_err().to_string().contains("vod_catchup"));
            options.epg_output.vod_catchup.clear();
        }
        options.epg_output.vod_catchup.insert("Festival.Mix".into(), days);
        options.epg_output.lowercase_ids = true;
        assert!(options.prepare().unwrap_err().to_string().contains("festival.mix"));
        options.epg_output.lowercase_ids = false;
        options.epg_output.vod_catchup.insert("festival.mix".into(), days);
        options.prepare().expect("distinct exact guide IDs");
        options.epg_output.adopt_guide_id_case = false;
        assert!(options.prepare().unwrap_err().to_string().contains("Festival.Mix"));
        options.epg_output.vod_catchup.remove("Festival.Mix");
        options.epg_output.lowercase_ids = true;
        options.epg_output.vod_catchup.insert("Été".into(), days);
        options.prepare().expect("lowercase_ids only folds ASCII");
    }

    #[test]
    fn catalog_movie_metadata_is_opt_in_and_shares_canonical_keys_not_archive_windows() {
        let empty = EpgOutputOptions::default();
        assert!(empty.is_empty());
        assert!(serde_json::to_value(empty).unwrap().get("catalog_movie_metadata").is_none());
        let mut options = ConfigTargetOptions {
            epg_output: serde_json::from_value(serde_json::json!({"catalog_movie_metadata": ["Festival.Mix"]}))
                .unwrap(),
            ..Default::default()
        };
        assert!(!options.epg_output.is_empty());
        assert!(options.epg_output.vod_catchup.is_empty());
        options.epg_output.adopt_guide_id_case = false;
        let days = 7u16.try_into().unwrap();
        options.epg_output.vod_catchup.insert("Festival.Mix".into(), days);
        options.prepare().expect("both options may use the same published ID");
        options.epg_output.catalog_movie_metadata = ["Festival.Mix", "festival.mix"].into();
        assert!(options.prepare().unwrap_err().to_string().contains("catalog_movie_metadata"));
    }

    #[test]
    fn catalog_movie_metadata_all_is_a_scope_not_a_reserved_channel_id() {
        use serde_json::json;
        for (yaml, expected, wire) in [
            ("all", CatalogMovieMetadataScope::All, json!({"catalog_movie_metadata": "all"})),
            ("[all]", ["all"].into(), json!({"catalog_movie_metadata": ["all"]})),
            ("[]", CatalogMovieMetadataScope::default(), json!({})),
        ] {
            let options: EpgOutputOptions = serde_saphyr::from_str(&format!("catalog_movie_metadata: {yaml}")).unwrap();
            assert_eq!(options.catalog_movie_metadata, expected);
            assert_eq!(options.is_empty(), yaml == "[]");
            assert!(options.vod_catchup.is_empty());
            let serialized = serde_saphyr::to_string(&options).unwrap();
            assert_eq!(serde_saphyr::from_str::<EpgOutputOptions>(&serialized).unwrap(), options);
            assert_eq!(serde_json::to_value(&options).unwrap(), wire);
            assert_eq!(serde_json::from_value::<EpgOutputOptions>(wire).unwrap(), options);
        }
        for invalid in ["true", "any", "null", "{all: null}"] {
            assert!(serde_saphyr::from_str::<EpgOutputOptions>(&format!("catalog_movie_metadata: {invalid}")).is_err());
        }
    }

    #[test]
    fn deduplicate_match_by_serde_roundtrip() {
        for (variant, expected_str) in [
            (DeduplicateMatchBy::Caption, "\"caption\""),
            (DeduplicateMatchBy::Name, "\"name\""),
            (DeduplicateMatchBy::Title, "\"title\""),
            (DeduplicateMatchBy::Tmdb, "\"tmdb\""),
            (DeduplicateMatchBy::TmdbThenCaption, "\"tmdb_then_caption\""),
        ] {
            let serialized = serde_json::to_string(&variant).expect("serialize");
            assert_eq!(serialized, expected_str);
            let deserialized: DeduplicateMatchBy = serde_json::from_str(&serialized).expect("deserialize");
            assert_eq!(deserialized, variant);
        }
    }
}
