use crate::api::source_yml_patch::resolve_provisioned_account_base_url;
use url::Url;

#[test]
fn resolve_base_url_updates_provider_query_credentials_when_present() {
    let result = resolve_provisioned_account_base_url(
        "provider://demo-provider/live?foo=bar&username=old&password=oldpw",
        Some("http://panel.example.com:8080/get.php?username=new&password=new"),
        "new-user",
        "new-pass",
    );

    let parsed = Url::parse(result.as_str()).expect("expected valid provider url");
    let pairs: Vec<(String, String)> = parsed.query_pairs().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    assert!(pairs.contains(&("foo".to_string(), "bar".to_string())));
    assert!(pairs.contains(&("username".to_string(), "new-user".to_string())));
    assert!(pairs.contains(&("password".to_string(), "new-pass".to_string())));
}

#[test]
fn resolve_base_url_falls_back_when_panel_response_is_literal_null() {
    let result =
        resolve_provisioned_account_base_url("http://input.example.org/path?x=1", Some("null"), "new", "secret");

    assert_eq!(result, "http://input.example.org/path?x=1");
}

#[test]
fn parse_panel_client_info_parses_with_and_without_account_limit_fields() {
    let with_all = serde_json::json!({
        "status": "Active",
        "expire": "2035-01-01 00:00:00",
        "max_connections": "3",
        "active_cons": 2
    });
    let parsed = super::super::parse_panel_client_info(&with_all, None).expect("valid client_info");
    assert_eq!(parsed.exp_date, Some(2_051_222_400));
    assert_eq!(parsed.max_connections, Some(3));
    assert_eq!(parsed.active_connections, Some(2));
    assert_eq!(parsed.status, Some(shared::model::ProxyUserStatus::Active));

    let with_alt_active = serde_json::json!([{
        "status": true,
        "account_status": "Trial",
        "expire": "2035-01-01 00:00:00",
        "max_connections": 5,
        "active_connections": " 4 "
    }]);
    let parsed_alt = super::super::parse_panel_client_info(&with_alt_active, None).expect("array client_info");
    assert_eq!(parsed_alt.exp_date, Some(2_051_222_400));
    assert_eq!(parsed_alt.max_connections, Some(5));
    assert_eq!(parsed_alt.active_connections, Some(4));
    assert_eq!(parsed_alt.status, Some(shared::model::ProxyUserStatus::Trial));

    let legacy = serde_json::json!({
        "status": true,
        "expire": "2035-01-01 00:00:00"
    });
    let parsed_legacy = super::super::parse_panel_client_info(&legacy, None).expect("legacy client_info");
    assert_eq!(parsed_legacy.exp_date, Some(2_051_222_400));
    assert_eq!(parsed_legacy.max_connections, None);
    assert_eq!(parsed_legacy.active_connections, None);
    assert_eq!(parsed_legacy.status, None);

    let minimal = serde_json::json!({ "status": true });
    let parsed_minimal = super::super::parse_panel_client_info(&minimal, None).expect("absent optional fields");
    assert_eq!(parsed_minimal.exp_date, None);
    assert_eq!(parsed_minimal.max_connections, None);
    assert_eq!(parsed_minimal.active_connections, None);
    assert_eq!(parsed_minimal.status, None);

    let invalid_limits = serde_json::json!({
        "status": true,
        "max_connections": "abc",
        "active_cons": -1
    });
    let parsed_invalid =
        super::super::parse_panel_client_info(&invalid_limits, None).expect("invalid limits stay None");
    assert_eq!(parsed_invalid.max_connections, None);
    assert_eq!(parsed_invalid.active_connections, None);

    let failed = serde_json::json!({ "status": false });
    assert!(super::super::parse_panel_client_info(&failed, None).is_err());
}

#[test]
fn parse_user_api_account_info_handles_present_and_absent_limits() {
    let full = serde_json::json!({
        "user_info": {
            "exp_date": "1893456000",
            "max_connections": " 2 ",
            "active_cons": 1
        },
        "server_info": {
            "timestamp_now": 1_700_000_000_i64,
            "timezone": "UTC"
        }
    });
    let info = super::super::parse_user_api_account_info(&full);
    assert_eq!(info.exp_date, Some(1_893_456_000));
    assert_eq!(info.max_connections, Some(2));
    assert_eq!(info.active_connections, Some(1));
    assert_eq!(info.server_now_ts, Some(1_700_000_000));

    let minimal = serde_json::json!({});
    let empty_info = super::super::parse_user_api_account_info(&minimal);
    assert_eq!(empty_info.exp_date, None);
    assert_eq!(empty_info.max_connections, None);
    assert_eq!(empty_info.active_connections, None);
}
