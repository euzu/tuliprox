use crate::{
    error::{Error, ErrorInfo},
    services::{get_base_href, request_get, request_post_raw, request_put_raw, Encoding, RawResponse},
};
use shared::{
    model::{
        ConfigFileChangeDto, ConfigFileChangesDto, ConfigFileCheckDto, ConfigFileCheckResultDto, ConfigFileDto,
        ConfigFileErrorDto, ConfigFileSaveDto, ConfigFileSavedDto, MappingTestRequestDto, MappingTestResultDto,
    },
    utils::{concat_path_leading_slash, percent_encode_unreserved},
};

/// Result of checking one config file text; the failure answers keep their DTO.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigFileCheckOutcome {
    Valid,
    /// The text is invalid; carries the server error with line and column.
    Invalid(ConfigFileErrorDto),
    /// The file changed on disk since the hash was read; carries the current hash.
    Conflict(ConfigFileErrorDto),
}

/// Result of saving one config file; the failure answers keep their DTO.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigFileSaveOutcome {
    Saved(ConfigFileSavedDto),
    /// The text is invalid; carries the server error with line and column.
    Invalid(ConfigFileErrorDto),
    /// The file changed on disk since the hash was read; carries the current hash.
    Conflict(ConfigFileErrorDto),
}

/// Result of a request that creates, renames, deletes or moves; the refusal keeps the server message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigFileChangeOutcome {
    /// All files after the change, in load order.
    Changed(Vec<ConfigFileDto>),
    Refused(ConfigFileErrorDto),
}

/// Result of a mapping test run; the failure answers keep their message.
#[derive(Debug, Clone, PartialEq)]
pub enum MappingTestOutcome {
    Finished(MappingTestResultDto),
    /// The edited text is invalid; carries the server error with line and column.
    Invalid(ConfigFileErrorDto),
    /// Another test run is already running; carries the server message.
    Busy(String),
}

fn error_message(body: &str) -> String {
    serde_json::from_str::<ErrorInfo>(body).map_or_else(|_| body.trim().to_string(), |info| info.error)
}

/// The error DTO of a failure body, with the raw text as the message when the body is no DTO.
fn error_dto(body: &str, fallback: &str) -> ConfigFileErrorDto {
    if let Ok(dto) = serde_json::from_str::<ConfigFileErrorDto>(body) {
        return dto;
    }
    let message = error_message(body);
    ConfigFileErrorDto {
        error: if message.is_empty() { fallback.to_string() } else { message },
        ..ConfigFileErrorDto::default()
    }
}

fn status_error(response: &RawResponse) -> Error {
    let body = response.body.as_str();
    let message = error_message(body);
    match response.status {
        401 => Error::Unauthorized,
        403 => Error::Forbidden(if message.is_empty() { "Forbidden".to_string() } else { message }),
        404 => Error::NotFound,
        500 => {
            Error::InternalServerError(if message.is_empty() { "Internal Server Error".to_string() } else { message })
        }
        _ if message.is_empty() => Error::RequestError,
        _ => Error::HttpResponse(message),
    }
}

/// Maps the answer of the check route to its outcome; statuses outside the contract become errors.
fn check_outcome(response: &RawResponse) -> Result<ConfigFileCheckOutcome, Error> {
    let body = response.body.as_str();
    match response.status {
        200 => {
            let result: ConfigFileCheckResultDto = serde_json::from_str(body).map_err(|_| Error::DeserializeError)?;
            if result.valid {
                Ok(ConfigFileCheckOutcome::Valid)
            } else {
                Err(Error::DeserializeError)
            }
        }
        400 => Ok(ConfigFileCheckOutcome::Invalid(error_dto(body, "400"))),
        409 => Ok(ConfigFileCheckOutcome::Conflict(error_dto(body, "409"))),
        _ => Err(status_error(response)),
    }
}

/// Maps the answer of the test route to its outcome; statuses outside the contract become errors.
fn test_outcome(response: &RawResponse) -> Result<MappingTestOutcome, Error> {
    let body = response.body.as_str();
    match response.status {
        200 => {
            let result: MappingTestResultDto = serde_json::from_str(body).map_err(|_| Error::DeserializeError)?;
            Ok(MappingTestOutcome::Finished(result))
        }
        400 => Ok(MappingTestOutcome::Invalid(error_dto(body, "400"))),
        429 => {
            let message = error_message(body);
            Ok(MappingTestOutcome::Busy(if message.is_empty() { "429".to_string() } else { message }))
        }
        _ => Err(status_error(response)),
    }
}

/// Maps the answer of the save route to its outcome; statuses outside the contract become errors.
fn save_outcome(response: &RawResponse) -> Result<ConfigFileSaveOutcome, Error> {
    let body = response.body.as_str();
    match response.status {
        200 => {
            let saved: ConfigFileSavedDto = serde_json::from_str(body).map_err(|_| Error::DeserializeError)?;
            Ok(ConfigFileSaveOutcome::Saved(saved))
        }
        400 => Ok(ConfigFileSaveOutcome::Invalid(error_dto(body, "400"))),
        409 => Ok(ConfigFileSaveOutcome::Conflict(error_dto(body, "409"))),
        _ => Err(status_error(response)),
    }
}

/// Maps the answer of the changes route to its outcome; statuses outside the contract become errors.
fn change_outcome(response: &RawResponse) -> Result<ConfigFileChangeOutcome, Error> {
    let body = response.body.as_str();
    match response.status {
        200 => serde_json::from_str(body).map(ConfigFileChangeOutcome::Changed).map_err(|_| Error::DeserializeError),
        status @ (400 | 404 | 409) => Ok(ConfigFileChangeOutcome::Refused(error_dto(body, &status.to_string()))),
        _ => Err(status_error(response)),
    }
}

/// The set of config files a call or a page works with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigFilesKind {
    Mapping,
    Template,
}

impl ConfigFilesKind {
    fn collection_url(self, base_href: &str) -> String {
        let route = match self {
            Self::Mapping => "api/v1/config/mapping-files",
            Self::Template => "api/v1/config/template-files",
        };
        concat_path_leading_slash(base_href.trim_end_matches('/'), route)
    }

    fn check_url(self, base_href: &str) -> String {
        concat_path_leading_slash(&self.collection_url(base_href), "check")
    }

    fn test_url(self, base_href: &str) -> String { concat_path_leading_slash(&self.collection_url(base_href), "test") }

    /// The file URL with every path segment of `name` percent-encoded; the slash
    /// between segments of a subdirectory name stays a separator.
    fn file_url(self, base_href: &str, name: &str) -> String {
        let encoded = name.split('/').map(percent_encode_unreserved).collect::<Vec<_>>().join("/");
        concat_path_leading_slash(&self.collection_url(base_href), &encoded)
    }

    /// The files in merge order, with raw text, hash and the names they define.
    pub async fn list_files(self) -> Result<Vec<ConfigFileDto>, Error> {
        request_get::<Vec<ConfigFileDto>>(&self.collection_url(&get_base_href()), None, Some(Encoding::Json))
            .await?
            .ok_or(Error::NotFound)
    }

    /// Validates `text` as the new content of `name` without writing. `hash` is the content hash
    /// the caller read; when given, a changed file answers `Conflict` instead of a validation.
    pub async fn check(self, name: &str, text: &str, hash: Option<&str>) -> Result<ConfigFileCheckOutcome, Error> {
        let dto = ConfigFileCheckDto { name: name.to_string(), text: text.to_string(), hash: hash.map(str::to_string) };
        let response = request_post_raw(&self.check_url(&get_base_href()), dto).await?;
        check_outcome(&response)
    }

    /// Previews `text` as the new content of `name` on the stored playlist of `input_name`,
    /// without writing anything.
    pub async fn test_run(
        self,
        name: &str,
        text: &str,
        mapping_id: &str,
        input_name: &str,
        search: Option<&str>,
        limit: Option<usize>,
    ) -> Result<MappingTestOutcome, Error> {
        let dto = MappingTestRequestDto {
            name: name.to_string(),
            text: text.to_string(),
            mapping_id: mapping_id.to_string(),
            input_name: input_name.to_string(),
            search: search.map(str::trim).filter(|text| !text.is_empty()).map(str::to_string),
            limit,
        };
        let response = request_post_raw(&self.test_url(&get_base_href()), dto).await?;
        test_outcome(&response)
    }

    /// Applies all changes together or none. With `dry_run` they are only checked, and the answer
    /// shows the files as they would be.
    pub async fn change(
        self,
        changes: Vec<ConfigFileChangeDto>,
        dry_run: bool,
    ) -> Result<ConfigFileChangeOutcome, Error> {
        let url = concat_path_leading_slash(&self.collection_url(&get_base_href()), "changes");
        change_outcome(&request_post_raw(&url, ConfigFileChangesDto { changes, dry_run }).await?)
    }

    /// Writes `text` as the new content of `name`, guarded by the hash the caller read.
    pub async fn save(self, name: &str, text: &str, hash: &str) -> Result<ConfigFileSaveOutcome, Error> {
        let dto = ConfigFileSaveDto { text: text.to_string(), hash: hash.to_string() };
        let response = request_put_raw(&self.file_url(&get_base_href(), name), dto).await?;
        save_outcome(&response)
    }
}

#[cfg(test)]
mod tests {
    use super::{check_outcome, save_outcome, ConfigFilesKind};
    use crate::services::{ConfigFileCheckOutcome, ConfigFileSaveOutcome, RawResponse};
    use shared::model::{ConfigFileErrorDto, ConfigFileSavedDto};

    fn raw(status: u16, body: &str) -> RawResponse {
        RawResponse { status, body: body.to_string(), retry_after_secs: None }
    }

    fn dto(error: &str, line: Option<usize>, column: Option<usize>) -> ConfigFileErrorDto {
        ConfigFileErrorDto { error: error.to_string(), line, column, ..ConfigFileErrorDto::default() }
    }

    #[test]
    fn urls_point_at_the_collection_check_and_file_routes() {
        assert_eq!(ConfigFilesKind::Mapping.collection_url(""), "/api/v1/config/mapping-files");
        assert_eq!(ConfigFilesKind::Mapping.check_url(""), "/api/v1/config/mapping-files/check");
        assert_eq!(ConfigFilesKind::Mapping.file_url("", "a.yml"), "/api/v1/config/mapping-files/a.yml");
        assert_eq!(ConfigFilesKind::Mapping.check_url("/ui"), "/ui/api/v1/config/mapping-files/check");
    }

    #[test]
    fn file_url_encodes_every_segment_and_keeps_the_separator() {
        assert_eq!(ConfigFilesKind::Mapping.file_url("", "a b#1.yml"), "/api/v1/config/mapping-files/a%20b%231.yml");
        assert_eq!(ConfigFilesKind::Mapping.file_url("", "sub/a.yml"), "/api/v1/config/mapping-files/sub/a.yml");
        assert_eq!(
            ConfigFilesKind::Mapping.file_url("", "sub dir/a#b.yml"),
            "/api/v1/config/mapping-files/sub%20dir/a%23b.yml"
        );
    }

    #[test]
    fn check_outcome_keeps_the_error_dto_on_400_and_409() {
        let invalid = check_outcome(&raw(400, r#"{"error":"bad yaml","file":"a.yml","line":3,"column":5}"#)).unwrap();
        let mut expected_invalid = dto("bad yaml", Some(3), Some(5));
        expected_invalid.file = Some("a.yml".to_string());
        assert_eq!(invalid, ConfigFileCheckOutcome::Invalid(expected_invalid));

        let conflict_body = r#"{"error":"changed","file":"a.yml","hash":"abc123"}"#;
        let conflict = check_outcome(&raw(409, conflict_body)).unwrap();
        let mut expected = dto("changed", None, None);
        expected.file = Some("a.yml".to_string());
        expected.hash = Some("abc123".to_string());
        assert_eq!(conflict, ConfigFileCheckOutcome::Conflict(expected));
    }

    #[test]
    fn check_outcome_accepts_only_a_valid_true_answer() {
        assert_eq!(check_outcome(&raw(200, r#"{"valid":true}"#)).unwrap(), ConfigFileCheckOutcome::Valid);
        assert!(check_outcome(&raw(200, r#"{"valid":false}"#)).is_err());
        assert!(check_outcome(&raw(200, "not json")).is_err());
    }

    #[test]
    fn check_outcome_falls_back_to_the_raw_text_when_the_body_is_no_dto() {
        let outcome = check_outcome(&raw(400, "plain failure")).unwrap();
        assert_eq!(outcome, ConfigFileCheckOutcome::Invalid(dto("plain failure", None, None)));
        let outcome = check_outcome(&raw(409, "")).unwrap();
        assert_eq!(outcome, ConfigFileCheckOutcome::Conflict(dto("409", None, None)));
    }

    #[test]
    fn save_outcome_keeps_the_saved_dto_and_the_error_dtos() {
        let saved = save_outcome(&raw(200, r#"{"name":"a.yml","hash":"def456"}"#)).unwrap();
        assert_eq!(
            saved,
            ConfigFileSaveOutcome::Saved(ConfigFileSavedDto { name: "a.yml".to_string(), hash: "def456".to_string() })
        );

        let invalid = save_outcome(&raw(400, r#"{"error":"bad script","line":1,"column":8}"#)).unwrap();
        assert_eq!(invalid, ConfigFileSaveOutcome::Invalid(dto("bad script", Some(1), Some(8))));

        let conflict = save_outcome(&raw(409, r#"{"error":"changed","hash":"abc123"}"#)).unwrap();
        let mut expected = dto("changed", None, None);
        expected.hash = Some("abc123".to_string());
        assert_eq!(conflict, ConfigFileSaveOutcome::Conflict(expected));
    }

    #[test]
    fn outcomes_map_unexpected_statuses_to_errors() {
        assert!(matches!(check_outcome(&raw(404, "")), Err(crate::error::Error::NotFound)));
        assert!(matches!(check_outcome(&raw(403, "no")), Err(crate::error::Error::Forbidden(_))));
        assert!(matches!(save_outcome(&raw(500, "boom")), Err(crate::error::Error::InternalServerError(_))));
        assert!(matches!(save_outcome(&raw(418, "teapot")), Err(crate::error::Error::HttpResponse(_))));
    }

    #[test]
    fn templates_have_their_own_routes_and_both_kinds_share_one_entry() {
        assert_eq!(ConfigFilesKind::Template.collection_url(""), "/api/v1/config/template-files");
        assert_eq!(ConfigFilesKind::Template.check_url("/ui"), "/ui/api/v1/config/template-files/check");
        assert_eq!(
            ConfigFilesKind::Template.file_url("", "sub/t#1.yml"),
            "/api/v1/config/template-files/sub/t%231.yml"
        );
        for field in ["mapping_ids", "template_names"] {
            let body = format!(r#"{{"name":"a.yml","text":"","hash":"h","{field}":["one"]}}"#);
            let file: shared::model::ConfigFileDto = serde_json::from_str(&body).unwrap();
            assert_eq!(file.names, vec!["one".to_string()]);
        }
    }
}
