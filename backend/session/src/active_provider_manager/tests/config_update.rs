use super::{create_test_app_config_with_dual_provider_pool, ActiveProviderManager};
use crate::EventManager;
use shared::utils::Internable;
use std::{
    sync::Arc,
    thread,
    time::{Duration, Instant},
};
use tuliprox_core::model::{AppConfig, ConfigInput};

fn edit_input(app_cfg: &AppConfig, edit: impl FnOnce(&mut ConfigInput)) {
    let mut sources = (*app_cfg.sources.load_full()).clone();
    let mut input = (*sources.inputs[0]).clone();
    edit(&mut input);
    sources.inputs[0] = Arc::new(input);
    app_cfg.sources.store(Arc::new(sources));
}

fn wait_until(timeout: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while !done() {
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(5));
    }
    true
}

#[test]
fn older_lineup_rebuild_does_not_overwrite_a_newer_one() {
    let app_cfg = Arc::new(create_test_app_config_with_dual_provider_pool());
    let manager = Arc::new(ActiveProviderManager::new(&app_cfg, &Arc::new(EventManager::new())));
    let root = "provider_1".intern();
    let alias = "provider_2".intern();
    let original = Arc::clone(&app_cfg.sources.load().inputs[0]);

    // Changed credentials make the first rebuild reset the health of both accounts, so it stalls
    // on the alias state held below after it has read its sources.
    edit_input(&app_cfg, |input| {
        input.password = Some("rotated-1".to_string());
        input.max_connections = 2;
        for entry in input.aliases.iter_mut().flatten() {
            entry.password = Some("rotated-2".to_string());
        }
    });
    manager.request_account_probe(&root);
    let alias_state = manager.providers.connection_state(&alias).expect("alias state");
    let stall = alias_state.write().expect("alias lock");

    let older = {
        let (manager, app_cfg) = (Arc::clone(&manager), Arc::clone(&app_cfg));
        thread::spawn(move || manager.update_config(&app_cfg))
    };
    assert!(wait_until(Duration::from_secs(5), || !manager.is_account_probe_requested(&root)));

    edit_input(&app_cfg, |input| {
        *input = (*original).clone();
        input.max_connections = 3;
    });
    let newer = {
        let (manager, app_cfg) = (Arc::clone(&manager), Arc::clone(&app_cfg));
        thread::spawn(move || manager.update_config(&app_cfg))
    };
    let root_limit =
        || manager.providers.find_provider_config(&root).map(|provider| provider.max_connections()).expect("root");
    // Give the newer rebuild the chance to finish first; a serialized one has to wait instead.
    wait_until(Duration::from_millis(500), || root_limit() == 3);

    drop(stall);
    older.join().expect("older rebuild");
    newer.join().expect("newer rebuild");
    assert_eq!(root_limit(), 3);
}
