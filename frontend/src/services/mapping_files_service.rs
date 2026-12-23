use crate::{
    error::{Error, ErrorInfo},
    services::{get_base_href, request_get, request_post_raw, request_put_raw, Encoding, RawResponse},
};
use shared::{
    model::{
        MappingFileCheckDto, MappingFileCheckResultDto, MappingFileDto, MappingFileErrorDto, MappingFileSaveDto,
        MappingFileSavedDto,
    },
    utils::{concat_path_leading_slash, percent_encode_unreserved},
};

/// Result of checking one mapping file text; the failure answers keep their DTO.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MappingCheckOutcome {
    Valid,
    /// The text is invalid; carries the server error with line and column.
    Invalid(MappingFileErrorDto),
    /// The file changed on disk since the hash was read; carries the current hash.
    Conflict(MappingFileErrorDto),
}

/// Result of saving one mapping file; the failure answers keep their DTO.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MappingSaveOutcome {
    Saved(MappingFileSavedDto),
    /// The text is invalid; carries the server error with line and column.
    Invalid(MappingFileErrorDto),
    /// The file changed on disk since the hash was read; carries the current hash.
    Conflict(MappingFileErrorDto),
}

fn error_message(body: &str) -> String {
    serde_json::from_str::<ErrorInfo>(body).map_or_else(|_| body.trim().to_string(), |info| info.error)
}

/// The error DTO of a failure body, with the raw text as the message when the body is no DTO.
fn error_dto(body: &str, fallback: &str) -> MappingFileErrorDto {
    if let Ok(dto) = serde_json::from_str::<MappingFileErrorDto>(body) {
        return dto;
    }
    let message = error_message(body);
    MappingFileErrorDto {
        error: if message.is_empty() { fallback.to_string() } else { message },
        ..MappingFileErrorDto::default()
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
fn check_outcome(response: &RawResponse) -> Result<MappingCheckOutcome, Error> {
    let body = response.body.as_str();
    match response.status {
        200 => {
            let result: MappingFileCheckResultDto = serde_json::from_str(body).map_err(|_| Error::DeserializeError)?;
            if result.valid {
                Ok(MappingCheckOutcome::Valid)
            } else {
                Err(Error::DeserializeError)
            }
        }
        400 => Ok(MappingCheckOutcome::Invalid(error_dto(body, "400"))),
        409 => Ok(MappingCheckOutcome::Conflict(error_dto(body, "409"))),
        _ => Err(status_error(response)),
    }
}

/// Maps the answer of the save route to its outcome; statuses outside the contract become errors.
fn save_outcome(response: &RawResponse) -> Result<MappingSaveOutcome, Error> {
    let body = response.body.as_str();
    match response.status {
        200 => {
            let saved: MappingFileSavedDto = serde_json::from_str(body).map_err(|_| Error::DeserializeError)?;
            Ok(MappingSaveOutcome::Saved(saved))
        }
        400 => Ok(MappingSaveOutcome::Invalid(error_dto(body, "400"))),
        409 => Ok(MappingSaveOutcome::Conflict(error_dto(body, "409"))),
        _ => Err(status_error(response)),
    }
}

#[derive(Default)]
pub struct MappingFilesService;

impl MappingFilesService {
    pub fn new() -> Self { Self }

    fn collection_url_from_base(base_href: &str) -> String {
        concat_path_leading_slash(base_href.trim_end_matches('/'), "api/v1/config/mapping-files")
    }

    fn collection_url() -> String { Self::collection_url_from_base(&get_base_href()) }

    fn check_url_from_base(base_href: &str) -> String {
        concat_path_leading_slash(&Self::collection_url_from_base(base_href), "check")
    }

    fn check_url() -> String { Self::check_url_from_base(&get_base_href()) }

    /// The file URL with every path segment of `name` percent-encoded; the slash
    /// between segments of a subdirectory name stays a separator.
    fn file_url_from_base(base_href: &str, name: &str) -> String {
        let encoded = name.split('/').map(percent_encode_unreserved).collect::<Vec<_>>().join("/");
        concat_path_leading_slash(&Self::collection_url_from_base(base_href), &encoded)
    }

    fn file_url(name: &str) -> String { Self::file_url_from_base(&get_base_href(), name) }

    /// The mapping files in merge order, with raw text, hash and mapping ids.
    pub async fn list_files() -> Result<Vec<MappingFileDto>, Error> {
        request_get::<Vec<MappingFileDto>>(&Self::collection_url(), None, Some(Encoding::Json))
            .await?
            .ok_or(Error::NotFound)
    }

    /// Validates `text` as the new content of `name` without writing. `hash` is the content hash
    /// the caller read; when given, a changed file answers `Conflict` instead of a validation.
    pub async fn check(name: &str, text: &str, hash: Option<&str>) -> Result<MappingCheckOutcome, Error> {
        let dto =
            MappingFileCheckDto { name: name.to_string(), text: text.to_string(), hash: hash.map(str::to_string) };
        let response = request_post_raw(&Self::check_url(), dto).await?;
        check_outcome(&response)
    }

    /// Writes `text` as the new content of `name`, guarded by the hash the caller read.
    pub async fn save(name: &str, text: &str, hash: &str) -> Result<MappingSaveOutcome, Error> {
        let dto = MappingFileSaveDto { text: text.to_string(), hash: hash.to_string() };
        let response = request_put_raw(&Self::file_url(name), dto).await?;
        save_outcome(&response)
    }
}

#[cfg(test)]
mod tests {
    use super::{check_outcome, save_outcome, MappingFilesService};
    use crate::services::{MappingCheckOutcome, MappingSaveOutcome, RawResponse};
    use shared::model::{MappingFileErrorDto, MappingFileSavedDto};

    fn raw(status: u16, body: &str) -> RawResponse { RawResponse { status, body: body.to_string() } }

    fn dto(error: &str, line: Option<usize>, column: Option<usize>) -> MappingFileErrorDto {
        MappingFileErrorDto { error: error.to_string(), line, column, ..MappingFileErrorDto::default() }
    }

    #[test]
    fn urls_point_at_the_collection_check_and_file_routes() {
        assert_eq!(MappingFilesService::collection_url_from_base(""), "/api/v1/config/mapping-files");
        assert_eq!(MappingFilesService::check_url_from_base(""), "/api/v1/config/mapping-files/check");
        assert_eq!(MappingFilesService::file_url_from_base("", "a.yml"), "/api/v1/config/mapping-files/a.yml");
        assert_eq!(MappingFilesService::check_url_from_base("/ui"), "/ui/api/v1/config/mapping-files/check");
    }

    #[test]
    fn file_url_encodes_every_segment_and_keeps_the_separator() {
        assert_eq!(
            MappingFilesService::file_url_from_base("", "a b#1.yml"),
            "/api/v1/config/mapping-files/a%20b%231.yml"
        );
        assert_eq!(MappingFilesService::file_url_from_base("", "sub/a.yml"), "/api/v1/config/mapping-files/sub/a.yml");
        assert_eq!(
            MappingFilesService::file_url_from_base("", "sub dir/a#b.yml"),
            "/api/v1/config/mapping-files/sub%20dir/a%23b.yml"
        );
    }

    #[test]
    fn check_outcome_keeps_the_error_dto_on_400_and_409() {
        let invalid = check_outcome(&raw(400, r#"{"error":"bad yaml","file":"a.yml","line":3,"column":5}"#)).unwrap();
        let mut expected_invalid = dto("bad yaml", Some(3), Some(5));
        expected_invalid.file = Some("a.yml".to_string());
        assert_eq!(invalid, MappingCheckOutcome::Invalid(expected_invalid));

        let conflict_body = r#"{"error":"changed","file":"a.yml","hash":"abc123"}"#;
        let conflict = check_outcome(&raw(409, conflict_body)).unwrap();
        let mut expected = dto("changed", None, None);
        expected.file = Some("a.yml".to_string());
        expected.hash = Some("abc123".to_string());
        assert_eq!(conflict, MappingCheckOutcome::Conflict(expected));
    }

    #[test]
    fn check_outcome_accepts_only_a_valid_true_answer() {
        assert_eq!(check_outcome(&raw(200, r#"{"valid":true}"#)).unwrap(), MappingCheckOutcome::Valid);
        assert!(check_outcome(&raw(200, r#"{"valid":false}"#)).is_err());
        assert!(check_outcome(&raw(200, "not json")).is_err());
    }

    #[test]
    fn check_outcome_falls_back_to_the_raw_text_when_the_body_is_no_dto() {
        let outcome = check_outcome(&raw(400, "plain failure")).unwrap();
        assert_eq!(outcome, MappingCheckOutcome::Invalid(dto("plain failure", None, None)));
        let outcome = check_outcome(&raw(409, "")).unwrap();
        assert_eq!(outcome, MappingCheckOutcome::Conflict(dto("409", None, None)));
    }

    #[test]
    fn save_outcome_keeps_the_saved_dto_and_the_error_dtos() {
        let saved = save_outcome(&raw(200, r#"{"name":"a.yml","hash":"def456"}"#)).unwrap();
        assert_eq!(
            saved,
            MappingSaveOutcome::Saved(MappingFileSavedDto { name: "a.yml".to_string(), hash: "def456".to_string() })
        );

        let invalid = save_outcome(&raw(400, r#"{"error":"bad script","line":1,"column":8}"#)).unwrap();
        assert_eq!(invalid, MappingSaveOutcome::Invalid(dto("bad script", Some(1), Some(8))));

        let conflict = save_outcome(&raw(409, r#"{"error":"changed","hash":"abc123"}"#)).unwrap();
        let mut expected = dto("changed", None, None);
        expected.hash = Some("abc123".to_string());
        assert_eq!(conflict, MappingSaveOutcome::Conflict(expected));
    }

    #[test]
    fn outcomes_map_unexpected_statuses_to_errors() {
        assert!(matches!(check_outcome(&raw(404, "")), Err(crate::error::Error::NotFound)));
        assert!(matches!(check_outcome(&raw(403, "no")), Err(crate::error::Error::Forbidden(_))));
        assert!(matches!(save_outcome(&raw(500, "boom")), Err(crate::error::Error::InternalServerError(_))));
        assert!(matches!(save_outcome(&raw(418, "teapot")), Err(crate::error::Error::HttpResponse(_))));
    }
}
