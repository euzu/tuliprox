//! Small filesystem helpers shared inside the crate.

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Writes bytes through a sibling temp file and renames it into place, so
/// a reader never sees a half-written file.
pub(crate) async fn write_atomic(path: &Path, content: &[u8]) -> std::io::Result<()> {
    let stamp = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_name = format!(
        ".{}.tmp-{}-{stamp}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("playout"),
        std::process::id()
    );
    let temp_path: PathBuf = path.parent().map_or_else(|| PathBuf::from(&temp_name), |parent| parent.join(&temp_name));
    let result = async {
        tokio::fs::write(&temp_path, content).await?;
        tokio::fs::rename(&temp_path, path).await
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&temp_path).await;
    }
    result
}
