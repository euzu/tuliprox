use super::{
    atomic_download_temp_files, get_input_epg_content_as_file, get_input_epg_content_as_pinned_file,
    make_epg_test_client, make_test_app_config, InputEpgFileRequest,
};
use crate::model::{Config, ConfigInput};
use url::Url;

#[tokio::test]
async fn file_url_epg_source_is_copied_to_persist_path() {
    let dir = tempfile::tempdir().expect("temp dir");
    let source = dir.path().join("source.ics");
    let persist = dir.path().join("cache.ics");
    tokio::fs::write(&source, b"BEGIN:VCALENDAR\nEND:VCALENDAR\n").await.expect("write source");
    tokio::fs::write(&persist, b"old cache").await.expect("write old cache");
    let source_url = Url::from_file_path(&source).expect("file url");
    let app_config = make_test_app_config(Config::default());
    let client = make_epg_test_client();
    let input = ConfigInput::default();

    let result = get_input_epg_content_as_file(
        &app_config,
        &client,
        &input,
        &crate::model::ProxySelection::Default,
        InputEpgFileRequest {
            headers: None,
            storage_dir: dir.path().to_string_lossy().as_ref(),
            url: source_url.as_str(),
            persist_path: &persist,
            max_bytes: Some(1024),
        },
    )
    .await
    .expect("download");

    assert_eq!(result, persist);
    assert_eq!(
        tokio::fs::read_to_string(&persist).await.expect("persisted content"),
        "BEGIN:VCALENDAR\nEND:VCALENDAR\n"
    );
    assert_eq!(atomic_download_temp_files(dir.path()).await.len(), 0);
}

#[tokio::test]
async fn a_pin_holds_its_own_download_while_another_input_replaces_the_shared_persist_file() {
    let dir = tempfile::tempdir().expect("temp dir");
    let persist = dir.path().join("shared.xml");
    let app_config = make_test_app_config(Config::default());
    let client = make_epg_test_client();
    let input = ConfigInput::default();
    let storage_dir = dir.path().to_string_lossy().into_owned();
    let mut runs = Vec::new();
    for round in 0..20 {
        for body in ["alpha", "beta"] {
            let source = dir.path().join(format!("{body}-{round}.xml"));
            tokio::fs::write(&source, body).await.expect("write source");
            let url = Url::from_file_path(&source).expect("file url").to_string();
            let pin = dir.path().join(format!("pin-{body}-{round}.epg"));
            let (app_config, client, input, persist, storage_dir) =
                (app_config.clone(), client.clone(), input.clone(), persist.clone(), storage_dir.clone());
            runs.push(tokio::spawn(async move {
                let request = InputEpgFileRequest {
                    headers: None,
                    storage_dir: &storage_dir,
                    url: &url,
                    persist_path: &persist,
                    max_bytes: Some(1024),
                };
                let (_, pinned) = get_input_epg_content_as_pinned_file(
                    &app_config,
                    &client,
                    &input,
                    &crate::model::ProxySelection::Default,
                    request,
                    &pin,
                )
                .await
                .expect("download");
                assert!(pinned);
                (body, pin)
            }));
        }
    }
    for run in runs {
        let (body, pin) = run.await.expect("task");
        assert_eq!(tokio::fs::read_to_string(&pin).await.expect("pin"), body, "the pin is what this call fetched");
    }
}
