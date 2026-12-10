use std::{
    io::stderr,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use anyhow::Context as _;
use arc_swap::ArcSwap;
use clap::Parser;
use haproxy_spoa_hub::{
    applied_config::{self, AppliedConfig},
    config, config_watcher, crash_handler, http_server, listener, metrics, plugin_loader, registry,
    validate,
};
use tokio::{runtime, sync::Mutex};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt, util::SubscriberInitExt};

#[derive(Parser)]
#[command(
    name = "haproxy-spoa-hub",
    version,
    about = "HAProxy SPOE agent plugin hub"
)]
struct Cli {
    /// Path to the TOML configuration file.
    #[arg(short, long, default_value = "/etc/haproxy-spoa-hub/config.toml")]
    config: PathBuf,

    /// Validate configuration and exit.
    #[arg(long)]
    check: bool,

    /// Run in validator-sidecar mode: bind a unix socket at this
    /// path, accept length-prefixed JSON validation requests, and
    /// dispatch them to plugins' `validate()` method without calling
    /// `init()`. Suppresses the SPOE listener — the hub does not
    /// serve traffic in this mode. See specs/004-validate-mode/.
    #[arg(long, value_name = "PATH")]
    validate_socket: Option<PathBuf>,
}

fn init_logging(log_level: &str) {
    tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(log_level)))
        .with(
            fmt::layer()
                .json()
                .flatten_event(true)
                .with_current_span(true)
                .with_target(true)
                .with_writer(stderr),
        )
        .init();
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    // Install the fatal-signal backtrace handler BEFORE any plugin
    // loading or runtime startup. Plugins are dlopen'd shared libraries
    // — the most likely SIGSEGV source — so the handler needs to be
    // armed before the first dlopen call. Failure to install is
    // non-fatal: log to stderr (logging isn't initialised yet) and
    // continue, so a missing libc::backtrace doesn't block startup.
    if let Err(e) = crash_handler::install() {
        eprintln!("warning: failed to install fatal-signal backtrace handler: {e}");
    }

    // Load and validate configuration
    let config_bytes = std::fs::read(&cli.config)
        .with_context(|| format!("failed to read config {}", cli.config.display()))?;
    let hub_config = parse_config(&config_bytes)?;
    init_logging(&hub_config.log_level);

    // Build tokio runtime with configurable worker threads.
    // thread_keep_alive is configurable to avoid cold-start thread creation
    // overhead (~10-50µs) when blocking pool threads are reaped between
    // traffic bursts. Default: 300s (tokio default is 10s).
    let capacity = config::resolve_max_blocking_threads(&hub_config);
    let (_primary, shared_capacity) = if cli.check || cli.validate_socket.is_some() {
        (None, capacity)
    } else {
        haproxy_spoa_hub::plugin_workers::configure(
            capacity,
            std::time::Duration::from_secs(hub_config.blocking_thread_keep_alive_secs),
        )?
    };
    let mut rt_builder = runtime::Builder::new_multi_thread();
    rt_builder
        .enable_all()
        .max_blocking_threads(shared_capacity)
        .thread_keep_alive(std::time::Duration::from_secs(
            hub_config.blocking_thread_keep_alive_secs,
        ));
    if let Some(threads) = hub_config.worker_threads {
        rt_builder.worker_threads(threads);
    }
    let rt = rt_builder.build()?;

    let applied = Arc::new(AppliedConfig::new(&cli.config));
    let _exporter = match hub_config.metrics_addr {
        Some(addr) if !cli.check && cli.validate_socket.is_none() => {
            Some(start_metrics(addr, &applied)?)
        }
        _ => None,
    };
    rt.block_on(async_main(cli, hub_config, &config_bytes, applied))
}

/// Scrapes and readiness checks block, in `spawn_blocking`. Give them one
/// separate slot so a slow plugin cannot starve them (or vice versa).
fn start_metrics(
    addr: SocketAddr,
    applied: &Arc<AppliedConfig>,
) -> anyhow::Result<runtime::Runtime> {
    let exporter = runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(1)
        .thread_name("spoa-metrics")
        .enable_all()
        .build()?;
    {
        let _context = exporter.enter();
        http_server::spawn(addr, metrics::init_metrics()?, Arc::clone(applied))?;
    }
    Ok(exporter)
}

async fn async_main(
    cli: Cli,
    hub_config: config::HubConfig,
    config_bytes: &[u8],
    applied: Arc<AppliedConfig>,
) -> anyhow::Result<()> {
    tracing::info!(config = %cli.config.display(), "configuration loaded");

    if let Some(threads) = hub_config.worker_threads {
        tracing::info!(worker_threads = threads, "custom worker thread count");
    }
    tracing::info!(
        max_blocking_threads = config::resolve_max_blocking_threads(&hub_config),
        "bounded blocking pool configured"
    );

    // --check mode: validate and exit
    if cli.check {
        tracing::info!("configuration valid");
        return Ok(());
    }

    // --validate-socket mode: bind unix socket, serve validation
    // requests, never start the SPOE listener. See FR-006/FR-007 in
    // specs/004-validate-mode/spec.md.
    if let Some(socket_path) = cli.validate_socket {
        return run_validator_mode(&hub_config, &socket_path).await;
    }

    // Load plugins
    let loaded = plugin_loader::load_all_plugins(
        &hub_config.plugin_dir,
        &hub_config.plugins,
        hub_config.default_timeout_ms,
        None,
    );

    if loaded.is_empty() {
        anyhow::bail!("no plugins loaded successfully — nothing to do");
    }

    tracing::info!(count = loaded.len(), "all plugins loaded");
    applied.record(
        config_bytes,
        applied_config::failed_plugins(&hub_config.plugins, &loaded),
    );

    // Warm the first dispatch thread. Tokio adds workers as simultaneous calls arrive.
    tokio::task::spawn_blocking(|| {}).await?;

    // Build plugin registry with execution plans, wrapped in ArcSwap
    // so SIGHUP can swap in a new registry without interrupting connections
    let registry = registry::shared_registry(loaded)?;

    // Set up graceful shutdown via CancellationToken
    let shutdown = CancellationToken::new();

    let shutdown_trigger = shutdown.clone();
    tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        tracing::info!("received shutdown signal, initiating graceful drain");
        shutdown_trigger.cancel();
    });

    let watcher = setup_config_reload(&registry, &cli.config, &applied, &shutdown);

    // Start listeners (returns after shutdown + drain, or on bind failure)
    let result = listener::start_listeners(
        &hub_config.listeners,
        Arc::clone(&registry),
        shutdown,
        hub_config.max_connections,
    )
    .await;

    // Release the filesystem watch before plugin shutdown.
    drop(watcher);

    // Always shutdown plugins, whether we're exiting cleanly or due to error
    registry.load().shutdown_all();

    if let Err(e) = &result {
        tracing::error!(error = %e, "listener failed");
    }
    tracing::info!("shutdown complete");
    result
}

/// Wait for a shutdown signal (SIGTERM or Ctrl-C on Unix, Ctrl-C elsewhere).
async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to listen for SIGTERM");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = sigterm.recv() => {},
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to listen for ctrl-c");
    }
}

/// Validator-mode entry point. Loads plugins without calling
/// `init()`, binds the unix socket, and serves requests until SIGTERM
/// or Ctrl-C. The SPOE listener is never started; metrics aren't
/// initialised either since the validator is purely a request-driven
/// validation server with no traffic to instrument.
async fn run_validator_mode(
    hub_config: &config::HubConfig,
    socket_path: &Path,
) -> anyhow::Result<()> {
    tracing::info!(
        socket = %socket_path.display(),
        plugins = hub_config.plugins.len(),
        "starting validator-sidecar mode"
    );

    let plugins =
        validate::load_all_plugins_for_validation(&hub_config.plugin_dir, &hub_config.plugins);
    if plugins.is_empty() {
        anyhow::bail!("no plugins loaded for validator mode — nothing to validate against");
    }
    tracing::info!(count = plugins.len(), "validator-mode plugins ready");

    let shutdown = CancellationToken::new();
    let shutdown_trigger = shutdown.clone();
    tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        tracing::info!("received shutdown signal, closing validator socket");
        shutdown_trigger.cancel();
    });

    validate::serve(
        socket_path,
        Arc::new(plugins),
        validate::ServerConfig::default(),
        shutdown,
    )
    .await?;

    tracing::info!("validator-sidecar shutdown complete");
    Ok(())
}

/// Wire up SIGHUP + file-watch as parallel triggers for the in-process
/// reload pipeline, plus a periodic ticker that updates the reload-age
/// gauge between actual reloads.
///
/// Returns the file-watcher handle. Caller keeps it alive (drop = stop
/// the inotify watch) until the listener returns.
///
/// Splitting this out of `async_main` keeps that function under the
/// 100-line clippy budget and groups the four interlocked spawns
/// (SIGHUP listener, file-watch bridge, file-watch consumer,
/// age-gauge ticker) in one place.
fn setup_config_reload(
    registry: &Arc<ArcSwap<registry::PluginRegistry>>,
    config_path: &Path,
    applied: &Arc<AppliedConfig>,
    shutdown: &CancellationToken,
) -> Option<notify::RecommendedWatcher> {
    // Last-success timestamp shared by the reload paths and the
    // age-gauge ticker. Initialised at startup so the gauge has a
    // sensible "since when" baseline before the first reload fires.
    let last_reload_success = Arc::new(Mutex::new(Instant::now()));

    // Mutex serialising apply_reload calls. SIGHUP and file-watch are
    // independent triggers; without this lock, two reloads racing would
    // both call `registry::swap_and_retire` and the loser would retire
    // (quiesce + drain + shut down) a registry that just became (or
    // briefly was) the active one. The lock makes each apply_reload()
    // observe a consistent before/after registry pair. Wasted
    // file-read+dlopen work in the rare race window is an acceptable
    // cost; the serialised-retire invariant matters more.
    let reload_lock = Arc::new(Mutex::new(()));

    // SIGHUP trigger.
    #[cfg(unix)]
    {
        let registry = Arc::clone(registry);
        let config_path = config_path.to_path_buf();
        let last_success = Arc::clone(&last_reload_success);
        let applied = Arc::clone(applied);
        let reload_lock = Arc::clone(&reload_lock);
        tokio::spawn(async move {
            let mut sig = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
                .expect("failed to listen for SIGHUP");
            loop {
                sig.recv().await;
                tracing::info!("received SIGHUP, reloading configuration");
                apply_reload(
                    &registry,
                    &config_path,
                    &last_success,
                    &applied,
                    &reload_lock,
                )
                .await;
            }
        });
    }

    // File-watch trigger: HAPTIC pushes a new config via the dataplane
    // API (atomic rename), the watcher reacts within milliseconds and
    // calls apply_reload() the same way SIGHUP does. Channel is bounded
    // to 1: any pending reload covers all enqueued changes.
    let (watch_tx, mut watch_rx) = tokio::sync::mpsc::channel::<()>(1);
    let watcher = match config_watcher::spawn(config_path, watch_tx, shutdown.clone()) {
        Ok(w) => Some(w),
        Err(e) => {
            // File-watch is best-effort. If it fails to attach (e.g.
            // unsupported filesystem), we log and continue — SIGHUP
            // still works as a manual fallback. Don't fail startup
            // over this.
            tracing::warn!(
                error = %e,
                "config-watch unavailable; falling back to SIGHUP-only reload"
            );
            None
        }
    };
    {
        let registry = Arc::clone(registry);
        let config_path = config_path.to_path_buf();
        let last_success = Arc::clone(&last_reload_success);
        let applied = Arc::clone(applied);
        let reload_lock = Arc::clone(&reload_lock);
        tokio::spawn(async move {
            while watch_rx.recv().await.is_some() {
                tracing::info!("config file change detected, reloading configuration");
                apply_reload(
                    &registry,
                    &config_path,
                    &last_success,
                    &applied,
                    &reload_lock,
                )
                .await;
            }
        });
    }

    // Periodic tick to keep the reload-age gauge fresh between actual
    // reloads. 30s is fine-grained enough for alerting (typical alert
    // window is minutes) and coarse enough not to fight prometheus
    // scrape cadence.
    {
        let last_success = Arc::clone(&last_reload_success);
        let shutdown = shutdown.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        let age = last_success.lock().await.elapsed().as_secs_f64();
                        metrics::update_config_reload_age(age);
                    }
                    () = shutdown.cancelled() => break,
                }
            }
        });
    }

    watcher
}

/// Apply a config reload triggered by SIGHUP or file-watch.
///
/// Calls `reload_plugins` to re-read the config + rebuild the plugin
/// registry, then hands the result to `registry::swap_and_retire`
/// (swap → quiesce → drain → shutdown). On parse / plugin-init failure
/// the previous registry stays in place — operators see the failure in
/// logs and metrics, traffic keeps flowing on last-known-good rules.
///
/// `reload_lock` serialises this function across the SIGHUP and
/// file-watch trigger paths. Without it, two reloads racing would
/// both call `swap_and_retire`, and the loser would retire a registry
/// that just briefly was the active one. We hold the lock across the
/// entire pipeline (file read + dlopen + swap + retire) so each
/// reload sees a consistent before/after registry pair. The cost in
/// the rare race window is one duplicated dlopen; the serialised-
/// retire invariant matters more.
///
/// Both reload paths converge here so the metrics + last-success
/// bookkeeping live in one place. Renaming this helper or splitting
/// the SIGHUP and file-watch paths would let those bookkeeping bits
/// drift out of sync (one path forgets to update the gauge, etc.) —
/// keep them unified.
async fn apply_reload(
    registry: &Arc<ArcSwap<registry::PluginRegistry>>,
    config_path: &Path,
    last_reload_success: &Arc<Mutex<Instant>>,
    applied: &AppliedConfig,
    reload_lock: &Arc<Mutex<()>>,
) {
    let _guard = reload_lock.lock().await;

    // Content-dedup: upstream controllers (HAPTIC) rewrite the file on every
    // reconcile via atomic rename, and a reload tears down in-flight plugin
    // state (fire-and-forget dispatchers such as mirror lose their background
    // work). Dedup and rebuild use one read so they see the same bytes.
    let bytes = match std::fs::read(config_path) {
        Ok(bytes) => bytes,
        Err(e) => {
            metrics::record_config_reload_failure();
            tracing::error!(
                error = %e,
                path = %config_path.display(),
                "config reload failed, keeping current config"
            );
            return;
        }
    };

    if applied.matches(&bytes) {
        tracing::info!(
            bytes = bytes.len(),
            "config file change detected but content unchanged; skipping reload"
        );
        metrics::record_config_reload_skipped();
        // Refresh the success age — the operator's intent ("the
        // config I want is loaded") is still met, even though we
        // didn't physically reload.
        *last_reload_success.lock().await = Instant::now();
        metrics::update_config_reload_age(0.0);
        return;
    }

    let load_result = reload_plugins(&bytes, &registry.load());

    match load_result {
        Ok((new_hub_config, failed_plugins, new_registry)) => {
            let drain_timeout = config::resolve_reload_drain_timeout(&new_hub_config);
            if drain_timeout.is_zero() {
                tracing::warn!(
                    "reload_drain_timeout_ms = 0; skipping quiesce and drain \
                     (in-flight work may be lost)"
                );
            }

            // Retire phase: swap → quiesce → drain → shutdown. The
            // swap atomically routes new NOTIFY frames to the new
            // registry; the quiesce wait lets dispatches that loaded
            // the pre-swap snapshot finish (so their fire-and-forget
            // background work is actually enqueued); the drain then
            // waits for that background work; only then is the old
            // plugin set shut down. See `registry::swap_and_retire`
            // for the ordering rationale and
            // `config::resolve_reload_drain_timeout` for how the
            // budget is computed.
            let report = registry::swap_and_retire(registry, new_registry, drain_timeout).await;

            if !drain_timeout.is_zero() {
                metrics::record_config_reload_drain_duration(report.retire_duration);
                if !report.quiesced_cleanly {
                    metrics::record_config_reload_quiesce_forced();
                }
                for (plugin_name, drained_cleanly) in &report.drain_results {
                    if !drained_cleanly {
                        metrics::record_config_reload_drain_forced(plugin_name);
                    }
                }
            }

            *last_reload_success.lock().await = Instant::now();
            applied.record(&bytes, failed_plugins);
            metrics::record_config_reload_success();
            tracing::info!("configuration reloaded successfully");
        }
        Err(e) => {
            metrics::record_config_reload_failure();
            tracing::error!(error = %e, "config reload failed, keeping current config");
        }
    }
}

fn parse_config(bytes: &[u8]) -> anyhow::Result<config::HubConfig> {
    let content = std::str::from_utf8(bytes)
        .map_err(|e| anyhow::anyhow!("config is not valid UTF-8: {e}"))?;
    Ok(config::HubConfig::load_from_str(content)?)
}

/// Parse `bytes` and build the successor registry. Plugins whose library
/// and params are unchanged keep their running instance from `previous`;
/// only the rest are created and initialised anew.
fn reload_plugins(
    bytes: &[u8],
    previous: &registry::PluginRegistry,
) -> anyhow::Result<(config::HubConfig, Vec<String>, registry::PluginRegistry)> {
    let hub_config = parse_config(bytes)?;
    let loaded = plugin_loader::load_all_plugins(
        &hub_config.plugin_dir,
        &hub_config.plugins,
        hub_config.default_timeout_ms,
        Some(previous),
    );

    if loaded.is_empty() {
        anyhow::bail!("reload produced no valid plugins, keeping current config");
    }

    let carried_over = loaded.iter().filter(|p| p.carried_over).count();
    tracing::info!(
        count = loaded.len(),
        carried_over,
        loaded = loaded.len() - carried_over,
        "plugins reloaded"
    );
    let failed = applied_config::failed_plugins(&hub_config.plugins, &loaded);
    let registry = registry::PluginRegistry::build(loaded)?;
    Ok((hub_config, failed, registry))
}
