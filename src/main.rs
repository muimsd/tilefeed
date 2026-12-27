// Tests start processes directly; the binary builds every child with
// `child_env` (clippy.toml).
#![cfg_attr(test, allow(clippy::disallowed_methods))]

mod admin;
mod cache;
mod child_env;
mod config;
mod diff;
mod dumpable;
mod events;
mod filewatch;
mod generator;
mod inspect;
mod mbtiles;
mod memory;
mod metrics;
mod mvt;
mod ondemand;
#[cfg(test)]
mod pg_tests;
mod pgtls;
mod pmtiles;
mod pools;
mod postgis;
mod registry;
mod server;
mod shutdown;
mod status;
mod storage;
mod tiles;
mod updater;
mod validate;
mod viewport;
mod webhook;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{error, info, warn};
use updater::start_listener_until;

#[derive(Parser)]
#[command(
    name = "tilefeed",
    version,
    about = "PostGIS vector tile generator with incremental MBTiles updates"
)]
struct Cli {
    /// Path to configuration file
    #[arg(short, long, default_value = "config.toml")]
    config: String,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Generate MBTiles from PostGIS using Tippecanoe (full rebuild)
    Generate {
        /// Resume the work files `memory` and `auto` builds left when an
        /// earlier run stopped (was killed, crashed, or ran out of memory),
        /// keeping the zooms, chunks and tiles they finished. Only when the
        /// data hasn't changed since: those tiles show it as it was then.
        #[arg(long)]
        resume: bool,
    },

    /// Watch PostgreSQL LISTEN/NOTIFY and update MBTiles incrementally
    Watch,

    /// Generate tiles, optionally publish, then watch for incremental updates
    Run {
        /// Start from the existing MBTiles instead of rebuilding it first
        #[arg(long)]
        skip_generate: bool,
    },

    /// Generate, then serve tiles over HTTP and watch for updates
    Serve {
        /// Serve the existing MBTiles immediately instead of rebuilding it first.
        /// Skips Tippecanoe/GDAL entirely, so restarts are instant and the server
        /// comes up even while PostgreSQL is unreachable.
        #[arg(long)]
        skip_generate: bool,
    },

    /// Inspect an MBTiles file (metadata, tile counts, sizes)
    Inspect {
        /// Path to the MBTiles file to inspect
        path: String,
    },

    /// Validate config against the actual database
    Validate,

    /// Export an MBTiles file to a PMTiles archive for static hosting
    Export {
        /// Path to the MBTiles file to read
        input: String,
        /// Path of the PMTiles archive to write
        output: String,
    },

    /// Compare two MBTiles files and show differences
    Diff {
        /// Path to the first MBTiles file
        path_a: String,
        /// Path to the second MBTiles file
        path_b: String,
    },
}

impl Commands {
    /// Short name used for logging and the startup metric.
    fn name(&self) -> &'static str {
        match self {
            Commands::Generate { .. } => "generate",
            Commands::Watch => "watch",
            Commands::Run { .. } => "run",
            Commands::Serve { .. } => "serve",
            Commands::Inspect { .. } => "inspect",
            Commands::Export { .. } => "export",
            Commands::Validate => "validate",
            Commands::Diff { .. } => "diff",
        }
    }

    /// Whether this invocation will run a full tile generation.
    fn generates(&self) -> bool {
        // Spelled out rather than `_ => false`, so a new subcommand that generates
        // has to answer this question instead of silently skipping the tool check.
        match self {
            Commands::Generate { .. } => true,
            Commands::Run { skip_generate } | Commands::Serve { skip_generate } => !skip_generate,
            Commands::Watch
            | Commands::Validate
            | Commands::Inspect { .. }
            | Commands::Export { .. }
            | Commands::Diff { .. } => false,
        }
    }

    /// Commands that keep running and apply changes.
    fn watches(&self) -> bool {
        matches!(
            self,
            Commands::Watch | Commands::Run { .. } | Commands::Serve { .. }
        )
    }

    /// Whether Tippecanoe/GDAL must be present. `validate` is a dry run of
    /// generation, so it reports a missing toolchain rather than passing and
    /// leaving the next `generate` to fail.
    fn needs_generation_tools(&self) -> bool {
        self.generates() || matches!(self, Commands::Validate)
    }
}

fn main() -> Result<()> {
    // First of all, before `.env`, the config or any secret is read and
    // before the runtime starts a thread: other processes of this user can't
    // read this one's environment in /proc (Linux; `TILEFEED_DUMPABLE=1`
    // opts out).
    let dumps = dumpable::forbid_dumps();
    // What `#[tokio::main]` builds.
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting the async runtime")?
        .block_on(run(dumps))
}

async fn run(dumps: dumpable::Outcome) -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    dumpable::log(&dumps);

    let _ = dotenvy::dotenv();

    // Before anything else: uptime is measured from here.
    metrics::init();

    let cli = Cli::parse();
    metrics::record_startup(cli.command.name(), cli.command.generates());

    match cli.command {
        Commands::Inspect { path } => {
            inspect::inspect_mbtiles(&path)?;
        }
        Commands::Diff { path_a, path_b } => {
            diff::diff_mbtiles(&path_a, &path_b)?;
        }
        Commands::Export { input, output } => {
            pmtiles::export(&input, &output)?;
        }
        _ => {
            // From here on a signal stops the process cleanly, between steps
            // too.
            shutdown::install();
            // Commands that need the full config
            let app_config = Arc::new(config::load_config(&cli.config)?);
            // Before any child starts: they don't get these secrets.
            child_env::configure(&app_config);
            memory::budget::configure(&app_config.memory);
            memory::crash::configure(&app_config.memory);
            let publisher =
                storage::StoragePublisher::from_config(&app_config.publish)?.map(Arc::new);

            // Create event bus for webhooks and SSE
            let event_tx = events::create_event_bus();

            // Start webhook notifier if configured
            if app_config.webhook.is_configured() {
                let notifier = webhook::WebhookNotifier::new(app_config.webhook.clone());
                notifier.start(&event_tx);
                info!(
                    "Webhook notifier started for {} URL(s)",
                    app_config.webhook.urls.len()
                );
            }

            // Tippecanoe and GDAL are only needed to generate or to validate; a
            // serving-only process should not require them to be installed at all.
            if cli.command.needs_generation_tools() {
                generator::check_required_tools(
                    &app_config.sources,
                    app_config.tippecanoe_bin.as_deref(),
                    app_config.ogr2ogr_bin.as_deref(),
                )?;
            } else if cli.command.watches() {
                // Sources with watch_files regenerate while running.
                let watched: Vec<config::SourceConfig> = app_config
                    .sources
                    .iter()
                    .filter(|s| !s.watch_files.is_empty())
                    .cloned()
                    .collect();
                generator::check_required_tools(
                    &watched,
                    app_config.tippecanoe_bin.as_deref(),
                    app_config.ogr2ogr_bin.as_deref(),
                )?;
            }

            // Before any startup generation, so a watched file changed while
            // it runs is regenerated afterwards.
            let baseline = filewatch::Baseline::capture(&app_config);
            let pools = Arc::new(pools::Pools::new(&app_config.source_pools));
            if app_config.admin.is_some() && !matches!(cli.command, Commands::Serve { .. }) {
                warn!("[admin] is only served by `serve`; ignoring it");
            }

            // Work files an earlier run left are never resumed (the data may
            // have changed since), unless `generate --resume` asks.
            let resume = matches!(cli.command, Commands::Generate { resume: true });
            if cli.command.generates() || cli.command.watches() {
                for source in &app_config.sources {
                    memory::remove_stale_work(source, resume);
                    filewatch::remove_stale_scratch(source);
                    generator::remove_stale_exports(&source.name);
                }
            }
            let start = memory::Start {
                resume,
                ..Default::default()
            };

            match cli.command {
                Commands::Generate { .. } => {
                    let reader = default_generation_reader(&app_config, false).await?;
                    let generated = or_shutdown(
                        "generation",
                        generate_all_sources(&app_config, &reader, &event_tx, true, start),
                    )
                    .await?;
                    if generated.is_none()
                        || or_shutdown(
                            "publishing",
                            publish_after_generate(&app_config, publisher.as_deref()),
                        )
                        .await?
                        .is_none()
                    {
                        // Not done: a script running it must not take it for done.
                        error!(
                            "`generate` was stopped by {} before it finished; \
                             the sources it hadn't finished keep their old tiles",
                            shutdown::signal_name()
                        );
                        std::process::exit(shutdown::exit_code());
                    }
                    info!("Tile generation complete");
                }
                Commands::Watch => {
                    watch_updates(app_config, publisher, event_tx, baseline, pools).await?;
                }
                Commands::Run { skip_generate } => {
                    if skip_generate {
                        info!("Skipping generation, watching existing MBTiles for updates...");
                    } else {
                        let reader = default_generation_reader(&app_config, true).await?;
                        if or_shutdown(
                            "generation",
                            generate_all_sources(&app_config, &reader, &event_tx, true, start),
                        )
                        .await?
                        .is_none()
                            || or_shutdown(
                                "publishing",
                                publish_after_generate(&app_config, publisher.as_deref()),
                            )
                            .await?
                            .is_none()
                        {
                            return Ok(());
                        }
                        info!("Tile generation complete, starting incremental watcher...");
                    }
                    watch_updates(app_config, publisher, event_tx, baseline, pools).await?;
                }
                Commands::Serve { skip_generate } => {
                    let mut generated = HashMap::new();
                    if skip_generate {
                        info!("Skipping generation, serving the existing MBTiles...");
                    } else if !app_config.sources.is_empty() {
                        let reader = default_generation_reader(&app_config, true).await?;
                        // Pre-builds run in the background once serving.
                        let Some(done) = or_shutdown(
                            "generation",
                            generate_all_sources(&app_config, &reader, &event_tx, false, start),
                        )
                        .await?
                        else {
                            return Ok(());
                        };
                        generated = done;
                        if or_shutdown(
                            "publishing",
                            publish_after_generate(&app_config, publisher.as_deref()),
                        )
                        .await?
                        .is_none()
                        {
                            return Ok(());
                        }
                        info!("Tile generation complete, starting server and watcher...");
                    }
                    let prebuild = !skip_generate;
                    serve_and_watch(
                        app_config, publisher, event_tx, baseline, pools, prebuild, generated,
                    )
                    .await?;
                }
                Commands::Validate => {
                    let valid = validate::validate_config(&app_config, &pools).await?;
                    if !valid {
                        std::process::exit(1);
                    }
                }
                // Already handled above
                Commands::Inspect { .. } | Commands::Diff { .. } | Commands::Export { .. } => {
                    unreachable!()
                }
            }
        }
    }

    Ok(())
}

/// Run `work` (a step of startup: `what`) unless tilefeed is asked to stop
/// first, or was already: then its builds are stopped, recorded as
/// interrupted rather than crashed (their work files kept for a `generate
/// --resume`). `None` when stopped.
async fn or_shutdown<T>(
    what: &str,
    work: impl std::future::Future<Output = Result<T>>,
) -> Result<Option<T>> {
    if shutdown::is_requested() {
        return Ok(None);
    }
    tokio::select! {
        result = work => result.map(Some),
        _ = shutdown::requested() => {
            memory::crash::stop_all();
            info!("Stopped during {what}");
            Ok(None)
        }
    }
}

/// MBTiles a crash left open (their WAL still beside them) are checked
/// before they are served: SQLite replays the WAL as it opens them, then
/// `PRAGMA quick_check` and the metadata. One that fails is generated
/// again (an on-demand source's prepared afresh).
async fn check_left_open(
    config: &config::AppConfig,
    reader: &postgis::PostgisReader,
) -> Result<()> {
    for source in &config.sources {
        let path = source.mbtiles_path.as_str();
        if !mbtiles::MbtilesStore::left_open(path) {
            continue;
        }
        // Its WAL is there because it's in use (a cron `generate`, another
        // `serve`), not left behind.
        if mbtiles::MbtilesStore::open_elsewhere(path) {
            info!(
                "Source '{}': {} is open in another process; not checking it",
                source.name, path
            );
            continue;
        }
        let checked = mbtiles::MbtilesStore::open(path).and_then(|s| s.check_integrity());
        match checked {
            Ok(()) => info!(
                "Source '{}': {} was not closed cleanly; checked, it is sound",
                source.name, path
            ),
            // Busy or unreadable is no sign of damage: never deleted for it.
            Err(e) if !mbtiles::is_damaged(&e) => warn!(
                "Source '{}': can't check {}, which was not closed cleanly ({:#}); leaving it as it is",
                source.name, path, e
            ),
            Err(e) => {
                warn!(
                    "Source '{}': {} was left damaged ({:#}); generating it again",
                    source.name, path, e
                );
                mbtiles::MbtilesStore::remove_files(path);
                let own = generation_reader(config, source)?;
                generator::generate_source(
                    source,
                    own.as_ref().unwrap_or(reader),
                    config.tippecanoe_bin.as_deref(),
                    config.ogr2ogr_bin.as_deref(),
                )
                .await
                .with_context(|| format!("Regenerating source '{}'", source.name))?;
            }
        }
    }
    Ok(())
}

/// Generate every config source. With `prebuild`, on-demand sources with
/// `prebuild_max_zoom` are pre-built here too, before this returns (`serve`
/// pre-builds them in the background instead, while serving). Returns when
/// each finished, for the sources' status.
async fn generate_all_sources(
    config: &config::AppConfig,
    reader: &postgis::PostgisReader,
    event_tx: &events::EventSender,
    prebuild: bool,
    how: memory::Start,
) -> Result<HashMap<String, status::Generated>> {
    let mut generated = HashMap::new();
    for source in &config.sources {
        let start = std::time::Instant::now();
        let own = generation_reader(config, source)?;
        let reader = own.as_ref().unwrap_or(reader);
        let mut result = generator::generate_source_with(
            source,
            reader,
            config.tippecanoe_bin.as_deref(),
            config.ogr2ogr_bin.as_deref(),
            how,
        )
        .await;
        if let (true, Ok(()), Some(max)) = (prebuild, &result, source.prebuild_max_zoom()) {
            result = prebuild_now(source, reader, max).await;
        }

        generator::record_generation(&source.name, start, &result);
        result?;
        // Generated from the database as it is now: a catch-up an earlier
        // run left unfinished is done.
        updater::clear_pending_catchup(source);

        let duration = start.elapsed();
        generated.insert(
            source.name.clone(),
            status::Generated {
                at: std::time::SystemTime::now(),
                duration,
            },
        );
        let _ = event_tx.send(events::TileEvent::GenerateComplete {
            source: source.name.clone(),
            duration_ms: duration.as_millis() as u64,
        });
    }
    Ok(generated)
}

/// Pre-build an on-demand source's low zooms into its (just prepared) MBTiles.
async fn prebuild_now(
    source: &config::SourceConfig,
    reader: &postgis::PostgisReader,
    max_zoom: u8,
) -> Result<()> {
    let store = mbtiles::MbtilesStore::open(&source.mbtiles_path)?;
    let status = Arc::new(memory::status::BuildStatus::new(source.min_zoom, max_zoom));
    memory::prebuild(source, reader, Arc::new(Mutex::new(store)), status).await
}

async fn publish_after_generate(
    config: &config::AppConfig,
    publisher: Option<&storage::StoragePublisher>,
) -> Result<()> {
    if !config.publish.publish_on_generate_enabled() {
        return Ok(());
    }

    if let Some(publisher) = publisher {
        for source in &config.sources {
            publisher
                .publish_mbtiles(&source.mbtiles_path, "full-generate")
                .await?;
        }
    }

    Ok(())
}

/// `[database]`'s reader for `generate_all_sources`: connected (so a wrong
/// setting fails at startup, before anything is built) when some source is
/// generated through it, or when `listens` (`run`, `serve`) and the LISTEN
/// connection will go to `[database]`; else lazy and never used. So a
/// `generate` whose every source has its own `database` may leave
/// `[database]` without a usable password.
pub(crate) async fn default_generation_reader(
    config: &config::AppConfig,
    listens: bool,
) -> Result<postgis::PostgisReader> {
    let listens_on_default =
        listens && config.updates.listen_enabled() && config.updates.listen_database.is_none();
    if listens_on_default || config.sources.iter().any(|s| s.database.is_none()) {
        postgis::PostgisReader::connect(&config.database).await
    } else {
        postgis::PostgisReader::lazy(&config.database)
    }
}

/// The reader a config source with its own `database` is generated through
/// (`None` for one on `[database]`): a pool of its own, sized like
/// `[database]`'s, without the source pools' `statement_timeout`, since a full
/// export is one long query.
pub(crate) fn generation_reader(
    config: &config::AppConfig,
    source: &config::SourceConfig,
) -> Result<Option<postgis::PostgisReader>> {
    let Some(db) = &source.database else {
        return Ok(None);
    };
    let mut db = db
        .resolve(&config.database)
        .with_context(|| format!("source '{}': database", source.name))?;
    db.pool_size = config.database.pool_size;
    Ok(Some(postgis::PostgisReader::lazy(&db)?))
}

/// The shared pool of a config source with its own `database`; `None` for
/// one on `[database]`.
pub(crate) fn source_pool(
    config: &config::AppConfig,
    pools: &pools::Pools,
    source: &config::SourceConfig,
) -> Result<Option<Arc<pools::SharedPool>>> {
    let Some(db) = &source.database else {
        return Ok(None);
    };
    let db = db
        .resolve_for_pool(&config.database)
        .with_context(|| format!("source '{}': database", source.name))?;
    Ok(Some(pools.get(&db)?))
}

/// Open every config source's MBTiles into a registry. `reader` serves the
/// sources on `[database]` (their renders); the others get their pool.
fn open_registry(
    config: &config::AppConfig,
    pools: &pools::Pools,
    reader: &postgis::PostgisReader,
) -> Result<Arc<registry::Registry>> {
    let registry = Arc::new(registry::Registry::new());
    for source in &config.sources {
        let store = mbtiles::MbtilesStore::open(&source.mbtiles_path)
            .with_context(|| format!("Cannot open source '{}'", source.name))?;
        let pool = source_pool(config, pools, source)?;
        let render_timeout = pool.is_some().then(|| pools.limits().query_timeout);
        registry.insert(Arc::new(registry::LiveSource::new(registry::SourceParts {
            config: source.clone(),
            store: Arc::new(Mutex::new(store)),
            reader: pool.as_ref().map_or(reader, |p| &p.reader).clone(),
            pool,
            origin: registry::Origin::Config,
            channel: source
                .channel
                .clone()
                .unwrap_or_else(|| config.updates.channel().to_string()),
            render_timeout,
        })));
    }
    Ok(registry)
}

/// Count each source's tiles in the background and report them.
///
/// `SELECT COUNT(*)` is a full scan, seconds of it on a large MBTiles, so it must
/// not sit between process start and the first served tile — the whole point of
/// `--skip-generate`. Tiles are served while this runs.
fn spawn_tile_count_report(registry: &registry::Registry) -> tokio::task::JoinHandle<()> {
    let stores: Vec<(String, Arc<Mutex<mbtiles::MbtilesStore>>)> = registry
        .list()
        .iter()
        .map(|s| (s.name().to_string(), s.store.clone()))
        .collect();

    tokio::spawn(async move {
        for (name, store) in stores {
            let count = {
                let store = store.lock().await;
                store.tile_count()
            };
            match count {
                Ok(count) => {
                    info!("Source '{}': {} tiles", name, count);
                    metrics::metrics()
                        .mbtiles_tiles_at_open
                        .with(&[&name])
                        .set(count as i64);
                }
                Err(e) => warn!("Could not count tiles for source '{}': {}", name, e),
            }
        }
    })
}

/// Start the dedicated metrics listener configured by `[metrics] port`.
///
/// `skip_if_serve_addr` is set by commands that run a tile server: that server
/// serves the metrics path itself when the two addresses coincide, so starting a
/// second listener on the same socket would just fail to bind.
fn spawn_metrics_exporter(
    config: &config::AppConfig,
    skip_if_serve_addr: bool,
) -> Option<tokio::task::JoinHandle<()>> {
    if skip_if_serve_addr && config.metrics_addr_is_serve_addr() {
        return None;
    }

    let (host, port) = config.metrics_addr()?;
    let path = config.metrics.path();

    Some(tokio::spawn(async move {
        // A metrics endpoint that can't bind must not take the pipeline down with
        // it, but it also must not fail silently — nothing else would notice.
        if let Err(e) = metrics::start_metrics_server(&host, port, &path).await {
            error!("Metrics server on port {} stopped: {}", port, e);
        }
    }))
}

async fn watch_updates(
    config: Arc<config::AppConfig>,
    publisher: Option<Arc<storage::StoragePublisher>>,
    event_tx: events::EventSender,
    baseline: filewatch::Baseline,
    pools: Arc<pools::Pools>,
) -> Result<()> {
    if !config.updates.listen_enabled() && !config.watches_files() {
        anyhow::bail!(
            "[updates] listen = false leaves `watch` nothing to do; use `serve`, or remove the setting"
        );
    }
    // Nothing renders on demand here; the reader is only a placeholder.
    let reader = postgis::PostgisReader::lazy(&config.database)?;
    if or_shutdown("the startup checks", check_left_open(&config, &reader))
        .await?
        .is_none()
    {
        return Ok(());
    }
    let registry = open_registry(&config, &pools, &reader)?;
    if shutdown::is_requested() {
        return Ok(());
    }

    info!(
        "Watching PostgreSQL notifications for {} source(s)",
        registry.len()
    );
    spawn_tile_count_report(&registry);
    let reaper = pools.spawn_reaper();

    let metrics_task = spawn_metrics_exporter(&config, false);

    let outputs = updater::UpdateOutputs {
        publisher: publisher.clone(),
        event_tx: Some(event_tx),
        cache: None,
    };
    let mut file_watch = watch_files(&config, &registry, &outputs, baseline)?;
    // None with `[updates] listen = false`: nothing to wait for at shutdown.
    let mut listener_task = config.updates.listen_enabled().then(|| {
        tokio::spawn(start_listener_until(
            config.clone(),
            registry,
            outputs,
            Some(shutdown::subscribe()),
        ))
    });

    tokio::select! {
        result = listener_ended(&mut listener_task) => {
            result??;
        }
        result = &mut file_watch => {
            file_watch_stopped(result)?;
        }
        _ = shutdown::requested() => {
            memory::crash::stop_all();
            finish_updates(&mut listener_task).await;
            info!("Incremental watcher shut down");
        }
    }

    file_watch.abort();
    reaper.abort();

    if let Some(task) = metrics_task {
        task.abort();
    }

    Ok(())
}

async fn serve_and_watch(
    config: Arc<config::AppConfig>,
    publisher: Option<Arc<storage::StoragePublisher>>,
    event_tx: events::EventSender,
    baseline: filewatch::Baseline,
    pools: Arc<pools::Pools>,
    prebuild: bool,
    generated: HashMap<String, status::Generated>,
) -> Result<()> {
    // Lazy, like the watcher: with --skip-generate, stored tiles are served
    // even while PostgreSQL is unreachable, and rendering starts once it is.
    // Renders of sources on `[database]` use this pool of their own.
    let render_reader = postgis::PostgisReader::lazy(&config.database)?;
    if or_shutdown(
        "the startup checks",
        check_left_open(&config, &render_reader),
    )
    .await?
    .is_none()
    {
        return Ok(());
    }
    let registry = open_registry(&config, &pools, &render_reader)?;
    if shutdown::is_requested() {
        return Ok(());
    }
    // The startup generation, in each source's status.
    for (name, done) in generated {
        if let Some(live) = registry.get(&name) {
            live.status.generated(done);
        }
    }
    if prebuild {
        // Into the stores just prepared; their tiles render on demand meanwhile.
        for live in registry.list() {
            memory::spawn_prebuild(&live);
        }
    }

    info!(
        "Starting server and watcher for {} source(s)",
        registry.len()
    );
    spawn_tile_count_report(&registry);
    let reaper = pools.spawn_reaper();

    let metrics_task = spawn_metrics_exporter(&config, true);

    let cache_config = &config.serve.cache;
    let tile_cache = cache_config.enabled().then(|| {
        info!(
            "Tile cache enabled ({} MB{})",
            cache_config.max_bytes() / (1024 * 1024),
            cache_config
                .ttl()
                .map(|t| format!(", ttl {}s", t.as_secs()))
                .unwrap_or_default()
        );
        Arc::new(cache::TileCache::new(
            cache_config.max_bytes(),
            cache_config.ttl(),
        ))
    });

    let outputs = updater::UpdateOutputs {
        publisher: publisher.clone(),
        event_tx: Some(event_tx.clone()),
        cache: tile_cache.clone(),
    };
    let mut file_watch = watch_files(&config, &registry, &outputs, baseline)?;
    let mut listener_task = if config.updates.listen_enabled() {
        Some(tokio::spawn(start_listener_until(
            config.clone(),
            registry.clone(),
            outputs,
            Some(shutdown::subscribe()),
        )))
    } else {
        if config.watches_files() {
            info!("[updates] listen = false: watching only the sources' watch_files");
        } else {
            info!("[updates] listen = false: serving without watching for changes");
        }
        None
    };
    // Admin sources may render on demand, so the admin API needs a renderer.
    let renderer = (config.admin.is_some() || config.sources.iter().any(|s| s.renders_on_demand()))
        .then(|| {
            Arc::new(ondemand::Renderer::new(
                config.serve.max_concurrent_renders(),
            ))
        });
    // Built before spawning: a routing, `[metrics] path` or admin token
    // problem must stop startup here, not from inside a background task.
    let admin = match &config.admin {
        Some(_) => Some(admin::build_admin(
            config.clone(),
            registry.clone(),
            pools.clone(),
            tile_cache.clone(),
        )?),
        None => None,
    };
    let server = server::build_server(&config, registry, Some(event_tx), tile_cache, renderer)?;
    let mut server_task = tokio::spawn(server.run());
    let mut admin_task = match admin {
        Some(admin) => tokio::spawn(admin.run()),
        None => tokio::spawn(std::future::pending::<Result<()>>()),
    };

    tokio::select! {
        result = listener_ended(&mut listener_task) => {
            result??;
        }
        result = &mut server_task => {
            result??;
        }
        result = &mut admin_task => {
            result??;
        }
        result = &mut file_watch => {
            file_watch_stopped(result)?;
        }
        _ = shutdown::requested() => {
            // Pre-builds stop and keep their work files for the next start.
            memory::crash::stop_all();
            finish_updates(&mut listener_task).await;
            server_task.abort();
            admin_task.abort();
            let _ = server_task.await;
            let _ = admin_task.await;
            info!("Server and watcher shut down");
        }
    }

    file_watch.abort();
    reaper.abort();
    if let Some(task) = metrics_task {
        task.abort();
    }

    Ok(())
}

/// How long shutdown waits for the updater to apply the low-zoom changes it
/// holds back: less than the 10 seconds `docker stop` (and most process
/// managers) give before SIGKILL.
const UPDATES_GRACE: std::time::Duration = std::time::Duration::from_secs(8);

type Listener = Option<tokio::task::JoinHandle<Result<()>>>;

/// The listener's end; never, without one.
async fn listener_ended(
    listener: &mut Listener,
) -> std::result::Result<Result<()>, tokio::task::JoinError> {
    match listener {
        Some(task) => task.await,
        None => std::future::pending().await,
    }
}

/// At shutdown: let the listener (which sees the flag too) apply what it
/// holds back, for at most [`UPDATES_GRACE`], then stop it. Without one
/// (`[updates] listen = false`) there is nothing to wait for.
async fn finish_updates(listener: &mut Listener) {
    let Some(listener) = listener else {
        return;
    };
    if tokio::time::timeout(UPDATES_GRACE, &mut *listener)
        .await
        .is_err()
    {
        warn!(
            "Held-back low-zoom updates were not applied within {}s; stopping without them \
             (those tiles are redrawn at the next change there, or the next generation)",
            UPDATES_GRACE.as_secs()
        );
        listener.abort();
        let _ = (&mut *listener).await;
    }
}

/// The task polling `watch_files`; one that never ends when no source has
/// any, so callers can always `select!` on it.
fn watch_files(
    config: &Arc<config::AppConfig>,
    registry: &Arc<registry::Registry>,
    outputs: &updater::UpdateOutputs,
    baseline: filewatch::Baseline,
) -> Result<tokio::task::JoinHandle<()>> {
    Ok(
        filewatch::spawn(config.clone(), registry.clone(), outputs.clone(), baseline)?
            .unwrap_or_else(|| tokio::spawn(std::future::pending())),
    )
}

/// The file watcher only ends by panicking: stop rather than run on without it.
fn file_watch_stopped(result: Result<(), tokio::task::JoinError>) -> Result<()> {
    result.context("file watcher failed")?;
    anyhow::bail!("file watcher stopped")
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(args).unwrap()
    }

    #[test]
    fn test_version_flag_reports_the_crate_version() {
        // A release that cannot say which release it is makes bug reports guesswork
        let err = match Cli::try_parse_from(["tilefeed", "--version"]) {
            Err(e) => e,
            Ok(_) => panic!("--version should short-circuit parsing"),
        };
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion);
        assert!(err.to_string().contains(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn test_short_version_flag() {
        let err = match Cli::try_parse_from(["tilefeed", "-V"]) {
            Err(e) => e,
            Ok(_) => panic!("-V should short-circuit parsing"),
        };
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion);
    }

    #[test]
    fn test_serve_generates_by_default() {
        let cli = parse(&["tilefeed", "serve"]);
        assert!(matches!(
            cli.command,
            Commands::Serve {
                skip_generate: false
            }
        ));
        assert!(cli.command.generates());
        assert_eq!(cli.command.name(), "serve");
    }

    #[test]
    fn test_serve_skip_generate() {
        let cli = parse(&["tilefeed", "serve", "--skip-generate"]);
        assert!(matches!(
            cli.command,
            Commands::Serve {
                skip_generate: true
            }
        ));
        // Drives both the Tippecanoe/GDAL precondition check and the startup metric
        assert!(!cli.command.generates());
    }

    #[test]
    fn test_run_skip_generate() {
        let cli = parse(&["tilefeed", "run", "--skip-generate"]);
        assert!(matches!(
            cli.command,
            Commands::Run {
                skip_generate: true
            }
        ));
        assert!(!cli.command.generates());
        assert_eq!(cli.command.name(), "run");
    }

    #[test]
    fn test_only_generating_commands_report_generates() {
        assert!(parse(&["tilefeed", "generate"]).command.generates());
        assert!(!parse(&["tilefeed", "watch"]).command.generates());
        assert!(!parse(&["tilefeed", "validate"]).command.generates());
        assert!(!parse(&["tilefeed", "inspect", "a.mbtiles"])
            .command
            .generates());
        assert!(!parse(&["tilefeed", "diff", "a.mbtiles", "b.mbtiles"])
            .command
            .generates());
    }

    #[test]
    fn test_command_names_are_stable() {
        for (args, name) in [
            (vec!["tilefeed", "generate"], "generate"),
            (vec!["tilefeed", "watch"], "watch"),
            (vec!["tilefeed", "run"], "run"),
            (vec!["tilefeed", "serve"], "serve"),
            (vec!["tilefeed", "validate"], "validate"),
            (vec!["tilefeed", "inspect", "a.mbtiles"], "inspect"),
            (vec!["tilefeed", "diff", "a.mbtiles", "b.mbtiles"], "diff"),
        ] {
            assert_eq!(parse(&args).command.name(), name);
        }
    }

    #[test]
    fn test_generate_resumes_only_when_asked() {
        assert!(matches!(
            parse(&["tilefeed", "generate"]).command,
            Commands::Generate { resume: false }
        ));
        assert!(matches!(
            parse(&["tilefeed", "generate", "--resume"]).command,
            Commands::Generate { resume: true }
        ));
        assert!(Cli::try_parse_from(["tilefeed", "serve", "--resume"]).is_err());
    }

    #[test]
    fn test_skip_generate_is_rejected_on_non_generating_commands() {
        // `watch` never generated in the first place, so the flag would be a lie
        assert!(Cli::try_parse_from(["tilefeed", "watch", "--skip-generate"]).is_err());
        assert!(Cli::try_parse_from(["tilefeed", "generate", "--skip-generate"]).is_err());
    }

    #[tokio::test]
    async fn test_a_busy_file_left_open_is_left_alone() {
        let dir = std::env::temp_dir().join(format!("tilefeed-busy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("out.mbtiles");
        // Another process mid-write, in rollback-journal mode: its journal
        // is beside the file, and it holds the file exclusively.
        let writer = rusqlite::Connection::open(&path).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode = DELETE;
                 CREATE TABLE metadata (name TEXT, value TEXT);
                 INSERT INTO metadata VALUES ('name', 'theirs');
                 CREATE TABLE tiles (zoom_level INTEGER, tile_column INTEGER, tile_row INTEGER, tile_data BLOB);
                 INSERT INTO tiles VALUES (0, 0, 0, x'01');
                 BEGIN EXCLUSIVE;
                 INSERT INTO tiles VALUES (1, 0, 0, x'02');",
            )
            .unwrap();
        assert!(mbtiles::MbtilesStore::left_open(&path.to_string_lossy()));
        let toml = format!(
            "[database]\nhost = \"127.0.0.1\"\nport = 1\nuser = \"u\"\npassword = \"\"\ndbname = \"d\"\n\
             [[sources]]\nname = \"busy\"\nmbtiles_path = {:?}\nmin_zoom = 0\nmax_zoom = 2\n\
             [[sources.layers]]\nname = \"l\"\ntable = \"l\"\n",
            path.to_string_lossy()
        );
        std::fs::write(dir.join("config.toml"), toml).unwrap();
        let config = config::load_config(&dir.join("config.toml").to_string_lossy()).unwrap();
        let reader = postgis::PostgisReader::lazy(&config.database).unwrap();
        // Busy is not damage: not deleted, not regenerated.
        check_left_open(&config, &reader).await.unwrap();
        writer.execute_batch("COMMIT").unwrap();
        let tiles: i64 = writer
            .query_row("SELECT COUNT(*) FROM tiles", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tiles, 2);
        assert!(path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `[database]` is unreachable and every source has its own `database`:
    /// `generate` never needs it, but `run`/`serve` LISTEN through it unless
    /// `listen_database` is set or LISTEN is off, so they must fail at
    /// startup rather than retry the listener forever.
    #[tokio::test]
    async fn test_default_reader_connects_only_when_something_uses_it() {
        let dir =
            std::env::temp_dir().join(format!("tilefeed-default-reader-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let load = |updates: &str| {
            let toml = format!(
                "[database]\nhost = \"127.0.0.1\"\nport = 1\nuser = \"u\"\ndbname = \"d\"\n\
                 [updates]\n{updates}\n\
                 [[sources]]\nname = \"own\"\nmbtiles_path = \"/tmp/own.mbtiles\"\nmin_zoom = 0\nmax_zoom = 2\n\
                 [sources.database]\nport = 2\n\
                 [[sources.layers]]\nname = \"l\"\ntable = \"l\"\n"
            );
            let path = dir.join("config.toml");
            std::fs::write(&path, toml).unwrap();
            config::load_config(&path.to_string_lossy()).unwrap()
        };
        let listening = load("");
        assert!(default_generation_reader(&listening, false).await.is_ok());
        assert!(
            default_generation_reader(&listening, true).await.is_err(),
            "run/serve must check [database] at startup when LISTEN uses it"
        );
        let elsewhere = load("[updates.listen_database]\nport = 3\n");
        assert!(default_generation_reader(&elsewhere, true).await.is_ok());
        let off = load("listen = false");
        assert!(default_generation_reader(&off, true).await.is_ok());

        // A source on `[database]` needs it whatever the command.
        let toml = std::fs::read_to_string(dir.join("config.toml"))
            .unwrap()
            .replace("[sources.database]\nport = 2\n", "");
        std::fs::write(dir.join("config.toml"), toml).unwrap();
        let shared = config::load_config(&dir.join("config.toml").to_string_lossy()).unwrap();
        assert!(default_generation_reader(&shared, false).await.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_startup_info_records_command_and_mode() {
        // A local registry: the process-wide one is shared with every other test
        // in this binary, and rendering it is not something to make order-dependent.
        let registry = metrics::Metrics::new();
        registry.record_startup("serve", false);

        let out = registry.render();
        assert!(out.contains("tilefeed_startup_info{command=\"serve\",generated=\"false\"} 1"));
    }
}
