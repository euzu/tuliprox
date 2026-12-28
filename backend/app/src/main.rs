#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::dbg_macro))]
// Clippy policy lives in [workspace.lints.clippy] in the root Cargo.toml and is
// opted into by backend/app/Cargo.toml's [lints] workspace = true.

// Auto-trait resolution for this crate's deeply nested async call chains
// exceeds the default 128-step recursion limit. Without this, rustc emits
// `recursion_depth_exceeding_limit`, which is on its way to becoming a hard
// error (rust-lang/rust#159228).
#![recursion_limit = "256"]

// #[cfg(target_os = "linux")]
// #[global_allocator]
// static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;
// #[cfg(not(target_env = "msvc"))]
// #[global_allocator]
// static ALLOC: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

// `debug_if_enabled!`, `trace_if_enabled!`, `exit!` and the config `from_impl!`
// family are exported by tuliprox-core; make them available unqualified as they
// were when they lived in this crate.
#[macro_use]
extern crate tuliprox_core;

extern crate core;
extern crate env_logger;
extern crate pest;

// `api` used to be declared by an `include_modules!()` macro. rustfmt does not
// expand macros, so it never walked into this module and silently skipped every
// file under `api/` - `cargo fmt --all -- --check` passed on unformatted code.
pub mod api;
mod env_loader;
mod mcp_stdio;
mod seed;

// The media-server anti-corruption layer is its own package; aliased under its
// historical module name so `crate::media_server::X` paths keep resolving.
use crate::{
    api::model::create_http_client,
    auth::generate_password,
    library::{LibraryProcessor, MediaToolProbes},
    model::{AppConfig, Config, Healthcheck, HealthcheckConfig, ProcessTargets, SourcesConfig},
    processing::processor::{exec_processing, ProcessingRun},
    repository::{db_viewer, run_startup_migrations},
    utils::{config_file_reader, exit_process, flush_syslog, init_logger, resolve_env_var},
};
use arc_swap::{access::Access, ArcSwap};
use chrono::{DateTime, Utc};
use clap::{ArgGroup, Parser};
use log::{error, info, warn};
use shared::{
    defaults::{CONFIG_FILE, CONFIG_PATH, DEFAULT_STORAGE_DIR, SOURCE_FILE},
    model::ConfigPaths,
};
use std::{
    fs::File,
    path::{Path, PathBuf},
    sync::Arc,
};
use tuliprox_auth as auth;
use tuliprox_config_loader as config_loader;
// The configuration model and shared utilities are their own package. Aliased
// under their historical module names so `crate::model::X` and
// `crate::utils::X` keep resolving across the backend.
use tuliprox_core::{model, utils};
use tuliprox_iptv as iptv;
use tuliprox_library::library;
use tuliprox_media_server as media_server;
use tuliprox_mpegts as mpegts;
use tuliprox_processing as processing;
use tuliprox_repository as repository;

#[allow(clippy::struct_excessive_bools)]
#[derive(Parser)]
#[command(name = "tuliprox")]
#[command(author = "euzu <euzu@proton.me>")]
#[command(version)]
#[command(about = "Extended playlist proxy", long_about = None)]
#[command(group(ArgGroup::new("user_db_operation").args(["user_db_get", "user_db_check", "user_db_set"])))]
#[command(group(ArgGroup::new("user_db_input_operation").args(["user_db_check", "user_db_set"])))]
struct Args {
    /// Path to .env file for environment variable overrides
    #[arg(short = 'e', long = "env-file")]
    env_file: Option<String>,

    /// The home directory (base for config, storage, backup, downloads)
    #[arg(short = 'H', long = "home")]
    home: Option<String>,

    /// The config directory
    #[arg(short = 'p', long = "config-path")]
    config_path: Option<String>,

    /// The config file
    #[arg(short = 'c', long = "config")]
    config_file: Option<String>,

    /// The source config file
    #[arg(short = 'i', long = "source")]
    source_file: Option<String>,

    /// The mapping file
    #[arg(short = 'm', long = "mapping")]
    mapping_file: Option<String>,

    /// The template file
    #[arg(short = 'T', long = "template")]
    template_file: Option<String>,

    /// The failover overrides file or directory
    #[arg(long = "failover")]
    failover_file: Option<String>,

    /// The target to process
    #[arg(short = 't', long)]
    target: Option<Vec<String>>,

    /// The user file
    #[arg(short = 'a', long = "api-proxy")]
    api_proxy: Option<String>,

    /// Run in server mode
    #[arg(short = 's', long, default_value_t = false, default_missing_value = "true")]
    server: bool,

    /// log level
    #[arg(short = 'l', long = "log-level", default_missing_value = "info")]
    log_level: Option<String>,

    #[arg(short = None, long = "genpwd", default_value_t = false, default_missing_value = "true")]
    genpwd: bool,

    #[arg(short = None, long = "healthcheck", default_value_t = false, default_missing_value = "true"
    )]
    healthcheck: bool,

    /// Bridge MCP JSON-RPC on stdin/stdout to a running instance (stdout carries protocol JSON only)
    #[arg(long = "mcp-stdio", default_value_t = false, default_missing_value = "true")]
    mcp_stdio: bool,

    /// Base URL of the running instance for `--mcp-stdio`, including an optional web path prefix
    /// (default: `http://127.0.0.1:8901`). Credentials: `TULIPROX_MCP_USER` / `TULIPROX_MCP_PASSWORD`
    #[arg(long = "mcp-url")]
    mcp_url: Option<String>,

    /// Scan local Library directory
    #[arg(long = "scan-library", default_value_t = false, default_missing_value = "true")]
    scan_library: bool,

    /// Force rescan of all local Library files
    #[arg(long = "force-library-rescan", default_value_t = false, default_missing_value = "true")]
    force_library_rescan: bool,

    #[arg(long = "dbx")]
    db_xtream_file_name: Option<String>,

    #[arg(long = "dbm")]
    db_m3u_file_name: Option<String>,

    #[arg(long = "dbe")]
    db_epg_file_name: Option<String>,

    #[arg(long = "dbv")] // Target Id Mapping
    db_tim_file_name: Option<String>,

    #[arg(long = "dbms")] // Metadata Retry Status
    db_mrs_file_name: Option<String>,

    #[arg(long = "dbq")] // QoS Snapshot DB
    db_qos_snapshot_file_name: Option<String>,
    /// Query stream history (inline JSON or @file.json)
    #[arg(long = "sh")]
    stream_history: Option<String>,

    /// Migrate a single B+Tree database file to V3 format
    #[arg(long = "migrate-db")]
    migrate_db: Option<PathBuf>,

    /// Inspect a B+Tree database file (version, entries, corruption detection)
    #[arg(long = "inspect-db")]
    inspect_db: Option<PathBuf>,

    /// Explicit database type for migrate-db or inspect-db (series, xtream, m3u, epg, etc.)
    #[arg(long = "db-type")]
    db_type: Option<String>,

    /// Skip creating a backup file before migration
    #[arg(long = "no-backup", default_value_t = false, requires = "migrate_db", conflicts_with = "user_db_operation")]
    no_backup: bool,

    /// Read user repair fields as JSON without changing the database
    #[arg(long = "user-db-get", value_name = "PATH", conflicts_with_all = ["inspect_db", "migrate_db"])]
    user_db_get: Option<PathBuf>,

    /// Validate the complete user database and optional edited export without writing
    #[arg(long = "user-db-check", value_name = "PATH", conflicts_with_all = ["inspect_db", "migrate_db"])]
    user_db_check: Option<PathBuf>,

    /// Import a checked user repair export, or repair from verified history without one
    #[arg(long = "user-db-set", value_name = "PATH", conflicts_with_all = ["inspect_db", "migrate_db"])]
    user_db_set: Option<PathBuf>,

    /// Edited JSON export to validate or import
    #[arg(long = "user-db-input", value_name = "PATH", requires = "user_db_input_operation", conflicts_with_all = ["user_db_get", "inspect_db", "migrate_db"])]
    user_db_input: Option<PathBuf>,

    /// Write a new JSON export file instead of printing JSON to stdout
    #[arg(long = "user-db-output", value_name = "PATH", requires = "user_db_get", conflicts_with_all = ["user_db_check", "user_db_set", "inspect_db", "migrate_db"])]
    user_db_output: Option<PathBuf>,

    /// Read only this user key; partial exports cannot be imported
    #[arg(long = "user-db-key", value_name = "KEY", requires = "user_db_get", conflicts_with_all = ["user_db_check", "user_db_set", "inspect_db", "migrate_db"])]
    user_db_user: Option<String>,
}

impl Args {
    /// Maps the parsed offline database flags to one command; `None` starts the normal application.
    fn database_command(&self) -> Option<repository::DatabaseCommand<'_>> {
        use repository::DatabaseCommand;

        if let Some(path) = self.inspect_db.as_deref() {
            return Some(DatabaseCommand::Inspect { path, db_type: self.db_type.as_deref() });
        }
        if let Some(path) = self.migrate_db.as_deref() {
            return Some(DatabaseCommand::Migrate {
                path,
                db_type: self.db_type.as_deref(),
                no_backup: self.no_backup,
            });
        }
        if let Some(path) = self.user_db_get.as_deref() {
            return Some(DatabaseCommand::UserGet {
                path,
                output: self.user_db_output.as_deref(),
                user: self.user_db_user.as_deref(),
            });
        }
        if let Some(path) = self.user_db_check.as_deref() {
            return Some(DatabaseCommand::UserCheck { path, input: self.user_db_input.as_deref() });
        }
        if let Some(path) = self.user_db_set.as_deref() {
            return Some(DatabaseCommand::UserSet { path, input: self.user_db_input.as_deref() });
        }
        None
    }

    fn db_viewer_args(&self) -> repository::DbViewerArgs<'_> {
        repository::DbViewerArgs::new(
            self.db_xtream_file_name.as_deref(),
            self.db_m3u_file_name.as_deref(),
            self.db_epg_file_name.as_deref(),
            self.db_tim_file_name.as_deref(),
            self.db_mrs_file_name.as_deref(),
            self.db_qos_snapshot_file_name.as_deref(),
        )
    }
}

pub(crate) const VERSION: &str = env!("CARGO_PKG_VERSION");
const BUILD_TIMESTAMP: &str = env!("VERGEN_BUILD_TIMESTAMP");

// #[cfg(not(target_env = "msvc"))]
// #[global_allocator]
// static ALLOC: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;
//
// #[allow(non_upper_case_globals)]
// #[export_name = "malloc_conf"]
// pub static malloc_conf: &[u8] = b"lg_prof_interval:25,prof:true,prof_leak:true,prof_active:true,prof_prefix:/tmp/jeprof\0";

async fn run_mcp_stdio(mcp_url: Option<&str>) -> i32 {
    let default_url = format!("http://127.0.0.1:{}", shared::defaults::DEFAULT_PORT);
    let base_url = mcp_url.unwrap_or(default_url.as_str());
    let mut bridge = match mcp_stdio::McpStdioBridge::new(base_url, mcp_stdio::McpStdioBridge::credentials_from_env()) {
        Ok(bridge) => bridge,
        Err(err) => {
            eprintln!("mcp-stdio: cannot create HTTP client: {err}");
            return 1;
        }
    };
    let stdin = tokio::io::BufReader::new(tokio::io::stdin());
    match bridge.run(stdin, tokio::io::stdout()).await {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("mcp-stdio: {err}");
            1
        }
    }
}

#[tokio::main]
async fn main() {
    api::api_utils::init_uptime_clock();
    let args = Args::parse();

    let loaded_env = match env_loader::load_env_file(
        args.env_file.as_deref(),
        args.config_file.as_deref(),
        args.config_path.as_deref(),
        args.home.as_deref(),
    ) {
        Ok(path) => path,
        Err(err) => {
            eprintln!("{err}");
            std::process::exit(1);
        }
    };

    // Must stay ahead of init_logger: the logger writes to stdout, which carries protocol JSON here.
    if args.mcp_stdio {
        std::process::exit(run_mcp_stdio(args.mcp_url.as_deref()).await);
    }

    if let Some(command) = args.database_command() {
        repository::run_database_command(command);
    }

    db_viewer(&args.db_viewer_args());

    if let Some(ref sh_input) = args.stream_history {
        std::process::exit(repository::stream_history_viewer(sh_input).await);
    }

    if args.genpwd {
        match generate_password() {
            Ok(pwd) => println!("{pwd}"),
            Err(err) => eprintln!("{err}"),
        }
        return;
    }

    let mut config_paths = get_file_paths(&args);

    init_logger(args.log_level.as_deref(), config_paths.config_file_path.as_str());
    if let Some(ref env_path) = loaded_env {
        info!("Loaded environment from: {}", env_path.display());
    }

    if args.healthcheck {
        let healthy = healthcheck(config_paths.config_file_path.as_str()).await;
        exit_process(i32::from(!healthy));
    }

    run_startup_migrations(&config_paths);

    // Handle Library scan before starting main application
    if args.scan_library || args.force_library_rescan {
        info!("Library scan mode requested");
        let app_config = Arc::new(
            crate::config_loader::read_initial_app_config(&mut config_paths, true, true, false)
                .await
                .unwrap_or_else(|err| exit!("{}", err)),
        );
        exit_process(scan_library_cli(&app_config, args.force_library_rescan).await);
    }

    info!("Version: {VERSION}");
    if let Some(bts) = BUILD_TIMESTAMP
        .to_string()
        .parse::<DateTime<Utc>>()
        .ok()
        .map(|datetime| datetime.format("%Y-%m-%d %H:%M:%S %Z").to_string())
    {
        info!("Build time: {bts}");
    }

    let setup_completed = args.server && run_setup_if_needed(&mut config_paths, args.log_level.as_deref()).await;

    // The Plugin Manager needs the `plugins:` section; the server adds a minimal one when it is missing.
    #[cfg(feature = "plugins")]
    if args.server {
        seed::plugins::ensure_section(&config_paths.config_file_path).await;
    }

    crate::config_loader::config_blocks_move::move_config_blocks_at_start(
        &config_paths.config_file_path,
        &config_paths.home_path,
    )
    .await;

    crate::config_loader::epg_source_move::move_epg_sources_at_start(
        &config_paths.config_file_path,
        &config_paths.home_path,
        &config_paths.sources_file_path,
    )
    .await;

    let app_config = crate::config_loader::read_initial_app_config(&mut config_paths, true, true, args.server)
        .await
        .unwrap_or_else(|err| exit!("{err}"));
    print_info(&app_config, loaded_env.as_deref()).await;

    let sources = <Arc<ArcSwap<SourcesConfig>> as Access<SourcesConfig>>::load(&app_config.sources);
    let targets = sources.validate_targets(args.target.as_ref()).unwrap_or_else(|err| exit!("{err}"));

    if args.server {
        start_in_server_mode(Arc::new(app_config), Arc::new(targets), setup_completed).await;
    } else {
        start_in_cli_mode(Arc::new(app_config), Arc::new(targets)).await;
    }
    // Both modes return on a normal shutdown: the server returns once its serve loop ends after the shutdown
    // signal. Queued datagrams are delivered here rather than lost on process exit.
    flush_syslog();
}

async fn print_info(app_config: &AppConfig, loaded_env: Option<&Path>) {
    let config = <Arc<ArcSwap<Config>> as Access<Config>>::load(&app_config.config);
    let paths = <Arc<ArcSwap<ConfigPaths>> as Access<ConfigPaths>>::load(&app_config.paths);
    info!("Current time: {}", chrono::offset::Local::now().format("%Y-%m-%d %H:%M:%S"));
    info!("Temp dir: {}", tempfile::env::temp_dir().display());
    info!("Storage dir: {}", config.storage_dir);
    if let Some(env_path) = loaded_env {
        info!("Environment file: {}", env_path.display());
    }
    info!("Config dir: {}", paths.config_path);
    info!("Config file: {}", paths.config_file_path);
    info!("Source file: {}", paths.sources_file_path);
    info!("Api Proxy File: {}", paths.api_proxy_file_path);
    info!("Mapping path: {}", paths.mapping_file_path.as_ref().map_or("not used", |v| v.as_str()));
    info!("Template path: {}", paths.template_file_path.as_ref().map_or("not used", |v| v.as_str()));
    info!("Resources path: {}", paths.custom_stream_response_path.as_ref().map_or("not used", |v| v.as_str()));

    if let Some(mapping_paths) = paths.mapping_files_used.as_ref() {
        for mapping_path in mapping_paths {
            info!("Mapping file loaded: {mapping_path}");
        }
    }
    if let Some(template_paths) = paths.template_files_used.as_ref() {
        for template_path in template_paths {
            info!("Template file loaded: {template_path}");
        }
    }

    if let Some(cache) = config.reverse_proxy.as_ref().and_then(|r| r.cache.as_ref()) {
        if cache.enabled {
            info!("Cache dir: {}", cache.directory);
        }
    }
    if let Some(metadata_update) = config.metadata_update.as_ref() {
        info!("Metadata path: {}", metadata_update.cache_path);
    }
    if let Some(recording) = config.recording() {
        // Nothing bounds recording disk use unless at least one of the three
        // policies is set. Worth a warning, not an error: a dedicated
        // filesystem is a legitimate reason to run without any of them.
        let has_policy_retention = recording.retention.as_ref().is_some_and(|retention| {
            retention.keep_last_per_channel.is_some() || retention.delete_after_days.is_some()
        });
        let has_watermarks = recording
            .disk
            .as_ref()
            .is_some_and(|disk| disk.high_water_percent.is_some() && disk.low_water_percent.is_some());
        let has_quota = recording.quota.as_ref().is_some_and(|quota| {
            quota.default_private_bytes.is_some() || quota.shared_bytes.is_some() || !quota.per_user_bytes.is_empty()
        });
        if recording.enabled && !has_policy_retention && !has_watermarks && !has_quota {
            warn!(
                "recording is enabled with no retention, no disk watermarks, and no quota; \
                 recording disk usage is unbounded"
            );
        }
    }

    config_loader::runtime_config_report::log_runtime_config_report(app_config).await;
}

fn resolve_storage_path(home_path: &str, storage_dir: Option<&str>) -> String {
    let path = storage_dir.map(str::trim).filter(|value| !value.is_empty()).map(PathBuf::from).map_or_else(
        || utils::get_default_path_for_home(Path::new(home_path), DEFAULT_STORAGE_DIR),
        |configured_path| {
            if configured_path.is_relative() {
                PathBuf::from(home_path).join(configured_path)
            } else {
                configured_path
            }
        },
    );
    utils::resolve_directory_path(path.to_string_lossy().as_ref())
}

fn storage_path_from_config_file(home_path: &str, config_file: &str) -> Result<String, shared::error::TuliproxError> {
    if Path::new(config_file).exists() {
        let cfg = crate::config_loader::read_config_file_with_options(
            config_file,
            crate::config_loader::ReadConfigOptions { resolve_env: true, include_computed: false },
        )?;
        Ok(resolve_storage_path(home_path, cfg.storage_dir.as_deref()))
    } else {
        Ok(resolve_storage_path(home_path, None))
    }
}

fn refresh_storage_path(config_paths: &mut ConfigPaths) {
    match storage_path_from_config_file(&config_paths.home_path, &config_paths.config_file_path) {
        Ok(storage_path) => config_paths.storage_path = storage_path,
        Err(err) => {
            eprintln!("Can't read config file {} while resolving storage path: {err}", config_paths.config_file_path);
            std::process::exit(1);
        }
    }
}

fn get_file_paths(args: &Args) -> ConfigPaths {
    let home_path = args
        .home
        .as_ref()
        .filter(|p| !p.trim().is_empty())
        .map_or_else(utils::get_home_path, |p| PathBuf::from(resolve_env_var(p)));
    let home_path = utils::resolve_directory_path(home_path.to_string_lossy().as_ref());

    let raw_path = args.config_path.as_ref().filter(|p| !p.trim().is_empty()).map_or_else(
        || utils::get_default_path_for_home(Path::new(&home_path), CONFIG_PATH).to_string_lossy().to_string(),
        |p| resolve_env_var(p),
    );
    let config_path: String = utils::resolve_directory_path(&raw_path);

    let config_file: String = resolve_env_var(
        &args
            .config_file
            .as_ref()
            .map_or_else(|| utils::get_default_config_file_path(&config_path), ToString::to_string),
    );
    let api_proxy_file = resolve_env_var(
        &args
            .api_proxy
            .as_ref()
            .map_or_else(|| utils::get_default_api_proxy_config_path(config_path.as_str()), ToString::to_string),
    );
    let sources_file: String = resolve_env_var(
        &args
            .source_file
            .as_ref()
            .map_or_else(|| utils::get_default_sources_file_path(&config_path), ToString::to_string),
    );
    let mappings_file = args.mapping_file.as_ref().map(|p| {
        let path = resolve_env_var(p);
        utils::resolve_mapping_file_path(config_path.as_str(), Some(path.as_str()))
    });
    let template_file = args.template_file.as_ref().map(|p| {
        let path = resolve_env_var(p);
        utils::resolve_template_file_path(config_path.as_str(), Some(path.as_str()))
    });
    // kept as given (env resolved): `resolve_failover_path` scopes it to the config dir and needs the trailing
    // separator to tell a directory from a file
    let failover_file = args.failover_file.as_ref().map(|p| resolve_env_var(p));
    let storage_path = match storage_path_from_config_file(&home_path, &config_file) {
        Ok(path) => path,
        Err(err) => {
            eprintln!("Can't read config file {config_file} while resolving storage path: {err}");
            std::process::exit(1);
        }
    };

    ConfigPaths {
        home_path,
        config_path,
        storage_path,
        config_file_path: config_file,
        sources_file_path: sources_file,
        mapping_file_path: mappings_file, // need to be set after config read
        mapping_files_used: None,
        template_file_path: template_file, // need to be set after config read
        template_files_used: None,
        failover_file_path: failover_file, // CLI override; resolved after config read
        api_proxy_file_path: api_proxy_file,
        custom_stream_response_path: None,
    }
}

/// Runs the setup server when a required config file is missing. Returns whether a setup was completed.
async fn run_setup_if_needed(config_paths: &mut ConfigPaths, log_level: Option<&str>) -> bool {
    let missing_files = missing_required_setup_files(config_paths);
    if missing_files.is_empty() {
        return false;
    }
    warn!("Missing required config files for normal startup ({}). Entering setup mode.", missing_files.join(", "));
    if let Err(err) = api::setup_api::start_setup_server(config_paths, &missing_files).await {
        exit!("Can't start setup server: {err}");
    }
    let still_missing = missing_required_setup_files(config_paths);
    if !still_missing.is_empty() {
        exit!("Setup completed but required config files are still missing ({}).", still_missing.join(", "));
    }
    info!("Setup completed. Continuing with normal startup.");
    refresh_storage_path(config_paths);
    // The logger and the migrations ran before the config file existed, so both see it only now.
    init_logger(log_level, config_paths.config_file_path.as_str());
    run_startup_migrations(config_paths);
    true
}

fn missing_required_setup_files(paths: &ConfigPaths) -> Vec<String> {
    [(CONFIG_FILE, paths.config_file_path.as_str()), (SOURCE_FILE, paths.sources_file_path.as_str())]
        .iter()
        .filter_map(|(name, file_path)| {
            let file_path = std::path::Path::new(file_path);
            if !file_path.exists() {
                Some(format!("{name} missing ({})", file_path.display()))
            } else if !file_path.is_file() {
                Some(format!("{name} exists but is not a regular file ({})", file_path.display()))
            } else {
                None
            }
        })
        .collect()
}

async fn start_in_cli_mode(cfg: Arc<AppConfig>, targets: Arc<ProcessTargets>) {
    let http_clients = match api::model::build_http_clients(&cfg) {
        Ok(clients) => Arc::new(clients),
        Err(err) => {
            exit!("Failed to initialize HTTP clients: {err}");
        }
    };
    let client = http_clients.default.load().as_ref().clone();
    // In CLI mode, we don't start background managers for events or providers. Maintenance
    // still applies: an input taken out of service is not fetched by a one-shot run either.
    // Read-only: a one-shot run may share the storage directory with a running server.
    let storage_dir = cfg.resolve_storage_dir();
    let maintenance_path = storage_dir.join(tuliprox_core::model::MAINTENANCE_FILE);
    let maintenance = Arc::new(tuliprox_core::model::MaintenanceRegistry::load_read_only(maintenance_path).await);
    let plugins = crate::api::model::load_validated_plugins(&cfg, None, None, None).await;
    crate::api::model::migrate_settings_for_run(&plugins, &cfg).await;
    // The status store holds no cache and writes under a cross-process lock, so recording the
    // applied override revisions here never overwrites what a running server recorded.
    let override_status = Arc::new(tuliprox_repository::OverrideStatusStore::new(storage_dir.clone()));
    // A one-shot run serves no download task: the run uses the stored ratings
    // table as-is and never downloads one.
    exec_processing(
        ProcessingRun::new(client, cfg, targets, shared::model::NoopSink)
            .with_http_clients(http_clients)
            .with_maintenance(maintenance)
            .with_plugins(plugins)
            .with_override_status(override_status),
    )
    .await;
}

async fn start_in_server_mode(cfg: Arc<AppConfig>, targets: Arc<ProcessTargets>, setup_completed: bool) {
    tuliprox_core::utils::runtime_liveness::start(&tokio::runtime::Handle::current());
    if let Err(err) = api::main_api::start_server(cfg, targets, setup_completed).await {
        exit!("Can't start server: {err}");
    }
    api::model::stop_update_threads().await;
}

/// Builds a library processor from the application configuration.
///
/// This was `LibraryProcessor::from_app_config`. It moved here because it was
/// the only thing in `library` that knew what an `AppConfig` is, and because
/// building the HTTP client is the composition root's job, not the library's.
fn library_processor_from_app_config(app_config: &Arc<AppConfig>) -> Option<LibraryProcessor> {
    let Ok(client) = create_http_client(app_config) else {
        error!("Failed to create HTTP client for LibraryProcessor, skipping library scan. Please check your configuration.");
        return None;
    };
    // `Access` is in scope here, so `.load()` alone is ambiguous.
    let config = ArcSwap::load(&app_config.config);
    let library_config = config.library.as_ref()?;
    let probes = {
        let for_ffprobe = Arc::clone(app_config);
        let for_ffmpeg = Arc::clone(app_config);
        MediaToolProbes::new(
            Arc::new(move || {
                let app_config = Arc::clone(&for_ffprobe);
                Box::pin(async move { app_config.is_ffprobe_enabled().await })
            }),
            Arc::new(move || {
                let app_config = Arc::clone(&for_ffmpeg);
                Box::pin(async move { app_config.is_ffmpeg_available().await })
            }),
        )
    };
    let scan_inputs = <Arc<ArcSwap<SourcesConfig>> as Access<SourcesConfig>>::load(&app_config.sources).inputs.clone();
    Some(
        LibraryProcessor::new(library_config.clone(), config.metadata_update.as_ref(), client, &config.storage_dir)
            .with_tool_probes(probes)
            .with_scan_inputs(&scan_inputs),
    )
}

/// Runs the CLI library scan and returns the process exit code instead of terminating, so the caller can drain
/// queued log output before exiting.
async fn scan_library_cli(app_config: &Arc<AppConfig>, force_rescan: bool) -> i32 {
    info!("Starting Library scan from CLI (force_rescan: {force_rescan})");

    let Some(processor) = library_processor_from_app_config(app_config) else {
        error!("Library is not enabled in configuration");
        return 1;
    };

    match processor.scan(force_rescan).await {
        Ok(result) => {
            info!("Library scan completed successfully!");
            info!("  Files scanned: {}", result.files_scanned);
            info!("  Files added: {}", result.files_added);
            info!("  Files updated: {}", result.files_updated);
            info!("  Files removed: {}", result.files_removed);
            if result.errors > 0 {
                warn!("  Errors: {}", result.errors);
            }
            0
        }
        Err(err) => {
            error!("Library scan failed: {err}");
            1
        }
    }
}

async fn healthcheck(config_file: &str) -> bool {
    let path = std::path::PathBuf::from(config_file);
    match File::open(path) {
        Ok(file) => match shared::utils::yaml_from_reader::<_, HealthcheckConfig>(config_file_reader(file, true)) {
            Ok(config) => {
                match reqwest::Client::new()
                    .get(format!("http://localhost:{}/healthcheck", config.api.port))
                    .send()
                    .await
                {
                    Ok(response) => matches!(response.json::<Healthcheck>().await, Ok(check) if check.status == "ok"),
                    Err(_) => false,
                }
            }
            Err(err) => {
                error!("Failed to parse config file for healthcheck {err:?}");
                false
            }
        },
        Err(err) => {
            error!("Failed to open config file for healthcheck {err:?}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_db_cli_flags_are_renamed() {
        assert!(Args::try_parse_from([
            "tuliprox",
            "--user-db-get",
            "db",
            "--user-db-output",
            "f",
            "--user-db-key",
            "k",
        ])
        .is_ok());

        assert!(Args::try_parse_from(["tuliprox", "--user-db-check", "db", "--user-db-input", "f"]).is_ok());

        assert!(Args::try_parse_from(["tuliprox", "--user-db-check", "db", "--input", "f"]).is_err());

        assert!(Args::try_parse_from(["tuliprox", "--user-db-output", "f"]).is_err());
    }

    #[test]
    fn refresh_storage_path_uses_saved_storage_dir_after_setup() {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().to_string_lossy().into_owned();
        let config_dir = dir.path().join("config");
        std::fs::create_dir_all(&config_dir).expect("config dir");
        let config_file = config_dir.join("config.yml");
        let args = Args::try_parse_from([
            "tuliprox",
            "-H",
            &home,
            "-p",
            config_dir.to_str().expect("utf8"),
            "-c",
            config_file.to_str().expect("utf8"),
        ])
        .expect("args");
        let mut config_paths = get_file_paths(&args);
        let default_storage = utils::resolve_directory_path(
            utils::get_default_path_for_home(Path::new(&home), DEFAULT_STORAGE_DIR).to_string_lossy().as_ref(),
        );
        assert_eq!(config_paths.storage_path, default_storage);

        std::fs::write(&config_file, "api:\n  host: 127.0.0.1\n  port: 8901\nstorage_dir: custom_data\n")
            .expect("write config");
        refresh_storage_path(&mut config_paths);
        let expected_storage = utils::resolve_directory_path(dir.path().join("custom_data").to_string_lossy().as_ref());
        assert_eq!(config_paths.storage_path, expected_storage);
    }
}
