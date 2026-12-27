use super::{
    app_config_in, fixed_refresh_paths, preserve_details_with_injected_operation_failure, target_writer_config,
    target_writer_group, write_detail_preservation_fixture, xtream_write_playlist,
    xtream_write_playlist_with_injected_empty_replacement_failure, DetailPreservationOperation,
    TargetEmptyReplacementFailure, TargetEmptyReplacementMode,
};
use crate::get_file_path_for_db_index;
use shared::model::{ClusterFlags, XtreamCluster};
use std::fs;
use tempfile::tempdir;

#[test]
fn cancelled_target_staging_removes_files_after_the_blocking_writer_finishes() {
    use crate::{
        xtream_repository::target_publish::{write_target_staging, TargetFileReplacement},
        BPlusTree,
    };
    use shared::error::TuliproxError;

    let directory = tempdir().unwrap();
    let published = directory.path().join("live.db");
    let staging = directory.path().join(".live-staged.db");
    let index = get_file_path_for_db_index(&staging);
    let categories = directory.path().join(".live-staged.json");
    let mut original = BPlusTree::<u32, u32>::new();
    original.insert(1, 1);
    original.store_with_index(&published, |value| *value).unwrap();
    let published_index = get_file_path_for_db_index(&published);
    let original_files = [fs::read(&published).unwrap(), fs::read(&published_index).unwrap()];
    let file_names = || {
        fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<std::collections::BTreeSet<_>>()
    };
    let original_names = file_names();
    let token = uuid::Uuid::new_v4().simple();
    let artifacts = [
        TargetFileReplacement::database(&published, &staging, token).unwrap(),
        TargetFileReplacement::new(&published_index, Some(&index), token),
        TargetFileReplacement::new(&directory.path().join("categories.json"), Some(&categories), token),
    ];
    let runtime = tokio::runtime::Builder::new_current_thread().max_blocking_threads(1).build().unwrap();
    runtime.block_on(async {
        let (entered, started) = tokio::sync::oneshot::channel();
        let (written, completed_write) = tokio::sync::oneshot::channel();
        let (resume, can_write) = std::sync::mpsc::channel();
        let task = tokio::spawn(write_target_staging(artifacts, {
            let (staging, categories) = (staging.clone(), categories.clone());
            move || {
                entered.send(()).unwrap();
                can_write.recv().unwrap();
                fs::write(categories, "[]").unwrap();
                let mut tree = BPlusTree::<u32, u32>::new();
                tree.insert(2, 2);
                tree.store_with_index(&staging, |value| *value).unwrap();
                written.send(()).unwrap();
                Ok::<_, TuliproxError>(())
            }
        }));
        started.await.unwrap();
        task.abort();
        assert!(matches!(task.await, Err(error) if error.is_cancelled()));
        resume.send(()).unwrap();
        completed_write.await.unwrap();
        // The only blocking thread runs this after dropping the detached writer's output.
        tokio::task::spawn_blocking(|| {}).await.unwrap();
    });
    assert_eq!([fs::read(published).unwrap(), fs::read(published_index).unwrap()], original_files);
    assert!(!staging.exists() && !index.exists() && !categories.exists());
    assert_eq!(file_names(), original_names);
}

#[tokio::test]
async fn lineup_reports_committed_when_sorted_index_publish_fails_after_rename(
) -> Result<(), Box<dyn std::error::Error>> {
    use super::super::target_publish::xtream_write_playlist_with_mode;
    let directory = tempfile::tempdir()?;
    let app_config = app_config_in(directory.path());
    let target = target_writer_config();
    let mut baseline = vec![target_writer_group(XtreamCluster::Live, 1, 101)];
    xtream_write_playlist(&app_config, &target, &mut baseline, ClusterFlags::empty()).await?;
    let storage_path = {
        let config = app_config.config.load();
        super::super::xtream_get_storage_path(&config, &target.name).expect("target Xtream storage")
    };
    let database = super::super::xtream_get_file_path(&storage_path, XtreamCluster::Live);
    let index = get_file_path_for_db_index(&database);
    // Block the sorted-index publish: the database rename lands
    // first, then publishing the index over a directory fails.
    fs::remove_file(&index)?;
    fs::create_dir(&index)?;

    let mut candidate = vec![target_writer_group(XtreamCluster::Live, 1, 102)];
    let (written, result) = xtream_write_playlist_with_mode(
        &app_config,
        &target,
        &mut candidate,
        ClusterFlags::empty(),
        TargetEmptyReplacementMode::Persist,
        None,
    )
    .await;
    assert!(written, "the lineup database was committed before the index publish failed");
    assert!(result.is_err(), "the index failure is still reported: {result:?}");
    Ok(())
}

#[tokio::test]
async fn target_force_empty_failures_restore_database_index_and_categories() -> Result<(), Box<dyn std::error::Error>> {
    for failure in [
        TargetEmptyReplacementFailure::CategoryPersistence,
        TargetEmptyReplacementFailure::BTreePersistence,
        TargetEmptyReplacementFailure::Publication,
    ] {
        let directory = tempfile::tempdir()?;
        let app_config = app_config_in(directory.path());
        let target = target_writer_config();
        let mut baseline = vec![
            target_writer_group(XtreamCluster::Live, 1, 101),
            target_writer_group(XtreamCluster::Video, 2, 201),
            target_writer_group(XtreamCluster::Series, 3, 301),
        ];
        xtream_write_playlist(&app_config, &target, &mut baseline, ClusterFlags::empty()).await?;
        let storage_path = {
            let config = app_config.config.load();
            super::super::xtream_get_storage_path(&config, &target.name).expect("target Xtream storage")
        };
        let database = super::super::xtream_get_file_path(&storage_path, XtreamCluster::Video);
        let index = get_file_path_for_db_index(&database);
        let categories = super::super::get_vod_cat_collection_path(&storage_path);
        let before =
            [tokio::fs::read(&database).await?, tokio::fs::read(&index).await?, tokio::fs::read(&categories).await?];
        let mut candidate =
            vec![target_writer_group(XtreamCluster::Live, 1, 102), target_writer_group(XtreamCluster::Series, 3, 302)];

        let error = xtream_write_playlist_with_injected_empty_replacement_failure(
            &app_config,
            &target,
            &mut candidate,
            ClusterFlags::Vod,
            failure,
        )
        .await
        .1
        .expect_err("injected empty replacement must fail");

        assert!(error.to_string().contains("target cluster failed"));
        assert_eq!(tokio::fs::read(&database).await?, before[0]);
        assert_eq!(tokio::fs::read(&index).await?, before[1]);
        assert_eq!(tokio::fs::read(&categories).await?, before[2]);
        let leaked = fs::read_dir(&storage_path)?
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains("force-empty"))
            .collect::<Vec<_>>();
        assert!(leaked.is_empty(), "staging or backup files leaked after {failure:?}: {leaked:?}");
    }
    Ok(())
}

#[test]
fn preserve_details_propagates_staging_commit_failure() {
    let dir = tempdir().expect("temp dir should be created");
    let paths = fixed_refresh_paths(dir.path(), 17);
    write_detail_preservation_fixture(&paths, 108);

    let error = preserve_details_with_injected_operation_failure(
        &paths.published_database,
        &paths.staging_database,
        DetailPreservationOperation::Rewrite,
    )
    .expect_err("a staging commit failure must fail the merge");
    let message = error.to_string();

    assert!(message.contains("Failed to preserve details in staging Xtream tree"));
    assert!(message.contains(&paths.staging_database.display().to_string()));
    assert!(message.contains("injected Rewrite failure"));
}
