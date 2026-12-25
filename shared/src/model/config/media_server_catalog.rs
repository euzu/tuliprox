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

/// Moves the members of matching collections into their own playlist group.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MediaServerCollectionGroupDto {
    /// Regular expression matched against the title of the collection.
    pub pattern: String,
    /// Name of the group, `$1` and `${name}` insert captures of `pattern`. Without it the
    /// title of the collection is the name.
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub group: Option<String>,
}

impl MediaServerCollectionGroupDto {
    /// Why the pattern cannot be used; an empty text when it is blank.
    pub fn check_pattern(&self) -> Result<(), String> {
        if self.pattern.trim().is_empty() {
            return Err(String::new());
        }
        crate::model::REGEX_CACHE.get_or_compile(&self.pattern).map(|_| ()).map_err(|err| err.to_string())
    }

    /// The first capture that `group` names and `pattern` does not have.
    pub fn unknown_capture(&self) -> Option<&str> {
        let regex = crate::model::REGEX_CACHE.get_or_compile(&self.pattern).ok()?;
        capture_references(self.group.as_deref()?).find(|name| match name.parse::<usize>() {
            Ok(index) => index >= regex.captures_len(),
            Err(_) => !regex.capture_names().flatten().any(|known| known == *name),
        })
    }

    // The pattern stays as it is, spaces are part of a regular expression.
    fn normalize(&mut self) { self.group = get_trimmed_string(self.group.as_deref()); }

    fn validate(&self, input_name: &Arc<str>) -> Result<(), TuliproxError> {
        self.check_pattern().map_err(|reason| {
            let problem = if reason.is_empty() {
                "pattern must not be empty".to_string()
            } else {
                format!("invalid pattern '{}': {reason}", self.pattern)
            };
            TuliproxError::ConfigInput(format!("media_server.collection_groups: {problem} (input: {input_name})"))
        })?;
        self.unknown_capture().map_or(Ok(()), |name| {
            Err(TuliproxError::ConfigInput(format!(
                "media_server.collection_groups: pattern '{}' has no capture '{name}' for the group (input: {input_name})",
                self.pattern
            )))
        })
    }

    /// The group for a collection called `title`; `None` when the pattern does not match and
    /// a blank text when it matches but names no group.
    pub fn group_for(&self, title: &str) -> Option<String> {
        let regex = crate::model::REGEX_CACHE.get_or_compile(&self.pattern).ok()?;
        let captures = regex.captures(title)?;
        let Some(template) = self.group.as_deref() else {
            return Some(title.trim().to_string());
        };
        let mut group = String::new();
        captures.expand(template, &mut group);
        Some(group.trim().to_string())
    }
}

/// The captures a replacement text names, read the way `Captures::expand` does.
fn capture_references(template: &str) -> impl Iterator<Item = &str> {
    let mut rest = template;
    // Looked up once: a template may hold many braces that are never closed.
    let last_close = template.rfind('}');
    std::iter::from_fn(move || loop {
        rest = &rest[rest.find('$')? + 1..];
        if let Some(text) = rest.strip_prefix('$') {
            rest = text;
            continue;
        }
        let (name, tail) = if let Some(braced) = rest.strip_prefix('{') {
            // Without the closing brace the dollar sign is plain text.
            let start = template.len() - braced.len();
            let closed = last_close.is_some_and(|close| close >= start);
            let Some(reference) = closed.then(|| braced.split_once('}')).flatten() else { continue };
            reference
        } else {
            rest.split_at(rest.find(|c: char| !c.is_ascii_alphanumeric() && c != '_').unwrap_or(rest.len()))
        };
        rest = tail;
        if !name.is_empty() {
            return Some(name);
        }
    })
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MediaServerInputConfigDto {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub libraries: Vec<MediaServerLibrarySelector>,
    #[serde(default, skip_serializing_if = "MediaServerCatalogConfigDto::is_default")]
    pub catalog: MediaServerCatalogConfigDto,
    /// The first rule that matches the title of a collection decides.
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
        self.collection_groups.iter_mut().for_each(MediaServerCollectionGroupDto::normalize);
    }

    pub fn prepare(&mut self, input_name: &Arc<str>) -> Result<(), TuliproxError> {
        self.normalize();
        self.catalog.prepare(input_name)?;
        self.collection_groups.iter().try_for_each(|rule| rule.validate(input_name))?;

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
