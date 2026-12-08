use crate::{
    api::model::{EventManager, EventMessage},
    library::LibraryProcessor,
    model::{LibraryConfig, MetadataUpdateConfig},
};
use log::{error, info};
use shared::model::{LibraryScanProgressEvent, LibraryScanResult, LibraryScanSummary, LibraryScanSummaryStatus};
use std::sync::Arc;

pub(crate) struct LibraryScanTaskOptions {
    pub force_rescan: bool,
    pub message_prefix: String,
    pub storage_dir: String,
}

/// Scans the local library and reports the outcome as a `LibraryScanProgress` event.
///
/// Runs inside the library scan job, which already holds the library gate.
pub(crate) async fn run_library_scan(
    event_manager: &Arc<EventManager>,
    lib_config: LibraryConfig,
    metadata_update_config: Option<MetadataUpdateConfig>,
    client: reqwest::Client,
    options: LibraryScanTaskOptions,
) -> Result<LibraryScanResult, String> {
    let LibraryScanTaskOptions { force_rescan, message_prefix: prefix, storage_dir } = options;
    let processor = LibraryProcessor::new(lib_config, metadata_update_config.as_ref(), client, &storage_dir);
    let (summary, outcome) = match processor.scan(force_rescan).await {
        Ok(result) => {
            info!("{prefix}Library scan completed successfully");
            let summary = LibraryScanSummary {
                status: LibraryScanSummaryStatus::Success,
                message: format!(
                    "{prefix}Scan completed: {} files scanned, {} added, {} updated, {} removed",
                    result.files_scanned, result.files_added, result.files_updated, result.files_removed
                ),
                result: Some(result.clone()),
            };
            (summary, Ok(result))
        }
        Err(err) => {
            error!("{prefix}Library scan failed: {err}");
            let message = format!("{prefix}Scan failed: {err}");
            let summary =
                LibraryScanSummary { status: LibraryScanSummaryStatus::Error, message: message.clone(), result: None };
            (summary, Err(message))
        }
    };
    let _ = event_manager.send_event(EventMessage::LibraryScanProgress(LibraryScanProgressEvent { summary }));
    outcome
}
