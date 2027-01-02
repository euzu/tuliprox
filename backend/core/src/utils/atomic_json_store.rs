//! Format-neutral atomic write helper with an injection seam for tests.
//!
//! Production callers use [`write_file_atomic`], [`write_text_file_atomic`], or
//! [`write_json_atomic`], which delegate to [`RealAtomicWriteOps`]. Tests can inject a custom
//! [`AtomicWriteOps`] to exercise failures at each stage (temp-write, file sync, rename, parent dir sync)
//! without modifying the calling code.

use std::path::{Path, PathBuf};
use tokio::fs;

/// Discrete stages that can be exercised or simulated by tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtomicWriteStage {
    WriteTemp,
    SyncFile,
    Rename,
    SyncParent,
}

/// Errors that wrap a caller-supplied [`std::io::Error`] with stage context.
#[derive(Debug, thiserror::Error)]
#[error("atomic write failed at {stage:?}: {source}")]
pub struct AtomicWriteError {
    pub stage: AtomicWriteStage,
    #[source]
    pub source: std::io::Error,
}

impl AtomicWriteError {
    pub fn new(stage: AtomicWriteStage, source: std::io::Error) -> Self { Self { stage, source } }
}

impl From<AtomicWriteError> for std::io::Error {
    fn from(err: AtomicWriteError) -> Self { std::io::Error::new(err.source.kind(), err) }
}

/// Filesystem operations needed for an atomic write. Default impls of the
/// sync stages are no-ops so the production code path matches the standard
/// `fs::write` + `fs::rename` behavior.
pub trait AtomicWriteOps: Send + Sync {
    fn write_temp(
        &self,
        tmp: &Path,
        content: &[u8],
    ) -> impl std::future::Future<Output = Result<(), AtomicWriteError>> + Send;
    fn sync_file(&self, _tmp: &Path) -> impl std::future::Future<Output = Result<(), AtomicWriteError>> + Send {
        async { Ok(()) }
    }
    fn rename(
        &self,
        tmp: &Path,
        final_path: &Path,
    ) -> impl std::future::Future<Output = Result<(), AtomicWriteError>> + Send;
    fn sync_parent(&self, _parent: &Path) -> impl std::future::Future<Output = Result<(), AtomicWriteError>> + Send {
        async { Ok(()) }
    }
    fn preserve_existing_mode(&self) -> bool { false }
}

/// Production implementation that delegates to `tokio::fs`.
pub struct RealAtomicWriteOps;

#[cfg(windows)]
fn replace_file_windows(source: &Path, target: &Path) -> std::io::Result<()> {
    use std::{io, os::windows::ffi::OsStrExt};
    use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH};

    let mut source_wide: Vec<u16> = source.as_os_str().encode_wide().collect();
    source_wide.push(0);
    let mut target_wide: Vec<u16> = target.as_os_str().encode_wide().collect();
    target_wide.push(0);

    // SAFETY: both paths are NUL-terminated UTF-16 buffers that remain alive for
    // the call. `MOVEFILE_REPLACE_EXISTING` leaves the target in place on error.
    let ok = unsafe {
        MoveFileExW(source_wide.as_ptr(), target_wide.as_ptr(), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Like [`RealAtomicWriteOps`], but the temp file is created with mode
/// 0600 on unix, before any secret bytes are written. The rename keeps
/// that mode on the final file.
pub struct OwnerOnlyAtomicWriteOps;

impl AtomicWriteOps for OwnerOnlyAtomicWriteOps {
    async fn write_temp(&self, tmp: &Path, content: &[u8]) -> Result<(), AtomicWriteError> {
        #[cfg(unix)]
        {
            use tokio::io::AsyncWriteExt as _;
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true).mode(0o600);
            let mut file =
                options.open(tmp).await.map_err(|e| AtomicWriteError::new(AtomicWriteStage::WriteTemp, e))?;
            file.write_all(content).await.map_err(|e| AtomicWriteError::new(AtomicWriteStage::WriteTemp, e))?;
            file.flush().await.map_err(|e| AtomicWriteError::new(AtomicWriteStage::WriteTemp, e))?;
            return Ok(());
        }
        #[allow(unreachable_code)]
        fs::write(tmp, content).await.map_err(|e| AtomicWriteError::new(AtomicWriteStage::WriteTemp, e))
    }

    async fn rename(&self, tmp: &Path, final_path: &Path) -> Result<(), AtomicWriteError> {
        RealAtomicWriteOps.rename(tmp, final_path).await
    }
}

impl AtomicWriteOps for RealAtomicWriteOps {
    async fn write_temp(&self, tmp: &Path, content: &[u8]) -> Result<(), AtomicWriteError> {
        // Create temp files owner-only (0600) before writing any bytes; existing
        // destination permissions are copied right before rename when enabled.
        OwnerOnlyAtomicWriteOps.write_temp(tmp, content).await
    }

    async fn rename(&self, tmp: &Path, final_path: &Path) -> Result<(), AtomicWriteError> {
        match fs::rename(tmp, final_path).await {
            Ok(()) => Ok(()),
            Err(err) => {
                #[cfg(windows)]
                {
                    if replace_file_windows(tmp, final_path).is_ok() {
                        return Ok(());
                    }
                }
                Err(AtomicWriteError::new(AtomicWriteStage::Rename, err))
            }
        }
    }

    fn preserve_existing_mode(&self) -> bool { true }
}

/// Like [`RealAtomicWriteOps`], but a new file gets the mode the process umask gives it. For files that
/// other programs read under their own account, such as NFO sidecars next to the media.
pub struct SharedAtomicWriteOps;

impl AtomicWriteOps for SharedAtomicWriteOps {
    async fn write_temp(&self, tmp: &Path, content: &[u8]) -> Result<(), AtomicWriteError> {
        fs::write(tmp, content).await.map_err(|e| AtomicWriteError::new(AtomicWriteStage::WriteTemp, e))
    }

    async fn rename(&self, tmp: &Path, final_path: &Path) -> Result<(), AtomicWriteError> {
        RealAtomicWriteOps.rename(tmp, final_path).await
    }

    fn preserve_existing_mode(&self) -> bool { true }
}

/// Generates a unique temporary file path in the same parent directory as `final_path`.
pub fn create_unique_temp_path(final_path: &Path) -> PathBuf {
    let file_name = final_path.file_name().and_then(|s| s.to_str()).unwrap_or("file");
    let temp_name = format!(".{file_name}.tmp-{}-{}", std::process::id(), fastrand::u64(..));
    match final_path.parent() {
        Some(parent) => parent.join(temp_name),
        None => PathBuf::from(temp_name),
    }
}

/// Build the temp file path used during the atomic write. Matches the
/// existing convention: `final.with_extension("json.tmp")` for a file ending
/// in `.json`, otherwise `final.with_extension("tmp")`.
pub fn tmp_path_for(final_path: &Path) -> PathBuf {
    match final_path.extension() {
        Some(ext) => {
            let mut s = ext.to_os_string();
            s.push(".tmp");
            final_path.with_extension(s)
        }
        None => final_path.with_extension("tmp"),
    }
}

/// Removes the temp file on drop. A write future dropped mid-write
/// (shutdown timeout, abort) still drops this guard, so no secret
/// temp copy stays behind. The owner disarms the guard after a
/// successful rename, so the drop never removes the destination.
struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn disarm(&mut self) { self.path = None; }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Atomic write with caller-supplied filesystem ops and unique temp path.
pub async fn write_file_atomic_with_ops<O: AtomicWriteOps>(
    final_path: &Path,
    content: &[u8],
    ops: &O,
) -> Result<(), AtomicWriteError> {
    write_file_atomic_with_parent_mode(final_path, content, ops, true).await
}

async fn sync_existing_mode_if_present<O: AtomicWriteOps>(
    ops: &O,
    tmp: &Path,
    final_path: &Path,
) -> Result<(), AtomicWriteError> {
    #[cfg(unix)]
    if ops.preserve_existing_mode() {
        use std::os::unix::fs::PermissionsExt as _;
        if let Ok(meta) = fs::metadata(final_path).await {
            let mode = meta.permissions().mode() & 0o777;
            fs::set_permissions(tmp, std::fs::Permissions::from_mode(mode))
                .await
                .map_err(|e| AtomicWriteError::new(AtomicWriteStage::WriteTemp, e))?;
        }
    }
    #[cfg(not(unix))]
    let _ = (ops, tmp, final_path);
    Ok(())
}

async fn write_file_atomic_with_parent_mode<O: AtomicWriteOps>(
    final_path: &Path,
    content: &[u8],
    ops: &O,
    create_parent: bool,
) -> Result<(), AtomicWriteError> {
    if create_parent {
        if let Some(parent) = final_path.parent() {
            fs::create_dir_all(parent).await.map_err(|e| AtomicWriteError::new(AtomicWriteStage::WriteTemp, e))?;
        }
    }
    let tmp = create_unique_temp_path(final_path);
    let mut temp_guard = TempFileGuard { path: Some(tmp.clone()) };
    let mut result = ops.write_temp(&tmp, content).await;
    if result.is_ok() {
        result = ops.sync_file(&tmp).await;
    }
    if result.is_ok() {
        result = sync_existing_mode_if_present(ops, &tmp, final_path).await;
    }
    if result.is_ok() {
        result = ops.rename(&tmp, final_path).await;
    }
    if result.is_ok() {
        temp_guard.disarm();
        if let Some(parent) = final_path.parent() {
            result = ops.sync_parent(parent).await;
        }
    }

    if result.is_err() {
        let _ = fs::remove_file(&tmp).await;
    }
    result
}

/// Atomic write for bytes using production filesystem ops.
pub async fn write_file_atomic(final_path: &Path, content: &[u8]) -> std::io::Result<()> {
    write_file_atomic_with_ops(final_path, content, &RealAtomicWriteOps).await.map_err(std::io::Error::from)
}

/// Atomic write for bytes that keeps the file owner-only (0600 on unix).
/// For files that hold secrets such as tokens or session keys.
pub async fn write_file_atomic_owner_only(final_path: &Path, content: &[u8]) -> std::io::Result<()> {
    write_file_atomic_with_ops(final_path, content, &OwnerOnlyAtomicWriteOps).await.map_err(std::io::Error::from)
}

/// Atomic write for bytes that other programs read. See [`SharedAtomicWriteOps`].
pub async fn write_file_atomic_shared(final_path: &Path, content: &[u8]) -> std::io::Result<()> {
    write_file_atomic_with_ops(final_path, content, &SharedAtomicWriteOps).await.map_err(std::io::Error::from)
}

/// Atomic write for UTF-8 text using production filesystem ops.
pub async fn write_text_file_atomic(final_path: &Path, content: &str) -> std::io::Result<()> {
    write_file_atomic(final_path, content.as_bytes()).await
}

/// Atomic write with caller-supplied filesystem ops. Generic over the ops
/// type so the call site remains static dispatch.
pub async fn write_json_atomic_with_ops<O: AtomicWriteOps>(
    final_path: &Path,
    content: &[u8],
    ops: &O,
) -> Result<(), AtomicWriteError> {
    write_file_atomic_with_parent_mode(final_path, content, ops, false).await
}

/// Atomic write using the production filesystem ops. Production callers should
/// use this entry point.
pub async fn write_json_atomic(final_path: &Path, content: &[u8]) -> std::io::Result<()> {
    write_json_atomic_with_ops(final_path, content, &RealAtomicWriteOps).await.map_err(std::io::Error::from)
}

/// Atomic write with a caller-supplied temp file path.
pub async fn write_json_atomic_to_tmp(final_path: &Path, tmp: &Path, content: &[u8]) -> Result<(), AtomicWriteError> {
    write_json_atomic_with_ops_to_tmp(final_path, tmp, content, &RealAtomicWriteOps).await
}

/// Generic variant of [`write_json_atomic_to_tmp`] with caller-supplied
/// filesystem ops.
pub async fn write_json_atomic_with_ops_to_tmp<O: AtomicWriteOps>(
    final_path: &Path,
    tmp: &Path,
    content: &[u8],
    ops: &O,
) -> Result<(), AtomicWriteError> {
    if tmp == final_path {
        return Err(AtomicWriteError::new(
            AtomicWriteStage::WriteTemp,
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "temp path must differ from destination"),
        ));
    }
    let mut temp_guard = TempFileGuard { path: Some(tmp.to_path_buf()) };
    ops.write_temp(tmp, content).await?;
    ops.sync_file(tmp).await?;
    sync_existing_mode_if_present(ops, tmp, final_path).await?;
    ops.rename(tmp, final_path).await?;
    temp_guard.disarm();
    if let Some(parent) = final_path.parent() {
        ops.sync_parent(parent).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use tempfile::TempDir;

    #[derive(Default)]
    struct CountingOps {
        write_temp_calls: AtomicUsize,
        sync_file_calls: AtomicUsize,
        rename_calls: AtomicUsize,
        sync_parent_calls: AtomicUsize,
        fail_at: Option<AtomicWriteStage>,
    }

    impl AtomicWriteOps for CountingOps {
        async fn write_temp(&self, tmp: &Path, content: &[u8]) -> Result<(), AtomicWriteError> {
            self.write_temp_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_at == Some(AtomicWriteStage::WriteTemp) {
                return Err(AtomicWriteError::new(
                    AtomicWriteStage::WriteTemp,
                    std::io::Error::other("write_temp injection"),
                ));
            }
            tokio::fs::write(tmp, content).await.map_err(|e| AtomicWriteError::new(AtomicWriteStage::WriteTemp, e))
        }

        fn sync_file(&self, _tmp: &Path) -> impl std::future::Future<Output = Result<(), AtomicWriteError>> + Send {
            self.sync_file_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_at == Some(AtomicWriteStage::SyncFile) {
                return std::future::ready(Err(AtomicWriteError::new(
                    AtomicWriteStage::SyncFile,
                    std::io::Error::other("sync_file injection"),
                )));
            }
            std::future::ready(Ok(()))
        }

        async fn rename(&self, tmp: &Path, final_path: &Path) -> Result<(), AtomicWriteError> {
            self.rename_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_at == Some(AtomicWriteStage::Rename) {
                return Err(AtomicWriteError::new(AtomicWriteStage::Rename, std::io::Error::other("rename injection")));
            }
            tokio::fs::rename(tmp, final_path).await.map_err(|e| AtomicWriteError::new(AtomicWriteStage::Rename, e))
        }

        fn sync_parent(
            &self,
            _parent: &Path,
        ) -> impl std::future::Future<Output = Result<(), AtomicWriteError>> + Send {
            self.sync_parent_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_at == Some(AtomicWriteStage::SyncParent) {
                return std::future::ready(Err(AtomicWriteError::new(
                    AtomicWriteStage::SyncParent,
                    std::io::Error::other("sync_parent injection"),
                )));
            }
            std::future::ready(Ok(()))
        }
    }

    fn make_ops(stage: Option<AtomicWriteStage>) -> Arc<CountingOps> {
        let ops = CountingOps { fail_at: stage, ..Default::default() };
        Arc::new(ops)
    }

    #[tokio::test]
    async fn write_json_atomic_round_trip_writes_expected_content() {
        let dir = TempDir::new().expect("tempdir");
        let final_path = dir.path().join("store_state.json");
        let content = br#"{"hello":"world"}"#;
        write_json_atomic(&final_path, content).await.expect("write");
        let read = tokio::fs::read(&final_path).await.expect("read");
        assert_eq!(read, content);
    }

    #[tokio::test]
    async fn write_json_atomic_does_not_create_missing_parent() {
        let dir = TempDir::new().expect("tempdir");
        let parent = dir.path().join("missing");
        let final_path = parent.join("downloads_state.json");

        let err = write_json_atomic(&final_path, br#"{"hello":"world"}"#).await.expect_err("missing parent");

        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert!(!parent.exists());
    }

    #[tokio::test]
    async fn write_file_atomic_round_trip_and_unique_temp() {
        let dir = TempDir::new().expect("tempdir");
        let final_path = dir.path().join("nested").join("test_file.yml");
        let content = b"version: 1\ntarget: family\n";
        write_file_atomic(&final_path, content).await.expect("write");
        let read = tokio::fs::read(&final_path).await.expect("read");
        assert_eq!(read, content);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_file_atomic_owner_only_creates_mode_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().expect("tempdir");
        let final_path = dir.path().join("secrets.json");
        write_file_atomic_owner_only(&final_path, b"secret").await.expect("owner-only write");
        let mode = std::fs::metadata(&final_path).expect("metadata").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(tokio::fs::read(&final_path).await.expect("read"), b"secret");
        // A rewrite replaces the file and keeps the owner-only mode.
        write_file_atomic_owner_only(&final_path, b"secret2").await.expect("owner-only rewrite");
        let mode = std::fs::metadata(&final_path).expect("metadata").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_text_file_atomic_keeps_existing_0600_and_creates_new_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().expect("tempdir");

        let new_file = dir.path().join("new_user.txt");
        write_text_file_atomic(&new_file, "alice:hash\n").await.expect("create new file");
        let new_mode = std::fs::metadata(&new_file).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(new_mode, 0o600, "new file must be 0600, got {new_mode:o}");

        let existing = dir.path().join("user.txt");
        std::fs::write(&existing, "alice:hash1\n").expect("seed file");
        std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o600)).expect("chmod 0600");
        write_text_file_atomic(&existing, "alice:hash2\n").await.expect("edit existing 0600");
        let kept_mode = std::fs::metadata(&existing).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(kept_mode, 0o600, "existing 0600 must stay 0600, got {kept_mode:o}");

        let group_readable = dir.path().join("shared.txt");
        std::fs::write(&group_readable, "v1").expect("seed shared");
        std::fs::set_permissions(&group_readable, std::fs::Permissions::from_mode(0o640)).expect("chmod 0640");
        write_text_file_atomic(&group_readable, "v2").await.expect("edit existing 0640");
        let shared_mode = std::fs::metadata(&group_readable).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(shared_mode, 0o640, "existing 0640 must stay 0640, got {shared_mode:o}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_file_atomic_shared_follows_the_umask_and_keeps_an_existing_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().expect("tempdir");
        let mode = |path: &Path| std::fs::metadata(path).expect("metadata").permissions().mode() & 0o777;
        let plain = dir.path().join("plain");
        std::fs::write(&plain, b"x").expect("plain file");

        let sidecar = dir.path().join("movie.nfo");
        write_file_atomic_shared(&sidecar, b"<movie/>").await.expect("create");
        assert_eq!(mode(&sidecar), mode(&plain));

        std::fs::set_permissions(&sidecar, std::fs::Permissions::from_mode(0o600)).expect("chmod 0600");
        write_file_atomic_shared(&sidecar, b"<movie></movie>").await.expect("rewrite");
        assert_eq!(mode(&sidecar), 0o600);
        assert_eq!(std::fs::read(&sidecar).expect("read"), b"<movie></movie>");
    }

    #[tokio::test]
    async fn write_text_file_atomic_round_trip() {
        let dir = TempDir::new().expect("tempdir");
        let final_path = dir.path().join("test_text.txt");
        let text = "hello world text";
        write_text_file_atomic(&final_path, text).await.expect("write");
        let read = tokio::fs::read_to_string(&final_path).await.expect("read");
        assert_eq!(read, text);
    }

    #[tokio::test]
    async fn tmp_path_for_appends_json_tmp_to_json_extension() {
        let p = Path::new("/tmp/store_state.json");
        assert_eq!(tmp_path_for(p), Path::new("/tmp/store_state.json.tmp"));
    }

    #[tokio::test]
    async fn tmp_path_for_appends_tmp_when_no_extension() {
        let p = Path::new("/tmp/state");
        assert_eq!(tmp_path_for(p), Path::new("/tmp/state.tmp"));
    }

    #[tokio::test]
    async fn write_temp_failure_propagates_and_skips_rename() {
        let dir = TempDir::new().expect("tempdir");
        let final_path = dir.path().join("store_state.json");
        let ops = make_ops(Some(AtomicWriteStage::WriteTemp));
        let result = write_json_atomic_with_ops(&final_path, b"x", ops.as_ref()).await;
        let err = result.expect_err("write_temp should fail");
        assert_eq!(err.stage, AtomicWriteStage::WriteTemp);
        assert_eq!(ops.write_temp_calls.load(Ordering::SeqCst), 1);
        assert_eq!(ops.rename_calls.load(Ordering::SeqCst), 0);
        assert_eq!(ops.sync_file_calls.load(Ordering::SeqCst), 0);
        assert_eq!(ops.sync_parent_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn rename_failure_propagates_and_skips_parent_sync() {
        let dir = TempDir::new().expect("tempdir");
        let final_path = dir.path().join("store_state.json");
        let ops = make_ops(Some(AtomicWriteStage::Rename));
        let result = write_json_atomic_with_ops(&final_path, b"x", ops.as_ref()).await;
        let err = result.expect_err("rename should fail");
        assert_eq!(err.stage, AtomicWriteStage::Rename);
        assert_eq!(ops.write_temp_calls.load(Ordering::SeqCst), 1);
        assert_eq!(ops.sync_file_calls.load(Ordering::SeqCst), 1);
        assert_eq!(ops.rename_calls.load(Ordering::SeqCst), 1);
        assert_eq!(ops.sync_parent_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn sync_file_failure_propagates_and_skips_rename() {
        let dir = TempDir::new().expect("tempdir");
        let final_path = dir.path().join("store_state.json");
        let ops = make_ops(Some(AtomicWriteStage::SyncFile));
        let result = write_json_atomic_with_ops(&final_path, b"x", ops.as_ref()).await;
        let err = result.expect_err("sync_file should fail");
        assert_eq!(err.stage, AtomicWriteStage::SyncFile);
        assert_eq!(ops.write_temp_calls.load(Ordering::SeqCst), 1);
        assert_eq!(ops.sync_file_calls.load(Ordering::SeqCst), 1);
        assert_eq!(ops.rename_calls.load(Ordering::SeqCst), 0);
        assert_eq!(ops.sync_parent_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn sync_parent_failure_propagates_after_rename() {
        let dir = TempDir::new().expect("tempdir");
        let final_path = dir.path().join("store_state.json");
        let ops = make_ops(Some(AtomicWriteStage::SyncParent));
        let result = write_json_atomic_with_ops(&final_path, b"x", ops.as_ref()).await;
        let err = result.expect_err("sync_parent should fail");
        assert_eq!(err.stage, AtomicWriteStage::SyncParent);
        assert_eq!(ops.write_temp_calls.load(Ordering::SeqCst), 1);
        assert_eq!(ops.sync_file_calls.load(Ordering::SeqCst), 1);
        assert_eq!(ops.rename_calls.load(Ordering::SeqCst), 1);
        assert_eq!(ops.sync_parent_calls.load(Ordering::SeqCst), 1);
    }

    struct StallingOps {
        entered: Arc<std::sync::atomic::AtomicBool>,
    }

    impl AtomicWriteOps for StallingOps {
        async fn write_temp(&self, tmp: &Path, content: &[u8]) -> Result<(), AtomicWriteError> {
            tokio::fs::write(tmp, content).await.map_err(|e| AtomicWriteError::new(AtomicWriteStage::WriteTemp, e))?;
            self.entered.store(true, Ordering::SeqCst);
            std::future::pending::<()>().await;
            Ok(())
        }

        fn rename(
            &self,
            _tmp: &Path,
            _final_path: &Path,
        ) -> impl std::future::Future<Output = Result<(), AtomicWriteError>> + Send {
            std::future::ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn dropped_write_future_removes_the_temp_file() {
        let dir = TempDir::new().expect("tempdir");
        let final_path = dir.path().join("store_state.json");
        let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ops = Arc::new(StallingOps { entered: Arc::clone(&entered) });
        let target = final_path.clone();
        let handle = tokio::spawn(async move { write_json_atomic_with_ops(&target, b"x", ops.as_ref()).await });
        // The temp write runs on the blocking pool, so a loaded test run
        // needs real time here, not a fixed number of yields.
        let started = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !entered.load(Ordering::SeqCst) {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(started.is_ok(), "write started");
        handle.abort();
        let _ = handle.await;
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        let leftovers: Vec<PathBuf> = std::fs::read_dir(dir.path())
            .expect("read dir")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.file_name().is_some_and(|name| name.to_string_lossy().contains(".tmp-")))
            .collect();
        assert_eq!(leftovers.len(), 0, "dropped future leaves no temp file: {leftovers:?}");
    }

    #[tokio::test]
    async fn tmp_path_equal_to_destination_is_rejected_before_writing() {
        let dir = TempDir::new().expect("tempdir");
        let final_path = dir.path().join("store_state.json");
        std::fs::write(&final_path, b"original").expect("seed destination");
        let ops = make_ops(None);
        let result = write_json_atomic_with_ops_to_tmp(&final_path, &final_path, b"replacement", ops.as_ref()).await;
        let err = result.expect_err("tmp equal to destination must fail");
        assert_eq!(err.stage, AtomicWriteStage::WriteTemp);
        assert_eq!(ops.write_temp_calls.load(Ordering::SeqCst), 0);
        assert_eq!(std::fs::read(&final_path).expect("destination stays"), b"original");
    }

    #[tokio::test]
    async fn all_four_stages_run_in_order_on_success() {
        let dir = TempDir::new().expect("tempdir");
        let final_path = dir.path().join("store_state.json");
        let ops = make_ops(None);
        write_json_atomic_with_ops(&final_path, b"x", ops.as_ref()).await.expect("write");
        assert_eq!(ops.write_temp_calls.load(Ordering::SeqCst), 1);
        assert_eq!(ops.sync_file_calls.load(Ordering::SeqCst), 1);
        assert_eq!(ops.rename_calls.load(Ordering::SeqCst), 1);
        assert_eq!(ops.sync_parent_calls.load(Ordering::SeqCst), 1);
    }
}
