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

#[test]
fn the_order_follows_a_changed_plan() {
    let user = |name: &str, plan: Option<&str>, max_connections| {
        let credentials = ProxyUserCredentialsDto {
            username: name.to_string(),
            plan: plan.map(str::to_string),
            max_connections,
            ..Default::default()
        };
        Rc::new(TargetUser { target: "main".to_string(), credentials: Rc::new(credentials) })
    };
    let users = Rc::new(vec![user("a", Some("family"), 0), user("b", None, 3)]);
    let names = |limit, sort| {
        let plans = [UserPlanDto { name: "family".to_string(), max_connections: limit, ..Default::default() }];
        sorted_users(&users, &plans, sort).iter().map(|user| user.credentials.username.clone()).collect::<String>()
    };
    let ascending = Some((UsersColumn::MaxConnections.index(), SortOrder::Asc));
    assert_eq!((names(2, ascending), names(5, ascending)), ("ab".to_string(), "ba".to_string()));
    assert_eq!((names(5, None), names(5, Some((usize::MAX, SortOrder::Asc)))), ("ab".to_string(), "ab".to_string()));
}

#[test]
fn a_saved_plan_loads_the_plans_again() {
    assert!(plans_may_have_changed(&EventMessage::PlansChanged));
    assert!(plans_may_have_changed(&EventMessage::ConfigChange(ConfigType::ApiProxy)));
    assert!(!plans_may_have_changed(&EventMessage::ConfigChange(ConfigType::Sources)));
}

#[test]
fn delete_while_cleanup_reload_runs_keeps_second_user_hidden_and_reloads_again() {
    use futures::{channel::oneshot, executor::LocalPool, task::LocalSpawnExt};

    let make_user = |name: &str| {
        Rc::new(TargetUser {
            target: "main".to_string(),
            credentials: Rc::new(ProxyUserCredentialsDto { username: name.to_string(), ..Default::default() }),
        })
    };

    let state = Rc::new(DeleteReloadState::default());
    let users_state: Rc<RefCell<Vec<Rc<TargetUser>>>> =
        Rc::new(RefCell::new(vec![make_user("alice"), make_user("bob")]));
    let (load1_tx, load1_rx) = oneshot::channel::<Vec<Rc<TargetUser>>>();
    let (load2_tx, load2_rx) = oneshot::channel::<Vec<Rc<TargetUser>>>();
    let loads = Rc::new(RefCell::new(vec![load1_rx, load2_rx].into_iter()));
    let load_calls = Rc::new(Cell::new(0_usize));

    let mut pool = LocalPool::new();
    let spawner = pool.spawner();
    let reload_task = {
        let state = Rc::clone(&state);
        let users_state = Rc::clone(&users_state);
        let loads = Rc::clone(&loads);
        let load_calls = Rc::clone(&load_calls);
        spawner
            .spawn_local_with_handle(async move {
                state
                    .run_reload(|| {
                        let users_state = Rc::clone(&users_state);
                        let load_calls = Rc::clone(&load_calls);
                        let rx = loads.borrow_mut().next().expect("load channel");
                        async move {
                            load_calls.set(load_calls.get() + 1);
                            let loaded = rx.await.expect("loaded users");
                            *users_state.borrow_mut() = loaded;
                        }
                    })
                    .await;
            })
            .expect("spawn reload")
    };

    pool.run_until_stalled();
    assert_eq!(load_calls.get(), 1, "first cleanup reload started");

    // Second user ("bob") is deleted while load 1 is still in flight.
    state.mark_deleted("main", "bob");
    let remaining = remove_user_from_list(Some(&Rc::new(users_state.borrow().clone())), "main", "bob").expect("list");
    *users_state.borrow_mut() = (*remaining).clone();

    // Load 1 returns stale snapshot before "bob" was deleted on the server.
    load1_tx.send(vec![make_user("bob")]).expect("send load 1");
    pool.run_until_stalled();

    let shown: Vec<String> = state
        .filter_users(&Rc::new(users_state.borrow().clone()))
        .iter()
        .map(|u| u.credentials.username.clone())
        .collect();
    assert!(shown.is_empty(), "deleted second user must not reappear: {shown:?}");
    assert_eq!(load_calls.get(), 2, "stale reload triggers a follow-up reload");

    load2_tx.send(Vec::new()).expect("send load 2");
    pool.run_until(reload_task);
    assert_eq!(load_calls.get(), 2);

    // A later user with the same name after reload finishes is shown again.
    let recreated = Rc::new(vec![make_user("bob")]);
    let after: Vec<String> = state.filter_users(&recreated).iter().map(|u| u.credentials.username.clone()).collect();
    assert_eq!(after, vec!["bob".to_string()]);
}
