use crate::{
    defaults::{
        default_as_true, default_media_server_catalog_page_size, default_media_server_catalog_request_delay_ms,
        is_default_media_server_catalog_page_size, is_default_media_server_catalog_request_delay_ms, is_false, is_true,
    },
    error::TuliproxError,
    utils::{deserialize_as_option_string, get_trimmed_string, is_blank_optional_string, is_non_blank_optional_string},
};
use std::sync::Arc;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MediaServerCatalogConfigDto {
    #[serde(
        default = "default_media_server_catalog_page_size",
        skip_serializing_if = "is_default_media_server_catalog_page_size"
    )]
    pub page_size: u16,
    #[serde(
        default = "default_media_server_catalog_request_delay_ms",
        skip_serializing_if = "is_default_media_server_catalog_request_delay_ms"
    )]
    pub request_delay_ms: u64,
    #[serde(default = "default_as_true", skip_serializing_if = "is_true")]
    pub include_media_sources: bool,
}

impl Default for MediaServerCatalogConfigDto {
    fn default() -> Self {
        Self {
            page_size: default_media_server_catalog_page_size(),
            request_delay_ms: default_media_server_catalog_request_delay_ms(),
            include_media_sources: default_as_true(),
        }
    }
}

impl MediaServerCatalogConfigDto {
    pub fn is_default(&self) -> bool { self == &Self::default() }

    pub fn prepare(&self, input_name: &Arc<str>) -> Result<(), TuliproxError> {
        if self.page_size == 0 {
            return Err(TuliproxError::ConfigInput(format!(
                "media server catalog page_size must be greater than zero (input: {input_name})"
            )));
        }
        Ok(())
    }
}

#[derive(Debug, Copy, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MediaServerLibraryKind {
    Movies,
    #[serde(alias = "shows", alias = "series")]
    TvShows,
    Unsupported,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MediaServerLibrarySelectorDetailsDto {
    #[serde(
        default,
        deserialize_with = "deserialize_as_option_string",
        skip_serializing_if = "is_blank_optional_string"
    )]
    pub id: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_as_option_string",
        skip_serializing_if = "is_blank_optional_string"
    )]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<MediaServerLibraryKind>,
}

impl MediaServerLibrarySelectorDetailsDto {
    fn prepare(&mut self) {
        self.id = get_trimmed_string(self.id.as_deref());
        self.key = get_trimmed_string(self.key.as_deref());
        self.name = get_trimmed_string(self.name.as_deref());
    }

    fn is_empty(&self) -> bool {
        self.id.as_ref().is_none_or(|s| s.trim().is_empty())
            && self.key.as_ref().is_none_or(|s| s.trim().is_empty())
            && self.name.as_ref().is_none_or(|s| s.trim().is_empty())
            && self.kind.is_none()
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum MediaServerLibrarySelector {
    Name(String),
    Detailed(MediaServerLibrarySelectorDetailsDto),
}

impl MediaServerLibrarySelector {
    fn prepare(&mut self) {
        match self {
            Self::Name(name) => *name = name.trim().to_string(),
            Self::Detailed(details) => details.prepare(),
        }
    }

    pub fn is_empty(&self) -> bool {
        match self {
            Self::Name(name) => name.trim().is_empty(),
            Self::Detailed(details) => details.is_empty(),
        }
    }
}

/// Places the members of matching media server collections into their own playlist group
/// instead of the group of their library.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MediaServerCollectionGroupDto {
    /// Regular expression matched against the collection title.
    pub pattern: String,
    /// Group name for the members. `$1`, `$2` and `${name}` refer to captures of `pattern`.
    /// Without it the collection title is the group name.
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub group: Option<String>,
}

impl MediaServerCollectionGroupDto {
    fn normalize(&mut self) {
        self.pattern = self.pattern.trim().to_string();
        self.group = get_trimmed_string(self.group.as_deref());
    }

    fn validate(&self, input_name: &Arc<str>) -> Result<(), TuliproxError> {
        if self.pattern.is_empty() {
            return Err(TuliproxError::ConfigInput(format!(
                "media_server collection_groups pattern must not be empty (input: {input_name})"
            )));
        }
        if let Err(err) = crate::model::REGEX_CACHE.get_or_compile(&self.pattern) {
            return Err(TuliproxError::ConfigInput(format!(
                "media_server collection_groups pattern is not a valid regular expression: {err} (input: {input_name})"
            )));
        }
        Ok(())
    }

    /// The group name for a collection titled `title`, or `None` when the title does not
    /// match `pattern` or the resolved name is blank.
    pub fn resolve_group(&self, title: &str) -> Option<String> {
        let regex = crate::model::REGEX_CACHE.get_or_compile(&self.pattern).ok()?;
        let captures = regex.captures(title)?;
        let group = match self.group.as_deref() {
            Some(template) => {
                let mut expanded = String::new();
                captures.expand(template, &mut expanded);
                expanded
            }
            None => title.to_string(),
        };
        get_trimmed_string(Some(group.as_str()))
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MediaServerInputConfigDto {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub libraries: Vec<MediaServerLibrarySelector>,
    #[serde(default, skip_serializing_if = "MediaServerCatalogConfigDto::is_default")]
    pub catalog: MediaServerCatalogConfigDto,
    /// Plex only: collections whose members get their own playlist group. The first matching
    /// rule in list order decides the group of an item.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub collection_groups: Vec<MediaServerCollectionGroupDto>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub token: Option<String>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub user_id: Option<String>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub account_token: Option<String>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub server_id: Option<String>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub server_name: Option<String>,
    #[serde(default = "default_as_true", skip_serializing_if = "is_true")]
    pub prefer_https: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub allow_relay: bool,
}

impl Default for MediaServerInputConfigDto {
    fn default() -> Self {
        Self {
            libraries: Vec::new(),
            catalog: MediaServerCatalogConfigDto::default(),
            collection_groups: Vec::new(),
            token: None,
            api_key: None,
            user_id: None,
            account_token: None,
            server_id: None,
            server_name: None,
            prefer_https: default_as_true(),
            allow_relay: false,
        }
    }
}

impl MediaServerInputConfigDto {
    pub fn normalize(&mut self) {
        self.token = get_trimmed_string(self.token.as_deref());
        self.api_key = get_trimmed_string(self.api_key.as_deref());
        self.user_id = get_trimmed_string(self.user_id.as_deref());
        self.account_token = get_trimmed_string(self.account_token.as_deref());
        self.server_id = get_trimmed_string(self.server_id.as_deref());
        self.server_name = get_trimmed_string(self.server_name.as_deref());

        for library in &mut self.libraries {
            library.prepare();
        }
        for rule in &mut self.collection_groups {
            rule.normalize();
        }
    }

    pub fn prepare(&mut self, input_name: &Arc<str>) -> Result<(), TuliproxError> {
        self.normalize();
        self.catalog.prepare(input_name)?;
        for rule in &self.collection_groups {
            rule.validate(input_name)?;
        }

        if self.libraries.iter().any(MediaServerLibrarySelector::is_empty) {
            return Err(TuliproxError::ConfigInput(format!(
                "media_server library selectors must not be empty (input: {input_name})"
            )));
        }
        Ok(())
    }

    pub fn has_any_emby_jellyfin_auth(&self) -> bool {
        is_non_blank_optional_string(&self.token) || is_non_blank_optional_string(&self.api_key)
    }

    pub fn has_any_plex_token(&self) -> bool {
        is_non_blank_optional_string(&self.account_token) || is_non_blank_optional_string(&self.token)
    }

    pub fn has_plex_server_selector(&self) -> bool {
        is_non_blank_optional_string(&self.server_id) || is_non_blank_optional_string(&self.server_name)
    }
}

#[cfg(test)]
mod tests;
