//! Helpers for tests that start a script in place of ffmpeg.

use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

/// Writes `body` to `path` as an executable script.
///
/// A child process does the writing. If the test process wrote the file itself, another test
/// thread that forks at that moment would hand the open write descriptor to its child, and
/// starting the script would fail with `ETXTBSY` until that child calls `exec`.
///
/// # Panics
/// Panics when the script cannot be written.
pub fn write_executable_script(path: &Path, body: &str) {
    let mut writer = Command::new("sh")
        .args(["-c", "cat > \"$1\" && chmod 755 -- \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .expect("sh starts");
    let written = writer.stdin.take().expect("piped stdin").write_all(body.as_bytes());
    let status = writer.wait().expect("sh ends");
    assert!(status.success() && written.is_ok(), "script {} is written: {status}, {written:?}", path.display());
}
