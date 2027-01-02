use super::super::revision::require_matching_revision;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use shared::utils::{HEADER_CONFIG_SOURCES_REVISION, HEADER_IF_MATCH};

#[test]
fn require_matching_revision_rejects_missing_if_match_header() {
    let headers = HeaderMap::new();
    let response = require_matching_revision(&headers, "rev-a", HEADER_CONFIG_SOURCES_REVISION, "source.yml")
        .expect("missing if-match header must fail");
    assert_eq!(response.status(), StatusCode::PRECONDITION_REQUIRED);
}

#[test]
fn require_matching_revision_accepts_exact_match() {
    let mut headers = HeaderMap::new();
    headers.insert(HEADER_IF_MATCH, HeaderValue::from_str("rev-a").expect("header value should be valid"));
    let result = require_matching_revision(&headers, "rev-a", HEADER_CONFIG_SOURCES_REVISION, "source.yml");
    assert!(result.is_none(), "exact revision match should be accepted");
}
