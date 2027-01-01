use super::*;

#[test]
fn inputs_require_their_name_but_can_hide_provider_credentials() {
    let columns = InputColumn::columns();
    let required: Vec<_> = columns.iter().filter(|column| !column.can_hide).map(|column| column.id.as_str()).collect();
    assert_eq!(required, vec!["name"]);
    assert!(columns.iter().any(|column| column.id == "username" && column.can_hide));
}

#[test]
fn collapsing_a_pool_hides_only_its_alias_rows() {
    let pool = Rc::new(ConfigInputDto { id: 7, name: "pool".into(), ..Default::default() });
    let other = Rc::new(ConfigInputDto { id: 8, name: "other".into(), ..Default::default() });
    let alias = Rc::new(ConfigInputAliasDto { id: 1, name: "pool_1".into(), ..Default::default() });
    let rows = vec![
        Rc::new(InputRow::Input(pool.clone())),
        Rc::new(InputRow::Alias(alias.clone(), pool.clone())),
        Rc::new(InputRow::Input(other.clone())),
        Rc::new(InputRow::Alias(alias, other.clone())),
    ];

    assert_eq!(visible_input_rows(&rows, &HashSet::new()).len(), 4);

    let shown = visible_input_rows(&rows, &HashSet::from([7_u16]));
    assert_eq!(shown.len(), 3, "only the collapsed pool's alias row is hidden");
    assert!(shown.iter().all(|row| !matches!(row.as_ref(), InputRow::Alias(_, parent) if parent.id == 7)));
}

#[test]
fn provider_max_connections_differs_ignores_zero_provider_limit() {
    assert!(!provider_max_connections_differs(2, 0));
    assert!(!provider_max_connections_differs(2, 2));
    assert!(provider_max_connections_differs(2, 1));
    assert!(provider_max_connections_differs(0, 1));
}

#[test]
fn provider_source_label_keys_cover_all_sources() {
    assert_eq!(
        provider_source_label_key(ProviderAccountInfoSource::PlaylistLogin),
        "LABEL.PROVIDER_SOURCE_PLAYLIST_LOGIN"
    );
    assert_eq!(provider_source_label_key(ProviderAccountInfoSource::Panel), "LABEL.PROVIDER_SOURCE_PANEL");
    assert_eq!(provider_source_label_key(ProviderAccountInfoSource::AliasCheck), "LABEL.PROVIDER_SOURCE_ALIAS_CHECK");
}

fn provider_info(status: Option<ProxyUserStatus>, last_check_error: Option<&str>) -> ProviderAccountInfoDto {
    ProviderAccountInfoDto {
        input_name: "pool".to_string(),
        account_name: "pool_1".to_string(),
        status,
        exp_date: None,
        max_connections: None,
        active_connections: None,
        source: None,
        observed_at: None,
        last_check_at: None,
        last_check_error: last_check_error.map(str::to_string),
    }
}

#[test]
fn only_unusable_provider_states_are_reported_as_problem() {
    assert_eq!(provider_problem_status(&provider_info(None, None)), None);
    assert_eq!(provider_problem_status(&provider_info(Some(ProxyUserStatus::Active), None)), None);
    assert_eq!(provider_problem_status(&provider_info(Some(ProxyUserStatus::Trial), None)), None);
    assert_eq!(
        provider_problem_status(&provider_info(Some(ProxyUserStatus::Banned), None)),
        Some(ProxyUserStatus::Banned)
    );
}

#[test]
fn check_error_is_reported_without_limit_or_expiry_values() {
    assert_eq!(provider_check_error(&provider_info(None, None)), None);
    assert_eq!(provider_check_error(&provider_info(None, Some("  "))), None);
    assert_eq!(provider_check_error(&provider_info(None, Some(" 401 Unauthorized "))), Some("401 Unauthorized"));
}

#[test]
fn provider_chip_shows_the_limit_and_the_active_connections() {
    let active = || Some("active 1".to_string());
    assert_eq!(provider_connections_value(Some(2), active()), Some("2, active 1".to_string()));
    assert_eq!(provider_connections_value(Some(2), None), Some("2".to_string()));
    assert_eq!(provider_connections_value(None, active()), active());
    assert_eq!(provider_connections_value(None, None), None);
}
