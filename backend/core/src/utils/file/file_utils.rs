use crate::utils::debug_if_enabled;
use log::{debug, error, trace, warn};
use path_clean::PathClean;
use shared::{
    defaults::{
        API_PROXY_FILE, CONFIG_FILE, CONFIG_PATH, DEFAULT_WEB_DIR, FAILOVER_DIR, FAILOVER_FILE, MAPPING_FILE,
        SOURCE_FILE, TEMPLATE_FILE, USER_FILE, USER_GROUP_FILE,
    },
    error::{str_to_io_error, TuliproxError},
    utils::{DEFAULT_HOME_ENV_VAR, DEFAULT_WEB_ROOT_ENV_VAR},
};
use std::{
    borrow::Cow,
    collections::HashSet,
    env, fs,
    fs::{File, OpenOptions},
    io::Read,
    path::{Component, Path, PathBuf},
};
use tokio::fs as tokio_fs;

pub const IO_BUFFER_SIZE: usize = 256 * 1024; // 256kb

pub fn file_writer<W>(w: W) -> std::io::BufWriter<W>
where
    W: std::io::Write,
{
    std::io::BufWriter::with_capacity(IO_BUFFER_SIZE, w)
}

pub fn file_reader<R>(r: R) -> std::io::BufReader<R>
where
    R: std::io::Read,
{
    std::io::BufReader::with_capacity(IO_BUFFER_SIZE, r)
}

pub fn async_file_writer<W>(w: W) -> tokio::io::BufWriter<W>
where
    W: tokio::io::AsyncWrite,
{
    tokio::io::BufWriter::with_capacity(IO_BUFFER_SIZE, w)
}

pub fn async_file_reader<R>(r: R) -> tokio::io::BufReader<R>
where
    R: tokio::io::AsyncRead,
{
    tokio::io::BufReader::with_capacity(IO_BUFFER_SIZE, r)
}

pub fn get_exe_path() -> PathBuf {
    let default_path = std::path::PathBuf::from("./");
    let current_exe = std::env::current_exe();
    match current_exe {
        Ok(exe) => match fs::read_link(&exe) {
            Ok(f) => f.parent().map_or(default_path, std::path::Path::to_path_buf),
            Err(_) => exe.parent().map_or(default_path, std::path::Path::to_path_buf),
        },
        Err(_) => default_path,
    }
}

pub fn get_home_path() -> PathBuf {
    std::env::var(DEFAULT_HOME_ENV_VAR).ok().filter(|p| !p.trim().is_empty()).map_or_else(get_exe_path, PathBuf::from)
}

pub fn get_default_web_root_path() -> PathBuf { get_default_web_root_path_for_home(get_home_path().as_path()) }

pub fn get_default_web_root_path_for_home(home_path: &Path) -> PathBuf {
    if let Some(web_root) = env::var(DEFAULT_WEB_ROOT_ENV_VAR).ok().filter(|p| !p.trim().is_empty()) {
        let configured = PathBuf::from(web_root);
        return if configured.is_absolute() { configured } else { home_path.join(configured) };
    }
    get_default_path_for_home(home_path, DEFAULT_WEB_DIR)
}

pub fn get_default_path(file: &str) -> PathBuf { get_default_path_for_home(get_home_path().as_path(), file) }

pub fn get_default_path_for_home(home_path: &Path, file: &str) -> PathBuf { home_path.join(file) }

pub fn get_default_file_path(config_path: &str, file: &str) -> String {
    let path: PathBuf = PathBuf::from(config_path);
    path.join(file).to_str().unwrap_or(file).to_string()
}

#[inline]
pub fn get_default_user_file_path(config_path: &str) -> String { get_default_file_path(config_path, USER_FILE) }

#[inline]
pub fn get_default_user_group_file_path(config_path: &str) -> String {
    get_default_file_path(config_path, USER_GROUP_FILE)
}

#[inline]
pub fn get_default_config_path() -> String { get_default_path(CONFIG_PATH).to_str().unwrap_or(CONFIG_PATH).to_string() }

#[inline]
pub fn get_default_config_file_path(config_path: &str) -> String { get_default_file_path(config_path, CONFIG_FILE) }

#[inline]
pub fn get_default_sources_file_path(config_path: &str) -> String { get_default_file_path(config_path, SOURCE_FILE) }

#[inline]
pub fn get_default_mappings_path(config_path: &str) -> String { get_default_file_path(config_path, MAPPING_FILE) }

#[inline]
pub fn get_default_templates_path(config_path: &str) -> String { get_default_file_path(config_path, TEMPLATE_FILE) }

#[inline]
pub fn get_default_failover_path(config_path: &str) -> String { get_default_file_path(config_path, FAILOVER_FILE) }

fn resolve_config_scoped_path(config_path: &str, candidate: &str) -> String {
    let candidate_path = PathBuf::from(candidate.trim()).clean();
    if candidate_path.is_absolute() {
        return candidate_path.to_string_lossy().to_string();
    }

    let config_dir = PathBuf::from(config_path).clean();
    let relative = if let Some(config_dir_name) = config_dir.file_name() {
        candidate_path
            .strip_prefix(Path::new(config_dir_name))
            .map_or_else(|_| candidate_path.clone(), Path::to_path_buf)
    } else {
        candidate_path.clone()
    };

    config_dir.join(relative).clean().to_string_lossy().to_string()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailoverSource {
    File(PathBuf),
    Directory(PathBuf),
}

impl FailoverSource {
    #[must_use]
    pub fn path(&self) -> &Path {
        match self {
            Self::File(path) | Self::Directory(path) => path,
        }
    }

    #[must_use]
    pub const fn is_directory(&self) -> bool { matches!(self, Self::Directory(_)) }
}

/// Resolves where the failover overrides live. A configured path (CLI value first, then `failover_path`) wins and is
/// resolved against the config dir. Without one, `failover.yml` is preferred, then `failover.d/`, else `failover.yml`.
pub fn resolve_failover_path(config_path: &str, configured: Option<&str>) -> FailoverSource {
    if let Some(configured) = configured.map(str::trim).filter(|path| !path.is_empty()) {
        let resolved = PathBuf::from(resolve_config_scoped_path(config_path, configured));
        let looks_like_directory = resolved.is_dir()
            || configured.ends_with('/')
            || configured.ends_with('\\')
            || resolved.extension().is_some_and(|ext| ext == "d");
        return if looks_like_directory { FailoverSource::Directory(resolved) } else { FailoverSource::File(resolved) };
    }

    let default_file = PathBuf::from(get_default_failover_path(config_path));
    let default_dir = PathBuf::from(get_default_file_path(config_path, FAILOVER_DIR));
    if default_file.is_file() {
        if default_dir.is_dir() {
            warn!(
                "Both {} and {} exist, ignoring directory {}",
                default_file.display(),
                default_dir.display(),
                default_dir.display()
            );
        }
        FailoverSource::File(default_file)
    } else if default_dir.is_dir() {
        FailoverSource::Directory(default_dir)
    } else {
        FailoverSource::File(default_file)
    }
}

#[inline]
pub fn resolve_override_dir(config_path: &str) -> PathBuf {
    PathBuf::from(resolve_config_scoped_path(config_path, "overrides"))
}

#[inline]
pub fn resolve_storage_dir(storage_path: &str, config_storage_dir: &str) -> PathBuf {
    if storage_path.trim().is_empty() {
        PathBuf::from(config_storage_dir)
    } else {
        PathBuf::from(storage_path)
    }
}

#[inline]
pub fn resolve_mapping_file_path(config_path: &str, mapping_path: Option<&str>) -> String {
    let configured = mapping_path.map(str::trim).filter(|path| !path.is_empty()).map(ToString::to_string);
    let candidate = if shared::defaults::is_blank_or_default_mapping_path(&configured) {
        get_default_mappings_path(config_path)
    } else {
        configured.unwrap_or_else(|| get_default_mappings_path(config_path))
    };
    resolve_config_scoped_path(config_path, &candidate)
}

#[inline]
pub fn resolve_template_file_path(config_path: &str, template_path: Option<&str>) -> String {
    let configured = template_path.map(str::trim).filter(|path| !path.is_empty()).map(ToString::to_string);
    let candidate = if shared::defaults::is_blank_or_default_template_path(&configured) {
        get_default_templates_path(config_path)
    } else {
        configured.unwrap_or_else(|| get_default_templates_path(config_path))
    };
    resolve_config_scoped_path(config_path, &candidate)
}

#[inline]
pub fn resolve_template_persist_file_path(template_path: Option<&str>, config_path: &str) -> String {
    let raw_candidate = template_path
        .filter(|path| !path.trim().is_empty())
        .map_or_else(|| get_default_templates_path(config_path), ToString::to_string);
    let candidate = resolve_template_file_path(config_path, Some(raw_candidate.as_str()));
    let path = PathBuf::from(&candidate);

    if path.exists() {
        if path.is_dir() {
            return path.join(TEMPLATE_FILE).to_string_lossy().to_string();
        }
        return path.to_string_lossy().to_string();
    }

    let looks_like_directory = raw_candidate.ends_with('/')
        || raw_candidate.ends_with('\\')
        || path.extension().is_none()
        || path.extension().is_some_and(|ext| ext == "d");

    if looks_like_directory {
        path.join(TEMPLATE_FILE).to_string_lossy().to_string()
    } else {
        path.to_string_lossy().to_string()
    }
}

fn absolutize_clean(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    abs.clean()
}

fn canonicalize_with_existing_ancestor(path: &Path) -> Result<PathBuf, TuliproxError> {
    let mut current = path;
    let mut tail = Vec::new();
    while !current.exists() {
        let Some(name) = current.file_name() else {
            break;
        };
        let Some(parent) = current.parent() else {
            break;
        };
        tail.push(name.to_os_string());
        current = parent;
    }

    let mut resolved = if current.exists() {
        fs::canonicalize(current).map_err(|err| {
            TuliproxError::Config(format!("Failed to validate template_path inside config directory: {err}"))
        })?
    } else {
        current.to_path_buf()
    };
    for segment in tail.into_iter().rev() {
        resolved.push(segment);
    }
    Ok(resolved)
}

/// Resolves `template_path` for persistence and ensures it stays inside `config_path`.
pub fn resolve_contained_template_persist_file_path(
    template_path: Option<&str>,
    config_path: &Path,
) -> Result<PathBuf, TuliproxError> {
    let raw_resolved =
        PathBuf::from(resolve_template_persist_file_path(template_path, config_path.to_string_lossy().as_ref()));
    let norm_base = absolutize_clean(config_path);
    let norm_resolved = absolutize_clean(&raw_resolved);
    let canon_base = canonicalize_with_existing_ancestor(&norm_base)?;
    let canon_resolved = canonicalize_with_existing_ancestor(&norm_resolved)?;

    let base_components: Vec<Component<'_>> = canon_base.components().collect();
    let resolved_components: Vec<Component<'_>> = canon_resolved.components().collect();
    let contained = resolved_components.len() > base_components.len()
        && resolved_components[..base_components.len()] == base_components[..]
        && !resolved_components[base_components.len()..]
            .iter()
            .any(|component| matches!(component, Component::Prefix(_) | Component::RootDir | Component::ParentDir));

    if !contained {
        return Err(TuliproxError::Config("template_path must resolve inside the config directory".to_string()));
    }

    Ok(raw_resolved.clean())
}

/// Canonicalizes `candidate` and `root_dir` and returns the canonical path only when
/// `candidate` is an existing regular file strictly inside `root_dir`.
#[must_use]
pub fn resolve_contained_existing_file(candidate: &Path, root_dir: &Path) -> Option<PathBuf> {
    if candidate.components().any(|component| matches!(component, Component::ParentDir)) {
        return None;
    }
    let canon_root = fs::canonicalize(root_dir).ok()?;
    let canon_file = fs::canonicalize(candidate).ok()?;
    let root_components: Vec<Component<'_>> = canon_root.components().collect();
    let file_components: Vec<Component<'_>> = canon_file.components().collect();
    let contained = file_components.len() > root_components.len()
        && file_components[..root_components.len()] == root_components[..]
        && !file_components[root_components.len()..]
            .iter()
            .any(|component| matches!(component, Component::Prefix(_) | Component::RootDir | Component::ParentDir));
    (contained && canon_file.is_file()).then_some(canon_file)
}

#[inline]
pub fn get_default_api_proxy_config_path(config_path: &str) -> String {
    get_default_file_path(config_path, API_PROXY_FILE)
}

pub fn resolve_directory_path(input: &str) -> String {
    let current_dir = std::env::current_dir().unwrap_or_default();

    if input.is_empty() {
        return String::from(current_dir.to_str().unwrap_or("."));
    }

    let input_path = PathBuf::from(input);
    if let Err(e) = fs::create_dir_all(&input_path) {
        error!("Failed to create directory: {} - {e}", input_path.display());
    }

    let resolved_path = fs::metadata(&input_path).ok().and_then(|md| {
        if md.is_dir() && !md.permissions().readonly() {
            input_path.canonicalize().ok()
        } else {
            error!("Path not found or not writable: {}", input_path.display());
            None
        }
    });

    let final_path = resolved_path.unwrap_or_else(|| current_dir.join(input));

    final_path.canonicalize().map_or_else(
        |_| {
            error!("Path not found {}", final_path.display());
            String::from("./")
        },
        |ap| String::from(ap.to_str().unwrap_or("./")),
    )
}

pub fn file_exists(path: &str) -> bool { std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file()) }

pub async fn file_exists_async(path: &Path) -> bool { tokio::fs::try_exists(path).await.unwrap_or(false) }

#[inline]
pub fn open_file(file_name: &Path) -> Result<File, std::io::Error> { File::open(file_name) }

pub async fn persist_file(persist_file: Option<PathBuf>, text: &str) {
    if let Some(path_buf) = persist_file {
        let filename = &path_buf.to_str().unwrap_or("?");
        match tokio::fs::write(&path_buf, text).await {
            Ok(()) => debug!("persisted: {filename}"),
            Err(e) => error!("failed to persist file {filename}, {e}"),
        }
    }
}

pub fn prepare_persist_path(file_name: &str, date_prefix: &str) -> PathBuf {
    let now = chrono::Local::now();
    let timestamp = format!("{date_prefix}{}", now.format("%Y%m%d_%H%M%S"));
    let persist_filename = file_name.replace("{}", &timestamp);
    std::path::PathBuf::from(persist_filename)
}

/// The storage directory name of a target: every space becomes an
/// underscore. Two target names that normalize to the same value
/// share one storage directory, so config validation rejects them.
pub fn normalize_target_storage_name(target_name: &str) -> String { target_name.replace(' ', "_") }

pub fn get_file_path(wd: &str, path: Option<PathBuf>) -> Option<PathBuf> {
    path.and_then(|p| {
        if p.is_relative() {
            let base = PathBuf::from(wd).clean();
            let joined = base.join(&p).clean();
            // Relative segments like ../ must not escape the working directory
            if joined.starts_with(&base) {
                Some(joined)
            } else {
                warn!("Relative path escapes working directory and is ignored: {}", p.display());
                None
            }
        } else {
            Some(p)
        }
    })
}

pub fn add_prefix_to_filename(path: &Path, prefix: &str, ext: Option<&str>) -> PathBuf {
    let file_name = path.file_name().unwrap_or_default();
    let new_file_name = format!("{}{}", prefix, file_name.to_string_lossy());
    let result = path.with_file_name(new_file_name);
    match ext {
        None => result,
        Some(extension) => result.with_extension(extension),
    }
}

pub fn path_exists(file_path: &Path) -> bool {
    if let Ok(metadata) = fs::metadata(file_path) {
        return metadata.is_file();
    }
    false
}

pub fn check_write(res: &std::io::Result<()>) -> Result<(), std::io::Error> {
    match res {
        Ok(()) => Ok(()),
        Err(_) => Err(str_to_io_error("Unable to write file")),
    }
}

// pub fn append_extension(path: &Path, ext: &str) -> PathBuf {
//     let extension = path.extension().map(|ext| ext.to_str().unwrap_or(""));
//     path.with_extension(format!("{}{ext}", &extension.unwrap_or_default()))
// }

#[inline]
pub fn sanitize_filename(file_name: &str) -> String {
    file_name.chars().map(|c| if c.is_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect()
}

#[inline]
pub fn append_or_create_file(path: &Path) -> std::io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

#[inline]
pub async fn async_append_or_create_file(path: &Path) -> std::io::Result<tokio::fs::File> {
    tokio::fs::OpenOptions::new().create(true).append(true).open(path).await
}

#[inline]
pub async fn create_new_file_for_write(path: &Path) -> tokio::io::Result<tokio_fs::File> {
    tokio_fs::OpenOptions::new().write(true).create(true).truncate(true).open(path).await
}

#[inline]
pub fn create_new_file_for_read_write(path: &Path) -> std::io::Result<File> {
    OpenOptions::new().read(true).write(true).create(true).truncate(true).open(path)
}

#[inline]
pub fn open_read_write_file(path: &Path) -> std::io::Result<File> {
    OpenOptions::new().read(true).write(true).create(false).truncate(false).open(path)
}

#[inline]
pub fn open_readonly_file(path: &Path) -> std::io::Result<File> {
    OpenOptions::new().read(true).write(false).truncate(false).create(false).open(path)
}

#[inline]
pub async fn async_open_readonly_file(path: &Path) -> std::io::Result<tokio::fs::File> {
    tokio::fs::OpenOptions::new().read(true).write(false).truncate(false).create(false).open(path).await
}

/// Resolves a batch CSV URI to a filesystem path.
///
/// Pure path arithmetic over the `batch://` scheme - no storage is touched - so
/// it belongs here rather than in the repository layer, which the configuration
/// model must not depend on.
pub fn get_csv_file_path(file_uri: &str) -> Result<PathBuf, std::io::Error> {
    // Handle batch:// scheme: strip prefix and treat remainder as file path.
    if let Some(path_str) = file_uri.strip_prefix(shared::utils::BATCH_SCHEME_PREFIX) {
        let path = Path::new(path_str);
        return if path.is_absolute() { Ok(path.to_path_buf()) } else { resolve_relative_path(path_str) };
    }
    let raw_path = Path::new(file_uri);
    if raw_path.is_absolute() {
        return Ok(raw_path.to_path_buf());
    }
    if file_uri.parse::<url::Url>().is_ok() {
        Err(shared::error::string_to_io_error(format!(
            "Unsupported URL scheme for batch CSV, use batch:// instead: {file_uri}"
        )))
    } else {
        resolve_relative_path(file_uri)
    }
}

/// The parent of `path`, or `.` when it has none.
///
/// Used wherever a file has to be published and then its directory entry
/// synchronized: an empty parent means "the current directory", not "no parent".
pub fn parent_or_dot(path: &Path) -> &Path {
    path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."))
}

pub fn same_parent_directory(left: &Path, right: &Path) -> bool { parent_or_dot(left) == parent_or_dot(right) }

/// Rejects a staging/published pair that a rename cannot atomically publish.
pub fn require_same_parent_directory(staging: &Path, published: &Path) -> std::io::Result<()> {
    if same_parent_directory(staging, published) {
        Ok(())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "staging path {} and published path {} must share one parent directory",
                staging.display(),
                published.display()
            ),
        ))
    }
}

/// Moves a complete staging file onto its final name in one operation.
///
/// Both paths must share one parent directory, so the move never
/// degrades into a copy and a crash cannot leave partial contents
/// at the final name. With `replace_existing` false an occupied
/// destination answers `AlreadyExists` and stays exact; with true
/// an occupied destination is replaced. On Windows the move runs
/// write-through either way, which is the durability step for the
/// final name. On the Unix hard-link fallback the destination is
/// published first and the staging name is removed afterwards on
/// a best-effort basis, so `Ok(())` means the destination was
/// published and the staging name may still remain when its
/// removal fails; callers that own the staging name may need to
/// clean it up themselves. A platform with no safe move answers
/// `Unsupported` and creates no destination.
pub fn move_file_platform(source: &Path, destination: &Path, replace_existing: bool) -> std::io::Result<()> {
    require_same_parent_directory(source, destination)?;
    move_file_platform_inner(source, destination, replace_existing)
}

/// Gives a file a new name on the same file system, also in another
/// directory. An occupied name answers `AlreadyExists`. Without a rename in
/// one step the old name can stay behind, see [`move_file_platform`], so
/// `source` has to be a name that only the caller uses.
pub fn move_file_to_free_name(source: &Path, destination: &Path) -> std::io::Result<()> {
    move_file_platform_inner(source, destination, false)
}

/// Like [`move_file_to_free_name`], but always in one step, so it is safe for
/// names that others use. `false` when the system or the file system cannot
/// do that; nothing was changed then.
#[cfg(target_os = "linux")]
pub fn rename_to_free_name(source: &Path, destination: &Path) -> std::io::Result<bool> {
    supported(renameat2(source, destination, libc::RENAME_NOREPLACE))
}

#[cfg(windows)]
pub fn rename_to_free_name(source: &Path, destination: &Path) -> std::io::Result<bool> {
    move_file_platform_inner(source, destination, false).map(|()| true)
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn rename_to_free_name(_source: &Path, _destination: &Path) -> std::io::Result<bool> { Ok(false) }

/// Swaps the names of two files in one step, so both names exist all the
/// time. `false` when the system or the file system cannot do that.
#[cfg(target_os = "linux")]
pub fn exchange_files(first: &Path, second: &Path) -> std::io::Result<bool> {
    supported(renameat2(first, second, libc::RENAME_EXCHANGE))
}

/// `false` when the kernel or the file system does not know the flag.
#[cfg(target_os = "linux")]
fn supported(result: std::io::Result<()>) -> std::io::Result<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(err) if matches!(err.raw_os_error(), Some(libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP)) => Ok(false),
        Err(err) => Err(err),
    }
}

#[cfg(not(target_os = "linux"))]
pub fn exchange_files(_first: &Path, _second: &Path) -> std::io::Result<bool> { Ok(false) }

#[cfg(target_os = "linux")]
fn move_file_platform_inner(source: &Path, destination: &Path, replace_existing: bool) -> std::io::Result<()> {
    if replace_existing {
        return fs::rename(source, destination);
    }
    move_file_no_replace_linux(source, destination)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn move_file_platform_inner(source: &Path, destination: &Path, replace_existing: bool) -> std::io::Result<()> {
    if replace_existing {
        return fs::rename(source, destination);
    }
    hard_link_move(source, destination)
}

#[cfg(unix)]
fn hard_link_move(source: &Path, destination: &Path) -> std::io::Result<()> {
    hard_link_move_with(source, destination, &|staging: &Path| fs::remove_file(staging))
}

#[cfg(unix)]
fn hard_link_move_with(
    source: &Path,
    destination: &Path,
    remove_staging: &dyn Fn(&Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    fs::hard_link(source, destination)?;
    // The final name exists now, so removing the staging name
    // is separate cleanup: a failure logs instead of failing a
    // publication that already succeeded.
    if let Err(error) = remove_staging(source) {
        warn!("could not remove staging file {} after publishing {}: {error}", source.display(), destination.display());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn move_file_no_replace_linux(source: &Path, destination: &Path) -> std::io::Result<()> {
    match renameat2(source, destination, libc::RENAME_NOREPLACE) {
        // A kernel or filesystem without renameat2 support answers
        // ENOSYS or EINVAL; an occupied destination answers EEXIST and
        // never reaches this fallback.
        Err(err) if matches!(err.raw_os_error(), Some(libc::ENOSYS | libc::EINVAL)) => {
            hard_link_move(source, destination)
        }
        result => result,
    }
}

#[cfg(target_os = "linux")]
fn renameat2(source: &Path, destination: &Path, flags: libc::c_uint) -> std::io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};

    let to_c_string = |path: &Path| {
        CString::new(path.as_os_str().as_bytes()).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("path contains a NUL byte: {}", path.display()),
            )
        })
    };
    let source_encoded = to_c_string(source)?;
    let destination_encoded = to_c_string(destination)?;
    // The raw syscall instead of the libc wrapper: the musl
    // toolchains of the static release builds do not export
    // renameat2.
    // SAFETY: both buffers are live, immutable and NUL-terminated
    // for the duration of the call, and AT_FDCWD resolves relative
    // paths against the current directory.
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            source_encoded.as_ptr(),
            libc::AT_FDCWD,
            destination_encoded.as_ptr(),
            flags,
        )
    };
    if result == 0 {
        return Ok(());
    }
    Err(std::io::Error::last_os_error())
}

#[cfg(windows)]
fn move_file_platform_inner(source: &Path, destination: &Path, replace_existing: bool) -> std::io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH};

    let source_encoded = encode_windows_path(source)?;
    let destination_encoded = encode_windows_path(destination)?;
    let flags = MOVEFILE_WRITE_THROUGH | if replace_existing { MOVEFILE_REPLACE_EXISTING } else { 0 };
    // SAFETY: both buffers are live, immutable and NUL-terminated
    // for the duration of the call. The caller checked that both
    // paths share one parent, which prevents a cross-volume move
    // from degrading into a copy.
    let result = unsafe { MoveFileExW(source_encoded.as_ptr(), destination_encoded.as_ptr(), flags) };
    if result == 0 {
        let error = std::io::Error::last_os_error();
        return Err(std::io::Error::new(
            error.kind(),
            format!(
                "failed to move {} to {} with Windows write-through semantics: {error}",
                source.display(),
                destination.display()
            ),
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn encode_windows_path(path: &Path) -> std::io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;

    let mut encoded = path.as_os_str().encode_wide().collect::<Vec<_>>();
    if encoded.contains(&0) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("Windows path contains an embedded NUL: {}", path.display()),
        ));
    }
    encoded.push(0);
    Ok(encoded)
}

#[cfg(all(not(unix), not(windows)))]
fn move_file_platform_inner(source: &Path, destination: &Path, _replace_existing: bool) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        format!(
            "durable file moves are unsupported on this platform: {} -> {}",
            source.display(),
            destination.display()
        ),
    ))
}

/// Removes `path`, treating "already gone" as success.
pub fn remove_file_if_exists(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(std::io::Error::new(error.kind(), format!("failed to remove file {}: {error}", path.display())))
        }
    }
}

pub fn rename_or_copy(src: &Path, dest: &Path, remove_old: bool) -> std::io::Result<()> {
    // Try to rename the file
    if fs::rename(src, dest).is_err() {
        fs::copy(src, dest)?;
        if remove_old {
            if let Err(err) = fs::remove_file(src) {
                error!("Could not delete file {} {err}", src.to_string_lossy());
            }
        }
    }

    Ok(())
}

pub fn traverse_dir<F>(path: &Path, visit: &mut F) -> std::io::Result<()>
where
    F: FnMut(&std::fs::DirEntry, &std::fs::Metadata),
{
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let metadata = entry.metadata()?;
        if metadata.is_dir() {
            traverse_dir(&entry.path(), visit)?;
        } else {
            visit(&entry, &metadata);
        }
    }

    Ok(())
}

/// Hidden entries and temporary files of editors.
pub fn is_ignored_config_entry_name(name: &str) -> bool {
    name.starts_with('.')
        || name.ends_with('~')
        || Path::new(name).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("swp"))
}

fn collect_config_yaml_files_into(path: &Path, files: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_str().is_some_and(is_ignored_config_entry_name) {
            continue;
        }
        let entry_path = entry.path();
        if entry.metadata()?.is_dir() {
            collect_config_yaml_files_into(&entry_path, files)?;
        } else if entry_path.extension().is_some_and(|ext| ext == "yml" || ext == "yaml") {
            files.push(entry_path);
        }
    }
    Ok(())
}

/// Merge order comparator for config YAML paths: file name first, then full path.
pub fn cmp_config_yaml_paths(a: &Path, b: &Path) -> std::cmp::Ordering {
    a.file_name().cmp(&b.file_name()).then_with(|| a.cmp(b))
}

/// Collects all `.yml`/`.yaml` files below `path` (recursive), ignoring hidden entries and editor temp files.
/// The result is sorted by file name, ties are broken by the full path.
pub fn collect_config_yaml_files(path: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut files = vec![];
    collect_config_yaml_files_into(path, &mut files)?;
    files.sort_by(|a, b| cmp_config_yaml_paths(a, b));
    Ok(files)
}

pub fn prepare_file_path(persist: Option<&str>, storage_dir: &str, action: &str) -> Option<PathBuf> {
    let persist_file: Option<PathBuf> = persist.map(|persist_path| prepare_persist_path(persist_path, action));
    if persist_file.is_some() {
        let file_path = get_file_path(storage_dir, persist_file);
        debug_if_enabled!("persist to file:  {}", file_path.as_ref().map_or(Cow::from("?"), |p| p.to_string_lossy()));
        file_path
    } else {
        None
    }
}

pub fn read_file_as_bytes(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let mut buffer = Vec::new();
    file.read_to_end(&mut buffer)?;
    Ok(buffer)
}

pub fn make_absolute_path(path: &str, storage_dir: &str) -> String {
    let rpb = std::path::PathBuf::from(path);
    let pathbuf = make_path_absolute(&rpb, storage_dir);
    pathbuf.to_str().unwrap_or_default().to_string()
}

pub fn make_path_absolute(rpb: &Path, storage_dir: &str) -> PathBuf {
    if rpb.is_relative() {
        if !storage_dir.trim().is_empty() {
            return std::path::PathBuf::from(storage_dir).join(rpb).clean();
        }

        let exe_based = get_exe_path().join(rpb).clean();
        if exe_based.is_absolute() {
            return exe_based;
        }

        if let Ok(cwd_path) = std::env::current_dir() {
            return cwd_path.join(rpb).clean();
        }

        return exe_based;
    }
    rpb.to_path_buf()
}

pub fn resolve_relative_path(relative: &str) -> std::io::Result<PathBuf> {
    let current_dir = env::current_dir()?;
    Ok(current_dir.join(relative))
}

pub fn is_directory(path: &str) -> bool { PathBuf::from(path).is_dir() }

// Cleans up the directories and deletes all files whic are not listed in the list
pub fn cleanup_unlisted_files_with_suffix(keep_files: &Vec<PathBuf>, suffix: &str) -> std::io::Result<()> {
    let keep_set: HashSet<_> = keep_files.iter().collect();

    let mut dirs: HashSet<&Path> = HashSet::new();
    for file in keep_files {
        if let Some(parent) = file.parent() {
            dirs.insert(parent);
        }
    }

    for dir in dirs {
        for entry in (fs::read_dir(dir)?).flatten() {
            let path = entry.path();

            if !path.is_file() || keep_set.contains(&path) {
                continue;
            }

            let delete = {
                let zero_size = entry.metadata().is_ok_and(|m| m.len() == 0);

                let suffix_match = path.file_name().and_then(|n| n.to_str()).is_some_and(|name| name.ends_with(suffix));

                zero_size || suffix_match
            };

            if delete && fs::remove_file(&path).is_ok() {
                trace!("Deleted {:?}", path.display());
            }
        }
    }

    Ok(())
}

pub fn truncate_filename(path: &Path, max_len: usize) -> PathBuf {
    let file_name = path.file_name().and_then(|s| s.to_str()).unwrap_or_default();

    let truncated_name = if file_name.chars().count() > max_len {
        // If a filename extension exists, keep it
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            let ext_len = ext.len() + 1; // +1 for the dot
            if max_len > ext_len {
                let name_len = max_len - ext_len;
                let name_without_ext = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
                let truncated = name_without_ext.chars().take(name_len).collect::<String>();
                format!("{truncated}.{ext}")
            } else {
                // it is not enoguh for the extension, so just truncate the filename
                file_name.chars().take(max_len).collect()
            }
        } else {
            file_name.chars().take(max_len).collect()
        }
    } else {
        file_name.to_string()
    };

    path.with_file_name(truncated_name)
}

pub fn normalize_string_path(path: &str) -> String {
    std::path::PathBuf::from(path).components().collect::<std::path::PathBuf>().to_string_lossy().to_string()
}

pub fn get_file_extension(path: &str) -> Option<String> {
    Path::new(path).extension().and_then(|s| s.to_str()).map(ToString::to_string)
}

#[cfg(test)]
mod tests {
    #[test]
    fn files_change_names_without_replacing_another_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = |name: &str| dir.path().join(name);
        let text = |name: &str| std::fs::read_to_string(path(name)).ok();
        std::fs::create_dir(path("sub")).expect("dir");
        std::fs::write(path("a"), "a").expect("write");
        std::fs::write(path("b"), "b").expect("write");
        let taken = super::move_file_to_free_name(&path("a"), &path("b")).expect_err("taken");
        assert_eq!(taken.kind(), std::io::ErrorKind::AlreadyExists);
        super::move_file_to_free_name(&path("a"), &path("sub/a")).expect("free");
        // Without support nothing changes and the answer is `false`.
        match super::rename_to_free_name(&path("sub/a"), &path("b")) {
            Ok(renamed) => assert!(!renamed),
            Err(err) => assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists),
        }
        if super::rename_to_free_name(&path("sub/a"), &path("sub/c")).expect("free") {
            std::fs::rename(path("sub/c"), path("sub/a")).expect("back");
        }
        assert_eq!((text("a"), text("sub/a"), text("b")), (None, Some("a".to_string()), Some("b".to_string())));
        if super::exchange_files(&path("sub/a"), &path("b")).expect("exchange") {
            assert_eq!((text("sub/a"), text("b")), (Some("b".to_string()), Some("a".to_string())));
        }
        match super::exchange_files(&path("b"), &path("gone")) {
            Ok(exchanged) => assert!(!exchanged),
            Err(err) => assert_eq!(err.kind(), std::io::ErrorKind::NotFound),
        }
    }

    #[cfg(unix)]
    use super::hard_link_move_with;
    use super::{
        collect_config_yaml_files, move_file_platform, normalize_string_path,
        resolve_contained_template_persist_file_path, resolve_failover_path, resolve_mapping_file_path,
        resolve_override_dir, resolve_template_file_path, resolve_template_persist_file_path, FailoverSource,
    };
    use std::path::PathBuf;

    #[test]
    fn test_simple_relative_path() {
        let input = "foo/bar/baz";
        let normalized = normalize_string_path(input);
        assert_eq!(normalized, "foo/bar/baz");
    }

    #[test]
    fn test_redundant_slashes() {
        let input = "foo//bar///baz";
        let normalized = normalize_string_path(input);
        assert_eq!(normalized, "foo/bar/baz");
    }

    #[test]
    fn test_dot_components() {
        let input = "./foo/./bar/./baz";
        let normalized = normalize_string_path(input);
        assert_eq!(normalized, "./foo/bar/baz");
    }

    #[test]
    fn test_parent_components() {
        let input = "foo/bar/../baz";
        let normalized = normalize_string_path(input);
        assert_eq!(normalized, "foo/bar/../baz");
    }

    #[test]
    fn test_empty_path() {
        let input = "";
        let normalized = normalize_string_path(input);
        assert_eq!(normalized, "");
    }

    #[test]
    fn test_resolve_override_dir_uses_config_dir() {
        let config_path = std::env::temp_dir().join("tuliprox").join("settings").join("config");
        let resolved = resolve_override_dir(config_path.to_string_lossy().as_ref());
        let expected = config_path.join("overrides");
        assert_eq!(resolved, expected);
    }

    #[test]
    fn test_resolve_template_default_path_uses_config_dir() {
        let config_path = std::env::temp_dir().join("tuliprox").join("settings").join("config");
        let resolved =
            resolve_template_file_path(config_path.to_string_lossy().as_ref(), Some("./config/template.yml"));
        let expected = config_path.join("template.yml");
        assert_eq!(PathBuf::from(resolved), expected);
    }

    #[test]
    fn test_resolve_template_directory_path_uses_config_dir() {
        let config_path = std::env::temp_dir().join("tuliprox").join("settings").join("config");
        let resolved = resolve_template_file_path(config_path.to_string_lossy().as_ref(), Some("template.d"));
        let expected = config_path.join("template.d");
        assert_eq!(PathBuf::from(resolved), expected);
    }

    #[test]
    fn test_resolve_mapping_directory_path_uses_config_dir() {
        let config_path = std::env::temp_dir().join("tuliprox").join("settings").join("config");
        let resolved = resolve_mapping_file_path(config_path.to_string_lossy().as_ref(), Some("mapping.d"));
        let expected = config_path.join("mapping.d");
        assert_eq!(PathBuf::from(resolved), expected);
    }

    #[test]
    fn test_resolve_template_persist_file_for_directory_path() {
        let config_path = std::env::temp_dir().join("tuliprox").join("settings").join("config");
        let resolved = resolve_template_persist_file_path(Some("template.d"), config_path.to_string_lossy().as_ref());
        let expected = config_path.join("template.d").join("template.yml");
        assert_eq!(PathBuf::from(resolved), expected);
    }

    #[test]
    fn test_resolve_contained_template_persist_file_path_accepts_relative_and_rejects_escapes() {
        let temp_dir = tempfile::tempdir().unwrap();
        let config_dir = temp_dir.path().join("config");
        std::fs::create_dir_all(&config_dir).unwrap();

        assert_eq!(
            resolve_contained_template_persist_file_path(None, &config_dir).unwrap(),
            config_dir.join("template.yml")
        );
        assert_eq!(
            resolve_contained_template_persist_file_path(Some("./config/template.yml"), &config_dir).unwrap(),
            config_dir.join("template.yml")
        );
        assert_eq!(
            resolve_contained_template_persist_file_path(Some("template.d"), &config_dir).unwrap(),
            config_dir.join("template.d").join("template.yml")
        );
        assert_eq!(
            resolve_contained_template_persist_file_path(Some("nested/custom.yml"), &config_dir).unwrap(),
            config_dir.join("nested").join("custom.yml")
        );
        assert_eq!(
            resolve_contained_template_persist_file_path(Some("sub/../inside.yml"), &config_dir).unwrap(),
            config_dir.join("inside.yml")
        );
        let abs_inside = config_dir.join("abs-inside.yml");
        assert_eq!(
            resolve_contained_template_persist_file_path(Some(abs_inside.to_string_lossy().as_ref()), &config_dir)
                .unwrap(),
            abs_inside
        );
        let abs_inside_dir = config_dir.join("template.d");
        assert_eq!(
            resolve_contained_template_persist_file_path(Some(abs_inside_dir.to_string_lossy().as_ref()), &config_dir)
                .unwrap(),
            abs_inside_dir.join("template.yml")
        );

        let outside = temp_dir.path().join("outside.yml");
        for rejected in [outside.to_string_lossy().as_ref(), "../outside.yml", "sub/../../outside.yml"] {
            assert!(
                resolve_contained_template_persist_file_path(Some(rejected), &config_dir).is_err(),
                "expected error for '{rejected}'"
            );
        }
    }

    #[test]
    fn collect_config_yaml_files_reads_yaml_and_yml_recursively() {
        let temp_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp_dir.path().join("nested").join("deeper")).unwrap();
        std::fs::write(temp_dir.path().join("one.yml"), "").unwrap();
        std::fs::write(temp_dir.path().join("two.yaml"), "").unwrap();
        std::fs::write(temp_dir.path().join("ignored.txt"), "").unwrap();
        std::fs::write(temp_dir.path().join("nested").join("three.yml"), "").unwrap();
        std::fs::write(temp_dir.path().join("nested").join("deeper").join("four.yaml"), "").unwrap();

        let files = collect_config_yaml_files(temp_dir.path()).unwrap();
        let names: Vec<_> =
            files.iter().filter_map(|p| p.file_name()).map(|n| n.to_string_lossy().to_string()).collect();
        assert_eq!(names, ["four.yaml", "one.yml", "three.yml", "two.yaml"]);
    }

    #[test]
    fn collect_config_yaml_files_sorts_and_skips_hidden_and_temp() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();
        std::fs::create_dir_all(root.join("b")).unwrap();
        std::fs::create_dir_all(root.join(".hidden_dir")).unwrap();
        std::fs::write(root.join("b").join("a.yml"), "").unwrap();
        std::fs::write(root.join("a.yml"), "").unwrap();
        std::fs::write(root.join("c.yml"), "").unwrap();
        std::fs::write(root.join(".dot.yml"), "").unwrap();
        std::fs::write(root.join("backup.yml~"), "").unwrap();
        std::fs::write(root.join("edit.yml.swp"), "").unwrap();
        std::fs::write(root.join(".hidden_dir").join("x.yml"), "").unwrap();

        let files = collect_config_yaml_files(root).unwrap();
        // sorted by file name first, full path breaks the tie between the two `a.yml`
        assert_eq!(files, vec![root.join("a.yml"), root.join("b").join("a.yml"), root.join("c.yml")]);
    }

    #[test]
    fn resolve_failover_prefers_file_then_dir() {
        let temp_dir = tempfile::tempdir().unwrap();
        let config_path = temp_dir.path().to_string_lossy().to_string();
        std::fs::create_dir_all(temp_dir.path().join("failover.d")).unwrap();
        assert_eq!(
            resolve_failover_path(&config_path, None),
            FailoverSource::Directory(temp_dir.path().join("failover.d"))
        );

        std::fs::write(temp_dir.path().join("failover.yml"), "").unwrap();
        assert_eq!(
            resolve_failover_path(&config_path, None),
            FailoverSource::File(temp_dir.path().join("failover.yml"))
        );
    }

    #[test]
    fn resolve_failover_configured_dir_and_relative_path() {
        let temp_dir = tempfile::tempdir().unwrap();
        let config_path = temp_dir.path().to_string_lossy().to_string();
        std::fs::create_dir_all(temp_dir.path().join("existing")).unwrap();
        std::fs::write(temp_dir.path().join("failover.yml"), "").unwrap();

        // configured wins over the default file, relative paths are resolved against the config dir
        assert_eq!(
            resolve_failover_path(&config_path, Some("existing")),
            FailoverSource::Directory(temp_dir.path().join("existing"))
        );
        assert_eq!(
            resolve_failover_path(&config_path, Some("overrides.d")),
            FailoverSource::Directory(temp_dir.path().join("overrides.d"))
        );
        assert_eq!(
            resolve_failover_path(&config_path, Some("overrides/")),
            FailoverSource::Directory(temp_dir.path().join("overrides"))
        );
        assert_eq!(
            resolve_failover_path(&config_path, Some("custom.yml")),
            FailoverSource::File(temp_dir.path().join("custom.yml"))
        );
        let absolute = temp_dir.path().join("abs.yml");
        assert_eq!(
            resolve_failover_path(&config_path, Some(absolute.to_string_lossy().as_ref())),
            FailoverSource::File(absolute)
        );
    }

    #[test]
    fn resolve_failover_defaults_to_file_when_nothing_exists() {
        let temp_dir = tempfile::tempdir().unwrap();
        let config_path = temp_dir.path().to_string_lossy().to_string();
        assert_eq!(
            resolve_failover_path(&config_path, None),
            FailoverSource::File(temp_dir.path().join("failover.yml"))
        );
        assert_eq!(
            resolve_failover_path(&config_path, Some("  ")),
            FailoverSource::File(temp_dir.path().join("failover.yml"))
        );
    }

    #[test]
    fn move_file_no_replace_publishes_the_complete_file() {
        let temp_dir = tempfile::tempdir().unwrap();
        let source = temp_dir.path().join("staged.db");
        let destination = temp_dir.path().join("state.db");
        std::fs::write(&source, b"staged complete bytes").unwrap();
        move_file_platform(&source, &destination, false).unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), b"staged complete bytes");
        assert!(!source.exists(), "the staging name is gone");
    }

    #[test]
    fn move_file_no_replace_refuses_an_existing_destination_unchanged() {
        let temp_dir = tempfile::tempdir().unwrap();
        let source = temp_dir.path().join("staged.db");
        let destination = temp_dir.path().join("state.db");
        std::fs::write(&source, b"staged").unwrap();
        std::fs::write(&destination, b"keep exact").unwrap();
        let error = move_file_platform(&source, &destination, false).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&destination).unwrap(), b"keep exact");
        assert_eq!(std::fs::read(&source).unwrap(), b"staged", "the staging file stays for its owner");
    }

    #[test]
    fn move_file_replace_overwrites_the_destination() {
        let temp_dir = tempfile::tempdir().unwrap();
        let source = temp_dir.path().join("staged.db");
        let destination = temp_dir.path().join("state.db");
        std::fs::write(&source, b"new bytes").unwrap();
        std::fs::write(&destination, b"old").unwrap();
        move_file_platform(&source, &destination, true).unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), b"new bytes");
        assert!(!source.exists(), "the staging name is gone");
    }

    #[cfg(unix)]
    #[test]
    fn hard_link_move_publishes_before_staging_cleanup() {
        let temp_dir = tempfile::tempdir().unwrap();
        let source = temp_dir.path().join("staged.db");
        let destination = temp_dir.path().join("state.db");
        std::fs::write(&source, b"staged complete bytes").unwrap();
        hard_link_move_with(&source, &destination, &|_| {
            Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "injected unlink failure"))
        })
        .unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), b"staged complete bytes");
        assert_eq!(
            std::fs::read(&source).unwrap(),
            b"staged complete bytes",
            "the failed cleanup leaves the staging name"
        );
    }

    #[cfg(unix)]
    #[test]
    fn hard_link_move_refuses_an_occupied_destination_unchanged() {
        let temp_dir = tempfile::tempdir().unwrap();
        let source = temp_dir.path().join("staged.db");
        let destination = temp_dir.path().join("state.db");
        std::fs::write(&source, b"staged").unwrap();
        std::fs::write(&destination, b"keep exact").unwrap();
        let error = hard_link_move_with(&source, &destination, &|_| Ok(())).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&destination).unwrap(), b"keep exact");
        assert_eq!(std::fs::read(&source).unwrap(), b"staged", "neither name changes");
    }

    #[test]
    fn move_file_rejects_a_cross_directory_pair_without_creating_anything() {
        let temp_dir = tempfile::tempdir().unwrap();
        let other = temp_dir.path().join("other");
        std::fs::create_dir(&other).unwrap();
        let source = temp_dir.path().join("staged.db");
        let destination = other.join("state.db");
        std::fs::write(&source, b"staged").unwrap();
        let error = move_file_platform(&source, &destination, false).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(!destination.exists(), "no destination is created");
        assert_eq!(std::fs::read(&source).unwrap(), b"staged");
    }
}
