use super::*;

#[test]
fn users_require_identity_and_actions_in_their_own_definition() {
    let columns = UsersColumn::columns();
    let required: Vec<_> = columns.iter().filter(|column| !column.can_hide).map(|column| column.id.as_str()).collect();
    assert_eq!(required, vec!["actions", "username"]);
    let controls: Vec<_> = columns.iter().filter(|column| !column.content).map(|column| column.id.as_str()).collect();
    assert_eq!(controls, vec!["actions"]);
}

#[test]
fn scrobbling_action_needs_read_and_write_and_no_local_mode() {
    assert!(scrobbling_action_visible(true, true, true, false));
    assert!(!scrobbling_action_visible(true, false, true, false));
    assert!(!scrobbling_action_visible(true, true, false, false));
    assert!(!scrobbling_action_visible(true, true, true, true));
    assert!(!scrobbling_action_visible(false, true, true, false));
}

#[test]
fn scrobbling_action_visible_from_masked_config_flag() {
    let masked = shared::model::AppConfigDto { subsonic_enabled: true, ..Default::default() };
    assert!(masked.config.subsonic.is_none());
    assert!(music_scrobbling_usable(Some(&masked)), "the REST live flag alone marks music usable");
    assert!(scrobbling_action_visible(music_scrobbling_usable(Some(&masked)), true, true, false));
    assert!(!scrobbling_action_visible(music_scrobbling_usable(Some(&masked)), true, true, true));

    // Web music without the REST switch still shows the control.
    let web_only = shared::model::AppConfigDto { music_enabled: true, ..Default::default() };
    assert!(!web_only.is_subsonic_enabled());
    assert!(music_scrobbling_usable(Some(&web_only)));
    assert!(scrobbling_action_visible(music_scrobbling_usable(Some(&web_only)), true, true, false));

    let mut saved_only = shared::model::AppConfigDto::default();
    saved_only.config.subsonic = Some(shared::model::SubsonicConfigDto { enabled: true, ..Default::default() });
    assert!(!music_scrobbling_usable(Some(&saved_only)), "a saved switch alone mounts no live music flag");
    assert!(!scrobbling_action_visible(music_scrobbling_usable(Some(&saved_only)), true, true, false));

    assert!(!music_scrobbling_usable(None), "without a config no control shows");
    assert!(!music_scrobbling_usable(Some(&shared::model::AppConfigDto::default())));
}

#[test]
fn a_user_without_an_own_limit_shows_the_one_of_the_plan() {
    let plans = [
        UserPlanDto { name: "two".to_string(), max_connections: 2, soft_connections: 1, ..Default::default() },
        UserPlanDto { name: "open".to_string(), ..Default::default() },
    ];
    let limits = |plan: Option<&str>, max_connections, soft_connections| {
        let user = ProxyUserCredentialsDto {
            plan: plan.map(str::to_string),
            max_connections,
            soft_connections,
            ..Default::default()
        };
        (effective_max_connections(&user, &plans), effective_soft_connections(&user, &plans))
    };
    assert_eq!(limits(Some("two"), 0, 0), (Some(2), Some(1)));
    assert_eq!(limits(Some("two"), 5, 3), (Some(5), Some(3)), "an own limit goes first");
    assert_eq!(limits(Some("open"), 0, 0), (Some(0), Some(0)), "a plan without a limit");
    assert_eq!(limits(None, 0, 0), (Some(0), Some(0)));
    assert_eq!(limits(Some("gone"), 0, 0), (None, None), "never shown as unlimited");
}
