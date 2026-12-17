//! The subsonic-response envelope in JSON and XML.
//!
//! Handlers return one `serde_json::Value` payload. JSON wraps it as is.
//! XML converts the same model: scalars become attributes, objects become
//! child elements, arrays become repeated child elements. A `value` key
//! becomes the text of its element, so a genre renders as
//! `<genre songCount="1" albumCount="1">Rock</genre>`.

use super::params::SubsonicParams;
use axum::{
    http::header,
    response::{IntoResponse, Response},
};
use quick_xml::{
    events::{BytesStart, BytesText, Event},
    Writer,
};
use serde_json::{Map, Value};
use std::{fmt, io::Cursor};

pub const API_VERSION: &str = "1.16.1";
pub const SERVER_TYPE: &str = "tuliprox";
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");
const XMLNS: &str = "http://subsonic.org/restapi";

/// Keys that carry text content instead of an attribute when they sit
/// directly under an artistInfo, artistInfo2 or albumInfo element.
const TEXT_KEYS: &[&str] =
    &["biography", "musicBrainzId", "lastFmUrl", "smallImageUrl", "mediumImageUrl", "largeImageUrl", "notes"];
const TEXT_PARENTS: &[&str] = &["artistInfo", "artistInfo2", "albumInfo"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubsonicErrorCode {
    Generic = 0,
    MissingParameter = 10,
    WrongUsernameOrPassword = 40,
    AuthMechanismNotSupported = 42,
    MultipleAuthMechanisms = 43,
    InvalidApiKey = 44,
    NotAuthorized = 50,
    NotFound = 70,
    Conflict = 409,
}

impl SubsonicErrorCode {
    pub fn code(self) -> i32 { self as i32 }

    pub fn message(self) -> &'static str {
        match self {
            Self::Generic => "A generic error",
            Self::MissingParameter => "Required parameter is missing",
            Self::WrongUsernameOrPassword => "Wrong username or password",
            Self::AuthMechanismNotSupported => "Authentication mechanism not supported",
            Self::MultipleAuthMechanisms => "Multiple conflicting authentication mechanisms provided",
            Self::InvalidApiKey => "Invalid API key",
            Self::NotAuthorized => "User is not authorized for the given operation",
            Self::NotFound => "The requested data was not found",
            Self::Conflict => "The write was superseded by a newer save",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubsonicError {
    pub code: i32,
    pub message: String,
    pub help_url: Option<String>,
    /// Internal classification for in-process adapters: the wire
    /// stays the generic error, but the Web adapter answers 500
    /// instead of a validation failure.
    pub internal: bool,
}

impl SubsonicError {
    pub fn new(code: SubsonicErrorCode, message: impl Into<String>) -> Self {
        Self { code: code.code(), message: message.into(), help_url: None, internal: false }
    }

    /// A generic wire error classified as an internal failure for
    /// in-process adapters. Code and message match `generic`.
    pub fn internal_error() -> Self {
        Self { internal: true, ..Self::new(SubsonicErrorCode::Generic, "Internal server error") }
    }

    pub fn from_code(code: SubsonicErrorCode) -> Self { Self::new(code, code.message()) }

    pub fn generic(message: impl Into<String>) -> Self { Self::new(SubsonicErrorCode::Generic, message) }

    pub fn missing_parameter(name: &str) -> Self {
        Self::new(SubsonicErrorCode::MissingParameter, format!("Required parameter is missing: {name}"))
    }

    pub fn wrong_credentials() -> Self { Self::from_code(SubsonicErrorCode::WrongUsernameOrPassword) }

    pub fn invalid_api_key() -> Self { Self::from_code(SubsonicErrorCode::InvalidApiKey) }

    pub fn multiple_auth_mechanisms() -> Self { Self::from_code(SubsonicErrorCode::MultipleAuthMechanisms) }

    pub fn auth_mechanism_not_supported() -> Self { Self::from_code(SubsonicErrorCode::AuthMechanismNotSupported) }

    pub fn not_authorized() -> Self { Self::from_code(SubsonicErrorCode::NotAuthorized) }

    pub fn not_found() -> Self { Self::from_code(SubsonicErrorCode::NotFound) }

    pub fn conflict() -> Self { Self::from_code(SubsonicErrorCode::Conflict) }

    fn to_value(&self) -> Value {
        let mut error = Map::new();
        error.insert("code".to_string(), Value::from(self.code));
        error.insert("message".to_string(), Value::String(self.message.clone()));
        if let Some(help_url) = &self.help_url {
            error.insert("helpUrl".to_string(), Value::String(help_url.clone()));
        }
        Value::Object(error)
    }
}

impl fmt::Display for SubsonicError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "{}: {}", self.code, self.message) }
}

impl std::error::Error for SubsonicError {}

impl From<SubsonicErrorCode> for SubsonicError {
    fn from(code: SubsonicErrorCode) -> Self { Self::from_code(code) }
}

impl From<serde_json::Error> for SubsonicError {
    fn from(_err: serde_json::Error) -> Self { Self::from_code(SubsonicErrorCode::Generic) }
}

impl From<std::io::Error> for SubsonicError {
    fn from(_err: std::io::Error) -> Self { Self::from_code(SubsonicErrorCode::Generic) }
}

pub type SubsonicResult<T> = Result<T, SubsonicError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResponseFormat {
    Xml,
    Json,
    Jsonp,
}

impl ResponseFormat {
    fn from_params(params: &SubsonicParams) -> Self {
        match params.get("f").map(str::to_ascii_lowercase).as_deref() {
            Some("json") => Self::Json,
            Some("jsonp") => Self::Jsonp,
            _ => Self::Xml,
        }
    }
}

/// Builds the HTTP 200 envelope response for one handler result.
/// A missing or invalid JSONP callback only replaces an `Ok`
/// payload; an error keeps its own code as plain JSON.
pub fn respond(params: &SubsonicParams, result: SubsonicResult<Value>) -> Response {
    let format = ResponseFormat::from_params(params);
    match format {
        ResponseFormat::Json => json_response(&result_envelope(result), None),
        ResponseFormat::Xml => xml_response(&result_envelope(result)),
        ResponseFormat::Jsonp => match params.get("callback").filter(|callback| valid_callback(callback)) {
            Some(callback) => json_response(&result_envelope(result), Some(callback)),
            None => json_response(
                &match result {
                    Ok(_) => failure_envelope(&SubsonicError::missing_parameter("callback")),
                    Err(err) => failure_envelope(&err),
                },
                None,
            ),
        },
    }
}

fn result_envelope(result: SubsonicResult<Value>) -> Map<String, Value> {
    match result {
        Ok(payload) => success_envelope(payload),
        Err(err) => failure_envelope(&err),
    }
}

fn success_envelope(payload: Value) -> Map<String, Value> {
    let mut envelope = base_envelope("ok");
    if let Value::Object(fields) = payload {
        envelope.extend(fields);
    }
    envelope
}

fn failure_envelope(err: &SubsonicError) -> Map<String, Value> {
    let mut envelope = base_envelope("failed");
    envelope.insert("error".to_string(), err.to_value());
    envelope
}

fn base_envelope(status: &str) -> Map<String, Value> {
    let mut envelope = Map::new();
    envelope.insert("status".to_string(), Value::String(status.to_string()));
    envelope.insert("version".to_string(), Value::String(API_VERSION.to_string()));
    envelope.insert("type".to_string(), Value::String(SERVER_TYPE.to_string()));
    envelope.insert("serverVersion".to_string(), Value::String(SERVER_VERSION.to_string()));
    envelope.insert("openSubsonic".to_string(), Value::Bool(true));
    envelope
}

/// Envelope answers carry credentials in the URL, so a shared
/// cache must never store them.
const ENVELOPE_CACHE_CONTROL: &str = "private, no-store";

fn json_response(envelope: &Map<String, Value>, callback: Option<&str>) -> Response {
    let mut root = Map::new();
    root.insert("subsonic-response".to_string(), Value::Object(envelope.clone()));
    let json = serde_json::to_string(&Value::Object(root)).unwrap_or_default();
    match callback {
        Some(callback) => (
            [(header::CONTENT_TYPE, "application/javascript"), (header::CACHE_CONTROL, ENVELOPE_CACHE_CONTROL)],
            format!("{callback}({json})"),
        )
            .into_response(),
        None => ([(header::CONTENT_TYPE, "application/json"), (header::CACHE_CONTROL, ENVELOPE_CACHE_CONTROL)], json)
            .into_response(),
    }
}

fn xml_response(envelope: &Map<String, Value>) -> Response {
    let xml = render_xml(envelope).unwrap_or_default();
    ([(header::CONTENT_TYPE, "application/xml; charset=utf-8"), (header::CACHE_CONTROL, ENVELOPE_CACHE_CONTROL)], xml)
        .into_response()
}

/// Renders one envelope as XML with the subsonic-response root element.
pub fn render_xml(envelope: &Map<String, Value>) -> Result<String, std::io::Error> {
    let mut writer = Writer::new(Cursor::new(Vec::new()));
    let mut start = BytesStart::new("subsonic-response");
    start.push_attribute(("xmlns", XMLNS));
    let mut children: Vec<(&String, &Value)> = Vec::new();
    for (key, value) in envelope {
        if is_scalar(value) {
            start.push_attribute((key.as_str(), std::borrow::Cow::Owned(scalar_string(value))));
        } else if !value.is_null() {
            children.push((key, value));
        }
    }
    writer.write_event(Event::Start(start))?;
    for (key, value) in children {
        write_element(&mut writer, key, value)?;
    }
    writer.write_event(Event::End(quick_xml::events::BytesEnd::new("subsonic-response")))?;
    let bytes = writer.into_inner().into_inner();
    Ok(String::from_utf8(bytes).unwrap_or_default())
}

fn write_element(writer: &mut Writer<Cursor<Vec<u8>>>, name: &str, value: &Value) -> Result<(), std::io::Error> {
    match value {
        Value::Array(items) => {
            for item in items {
                write_element(writer, name, item)?;
            }
            Ok(())
        }
        Value::Object(fields) => {
            let mut start = BytesStart::new(name);
            let mut text: Option<String> = None;
            let mut children: Vec<(&String, &Value)> = Vec::new();
            for (key, field_value) in fields {
                if key == "value" && is_scalar(field_value) {
                    text = Some(scalar_string(field_value));
                } else if is_text_key(name, key, field_value) {
                    children.push((key, field_value));
                } else if is_scalar(field_value) {
                    start.push_attribute((key.as_str(), std::borrow::Cow::Owned(scalar_string(field_value))));
                } else if !field_value.is_null() {
                    children.push((key, field_value));
                }
            }
            writer.write_event(Event::Start(start))?;
            if let Some(text) = text {
                writer.write_event(Event::Text(BytesText::new(&text)))?;
            }
            for (key, field_value) in children {
                write_element(writer, key, field_value)?;
            }
            writer.write_event(Event::End(quick_xml::events::BytesEnd::new(name)))
        }
        Value::Null => Ok(()),
        scalar => {
            writer.write_event(Event::Start(BytesStart::new(name)))?;
            writer.write_event(Event::Text(BytesText::new(&scalar_string(scalar))))?;
            writer.write_event(Event::End(quick_xml::events::BytesEnd::new(name)))
        }
    }
}

fn is_text_key(parent: &str, key: &str, value: &Value) -> bool {
    TEXT_PARENTS.contains(&parent) && TEXT_KEYS.contains(&key) && is_scalar(value)
}

fn is_scalar(value: &Value) -> bool { matches!(value, Value::String(_) | Value::Bool(_) | Value::Number(_)) }

fn scalar_string(value: &Value) -> String {
    match value {
        Value::String(text) => sanitize_xml_text(text),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => number.to_string(),
        _ => String::new(),
    }
}

/// Replaces characters XML 1.0 forbids with the replacement character,
/// so one bad title cannot invalidate the whole envelope. JSON output
/// never passes through here and keeps the original text.
fn sanitize_xml_text(text: &str) -> String {
    if text.chars().all(is_valid_xml_char) {
        return text.to_string();
    }
    text.chars().map(|ch| if is_valid_xml_char(ch) { ch } else { '\u{FFFD}' }).collect()
}

fn is_valid_xml_char(ch: char) -> bool {
    matches!(ch, '\t' | '\n' | '\r')
        || ('\u{20}'..='\u{D7FF}').contains(&ch)
        || ('\u{E000}'..='\u{FFFD}').contains(&ch)
        || ('\u{10000}'..='\u{10FFFF}').contains(&ch)
}

/// Validates the requested response format before a handler runs, so
/// a request that cannot be answered never follows a state change.
/// Only the jsonp form can fail validation.
pub fn validate_response_format(params: &SubsonicParams) -> Result<(), SubsonicError> {
    if ResponseFormat::from_params(params) == ResponseFormat::Jsonp
        && !params.get("callback").is_some_and(valid_callback)
    {
        return Err(SubsonicError::missing_parameter("callback"));
    }
    Ok(())
}

const JS_RESERVED_WORDS: &[&str] = &[
    "abstract",
    "boolean",
    "break",
    "byte",
    "case",
    "catch",
    "char",
    "class",
    "const",
    "continue",
    "debugger",
    "default",
    "delete",
    "do",
    "double",
    "else",
    "enum",
    "export",
    "extends",
    "false",
    "final",
    "finally",
    "float",
    "for",
    "function",
    "goto",
    "if",
    "implements",
    "import",
    "in",
    "instanceof",
    "int",
    "interface",
    "let",
    "long",
    "native",
    "new",
    "null",
    "package",
    "private",
    "protected",
    "public",
    "return",
    "short",
    "static",
    "super",
    "switch",
    "synchronized",
    "this",
    "throw",
    "transient",
    "true",
    "try",
    "typeof",
    "var",
    "void",
    "volatile",
    "while",
    "with",
    "yield",
];

fn valid_callback_segment(segment: &str) -> bool {
    let mut chars = segment.chars();
    let Some(first) = chars.next() else { return false };
    (first.is_ascii_alphabetic() || first == '_' || first == '$')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '$')
}

fn valid_callback(callback: &str) -> bool {
    if callback.is_empty() {
        return false;
    }
    let mut segments = callback.split('.');
    let Some(first) = segments.next() else { return false };
    !JS_RESERVED_WORDS.contains(&first) && valid_callback_segment(first) && segments.all(valid_callback_segment)
}

#[cfg(test)]
mod tests {
    use super::SubsonicError;

    #[test]
    fn internal_error_keeps_the_generic_wire_shape() {
        let internal = SubsonicError::internal_error();
        assert!(internal.internal, "the internal classification is set");
        assert_eq!(internal.code, 0, "the wire code stays generic");
        assert_eq!(internal.message, "Internal server error", "the wire message stays generic");
        assert_eq!(
            internal.to_value(),
            SubsonicError::generic("Internal server error").to_value(),
            "the serialized wire error is unchanged"
        );
        assert!(!SubsonicError::generic("Internal server error").internal, "a plain generic error stays unclassified");
    }
}
