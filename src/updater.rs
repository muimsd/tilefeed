use anyhow::{Context, Result};
use futures_util::StreamExt;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::time::{Duration, Instant};
use tokio_postgres::AsyncMessage;
use tracing::{error, info, warn};

use crate::cache::TileCache;
use crate::config::AppConfig;
use crate::events::EventSender;
use crate::mbtiles::MbtilesStore;
use crate::metrics::metrics;
use crate::postgis::{Bounds, PostgisReader};
use crate::registry::{LiveSource, Origin, Registry};
use crate::storage::StoragePublisher;
use crate::tiles::{tile_ranges_for_bounds, tiles_for_bounds, TileCoord, TileRange};

#[derive(Debug, Clone)]
struct UpdateEvent {
    layer_name: String,
    feature_id: i64,
    old_bounds: Option<Bounds>,
}

/// Where an applied update is reported: publishing, webhooks/SSE, tile cache.
#[derive(Clone, Default)]
pub struct UpdateOutputs {
    pub publisher: Option<Arc<StoragePublisher>>,
    pub event_tx: Option<EventSender>,
    pub cache: Option<Arc<TileCache>>,
}

/// Start the LISTEN/NOTIFY listener for incremental tile updates with auto-reconnect.
///
/// One connection (to `[updates] listen_database`, else `[database]`)
/// LISTENs on the channels of every source in `registry`, following it as
/// sources come and go. Each notification goes to the sources on its channel
/// that have its layer, and each source applies its updates in a task of its
/// own, so a source whose database is slow delays only its own updates.
#[cfg(test)]
pub async fn start_listener(
    config: Arc<AppConfig>,
    registry: Arc<Registry>,
    outputs: UpdateOutputs,
) -> Result<()> {
    start_listener_until(config, registry, outputs, None).await
}

/// [`start_listener`], until `stop` turns true: then each source applies
/// the low-zoom changes it holds back (`[updates] low_zoom_debounce_ms`)
/// at once, and this returns when they are written. (Notifications not
/// yet applied are not waited for.)
pub async fn start_listener_until(
    config: Arc<AppConfig>,
    registry: Arc<Registry>,
    outputs: UpdateOutputs,
    stop: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<()> {
    let listen_db = match &config.updates.listen_database {
        Some(db) => db
            .resolve(&config.database)
            .context("[updates] listen_database")?,
        None => config.database.clone(),
    };
    // Config sources on `[database]` update through this pool; the others
    // through their own.
    let workers = Workers::new(
        config.clone(),
        PostgisReader::lazy(&config.database)?,
        outputs,
        stop.clone(),
    );
    let mut stop = stop;
    tokio::select! {
        result = listen(&listen_db, &registry, &workers) => result,
        _ = stopped(&mut stop) => {
            workers.finish().await;
            Ok(())
        }
    }
}

/// Resolves once `stop` is true; never without one.
async fn stopped(stop: &mut Option<tokio::sync::watch::Receiver<bool>>) {
    if let Some(rx) = stop {
        if rx.wait_for(|stop| *stop).await.is_ok() {
            return;
        }
    }
    std::future::pending().await
}

fn is_stopped(stop: &Option<tokio::sync::watch::Receiver<bool>>) -> bool {
    stop.as_ref().is_some_and(|rx| *rx.borrow())
}

async fn listen(
    listen_db: &crate::config::DatabaseConfig,
    registry: &Arc<Registry>,
    workers: &Workers,
) -> Result<()> {
    let mut retry_count: u32 = 0;
    let max_retry_delay_secs: u64 = 60;

    loop {
        // After a lost connection (or a first attempt that failed), whatever
        // was written meanwhile was announced to nobody: PostgreSQL doesn't
        // keep notifications for a listener that isn't connected.
        let catch_up = retry_count > 0;
        // The listener only stops when the connection is gone. A real shutdown
        // aborts this task instead, so neither outcome here means "we are done":
        // returning would end the process, taking the HTTP tile server with it.
        let reason = match run_listener(listen_db, registry, workers, catch_up).await {
            Ok(()) => "listener stopped without an error".to_string(),
            Err(e) => format!("{:#}", e),
        };
        registry.listener.set_connected(false);

        retry_count += 1;
        metrics().listener_reconnects.get().inc();
        let delay_secs = (2u64.pow(retry_count.min(6))).min(max_retry_delay_secs);
        error!(
            "Listener connection lost: {}. Reconnecting in {}s (attempt {})...",
            reason, delay_secs, retry_count
        );
        tokio::time::sleep(Duration::from_secs(delay_secs)).await;
    }
}

/// Collect a debounced batch of notifications.
///
/// Returns `Err` when the channel closes: the source's worker is no longer
/// wanted (its source was removed).
#[cfg(test)]
async fn next_batch<T>(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<T>,
    debounce_ms: u64,
) -> Result<Vec<T>> {
    let first = rx.recv().await.context("notification channel closed")?;
    Ok(fill_batch(rx, first, debounce_ms).await)
}

/// The batch starting with `first`: it and whatever else arrives within
/// the debounce window.
async fn fill_batch<T>(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<T>,
    first: T,
    debounce_ms: u64,
) -> Vec<T> {
    let mut batch = vec![first];

    let deadline = Instant::now() + Duration::from_millis(debounce_ms);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Some(n)) => batch.push(n),
            // Timed out, or the channel closed mid-window: hand back what we have
            // and let the next call surface the closure.
            _ => break,
        }
    }

    batch
}

/// LISTEN on every source's channel and dispatch notifications until the
/// connection is lost. With `catch_up`, once LISTEN is in place every source
/// is brought up to date, for the notifications missed while no connection
/// listened.
async fn run_listener(
    listen_db: &crate::config::DatabaseConfig,
    registry: &Arc<Registry>,
    workers: &Workers,
    catch_up: bool,
) -> Result<()> {
    let tls = crate::pgtls::make_tls_connector(listen_db)?;
    let (client, mut connection) = listen_db.pg_config().connect(tls).await.with_context(|| {
        format!(
            "Failed to connect for LISTEN/NOTIFY (sslmode={})",
            listen_db.sslmode.as_str()
        )
    })?;

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<tokio_postgres::Notification>();

    let pump = tokio::spawn(async move {
        let mut stream = futures_util::stream::poll_fn(move |cx| connection.poll_message(cx));

        while let Some(msg) = stream.next().await {
            match msg {
                Ok(AsyncMessage::Notification(n)) => {
                    if tx.send(n).is_err() {
                        break;
                    }
                }
                Ok(AsyncMessage::Notice(notice)) => {
                    info!("PostgreSQL notice: {}", notice.message());
                }
                Ok(_) => {}
                Err(e) => {
                    error!("PostgreSQL connection error: {}", e);
                    break;
                }
            }
        }
    });
    // Dropping the client alone leaves the pump running while a query is
    // still in flight; it must stop with this connection.
    let _pump = AbortOnDrop(pump);

    let mut changes = registry.subscribe();
    let mut listening = BTreeSet::new();
    sync_channels(&client, registry, &mut listening).await?;
    registry.listener.set_connected(true);
    if catch_up {
        // In this order: with LISTEN in place first, a change committed from
        // here on is announced, and its notification reaches the source's
        // worker after the catch-up request, so it is applied on top of the
        // catch-up, never under it. Sources added or removed while nothing
        // listened are in the registry as it is now.
        workers.prune(registry);
        workers.catch_up(registry, &listening);
    }

    loop {
        tokio::select! {
            notification = rx.recv() => {
                let notification = notification.context("PostgreSQL notification channel closed")?;
                workers.dispatch(registry, &notification);
            }
            changed = changes.changed() => {
                if changed.is_err() {
                    return Ok(());
                }
                sync_channels(&client, registry, &mut listening).await?;
                workers.prune(registry);
            }
        }
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// LISTEN on every source's channel, and UNLISTEN those no source uses any
/// more. `listening` is what this connection listens on.
async fn sync_channels(
    client: &tokio_postgres::Client,
    registry: &Registry,
    listening: &mut BTreeSet<String>,
) -> Result<()> {
    let wanted = registry.channels();
    // Channel names are validated as plain lowercase identifiers, so quoting
    // is enough.
    for channel in wanted.difference(listening) {
        client
            .execute(&format!("LISTEN \"{channel}\""), &[])
            .await
            .with_context(|| format!("Failed to LISTEN on {channel}"))?;
        info!("Listening for {} notifications on PostgreSQL", channel);
    }
    for channel in listening.difference(&wanted) {
        client
            .execute(&format!("UNLISTEN \"{channel}\""), &[])
            .await
            .with_context(|| format!("Failed to UNLISTEN {channel}"))?;
        info!(
            "No source uses channel {} any more; stopped listening",
            channel
        );
    }
    *listening = wanted;
    registry.listener.set_channels(listening);
    Ok(())
}

/// Applies each source's updates in a task of its own, debounced per source.
struct Workers {
    shared: Arc<WorkerShared>,
    queues: std::sync::Mutex<HashMap<String, tokio::sync::mpsc::UnboundedSender<Job>>>,
    tasks: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

struct WorkerShared {
    config: Arc<AppConfig>,
    /// For config sources on `[database]`.
    default_reader: PostgisReader,
    outputs: UpdateOutputs,
    /// Shutting down: apply what is held back, and stop.
    stop: Option<tokio::sync::watch::Receiver<bool>>,
    /// Regenerations after a reconnect run one at a time, like startup
    /// generation: each reads its whole source (a `memory` or `auto` one
    /// also waits for `[memory]`'s build slots and budget).
    regenerations: Arc<tokio::sync::Semaphore>,
}

/// What a source's worker is asked to do.
enum Job {
    Update(UpdateEvent),
    /// The listener reconnected: changes made while it was down were never
    /// announced, so bring the whole source up to date.
    CatchUp,
}

impl Workers {
    fn new(
        config: Arc<AppConfig>,
        default_reader: PostgisReader,
        outputs: UpdateOutputs,
        stop: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> Self {
        Self {
            shared: Arc::new(WorkerShared {
                config,
                default_reader,
                outputs,
                stop,
                regenerations: Arc::new(tokio::sync::Semaphore::new(1)),
            }),
            queues: Default::default(),
            tasks: Default::default(),
        }
    }

    /// Wait for every worker to apply what it holds back and stop (they
    /// do once `stop` is true).
    async fn finish(&self) {
        let tasks = std::mem::take(&mut *self.tasks.lock().unwrap_or_else(|e| e.into_inner()));
        for task in tasks {
            let _ = task.await;
        }
    }

    /// Route a notification to the sources on its channel that have its layer.
    fn dispatch(&self, registry: &Arc<Registry>, notification: &tokio_postgres::Notification) {
        let payload = notification.payload();
        let event = match parse_notification(payload) {
            Ok(event) => event,
            Err(e) => {
                metrics().notifications.with(&["invalid_payload"]).inc();
                warn!("Invalid notification payload '{}': {}", payload, e);
                return;
            }
        };
        let sources = registry.route(notification.channel(), &event.layer_name);
        if sources.is_empty() {
            metrics().notifications.with(&["unknown_layer"]).inc();
            warn!(
                "Unknown layer '{}' on channel {}, not in any source",
                event.layer_name,
                notification.channel()
            );
            return;
        }
        metrics().notifications.with(&["routed"]).inc();
        for source in sources {
            self.send(registry, source.name(), Job::Update(event.clone()));
        }
    }

    /// Ask every source on a channel in `listening` to catch up on what
    /// changed while nothing listened (see [`Catchup`]).
    fn catch_up(&self, registry: &Arc<Registry>, listening: &BTreeSet<String>) {
        let sources: Vec<_> = registry
            .list()
            .into_iter()
            .filter(|s| listening.contains(&s.channel))
            .collect();
        if sources.is_empty() {
            return;
        }
        info!(
            "Listener reconnected: bringing {} source(s) up to date, since notifications sent while it was down are lost",
            sources.len()
        );
        for source in sources {
            self.send(registry, source.name(), Job::CatchUp);
        }
    }

    /// Queue `job` for source `name`'s worker, starting it if needed.
    fn send(&self, registry: &Arc<Registry>, name: &str, job: Job) {
        let mut queues = self.queues.lock().unwrap_or_else(|e| e.into_inner());
        let job = match queues.get(name) {
            Some(tx) => match tx.send(job) {
                Ok(()) => return,
                Err(e) => e.0,
            },
            None => job,
        };
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = tx.send(job);
        queues.insert(name.to_string(), tx);
        let task = tokio::spawn(source_worker(
            self.shared.clone(),
            registry.clone(),
            name.to_string(),
            rx,
        ));
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        tasks.retain(|t| !t.is_finished());
        tasks.push(task);
    }

    /// Stop the workers of removed sources.
    fn prune(&self, registry: &Registry) {
        self.queues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|name, _| registry.get(name).is_some());
    }
}

/// How often a failed batch is tried again (with the notifications that
/// arrived meanwhile) before its changes are given up on.
const UPDATE_RETRIES: u32 = 3;

/// The low zooms up to which a source's updates are held back and applied
/// together (`[updates] low_zoom_max`): `memory` sources, unless
/// `low_zoom_debounce_ms` is 0. An on-demand source (pre-built or not) only
/// drops the tiles an update touches, which costs nothing to do at once and
/// leaves no stale tile behind.
fn low_zoom_deferral(config: &AppConfig, source: &crate::config::SourceConfig) -> Option<u8> {
    (source.uses_memory_encoder()
        && !source.renders_on_demand()
        && !config.updates.low_zoom_debounce().is_zero())
    .then(|| config.updates.low_zoom_max().min(source.max_zoom))
}

/// Low-zoom changes waiting for their flush.
#[derive(Default)]
struct LowZooms {
    areas: Vec<crate::events::ChangedArea>,
    layers: BTreeSet<String>,
    /// When they are applied: one debounce after the first of them arrived,
    /// however many follow, so a steady stream of edits still lands.
    due: Option<Instant>,
    failures: u32,
}

impl LowZooms {
    fn add(
        &mut self,
        areas: Vec<crate::events::ChangedArea>,
        layers: &[UpdateEvent],
        wait: Duration,
    ) {
        if areas.is_empty() {
            return;
        }
        self.areas.extend(areas);
        self.layers
            .extend(layers.iter().map(|e| e.layer_name.clone()));
        self.due.get_or_insert_with(|| Instant::now() + wait);
    }
}

/// Apply the held-back low-zoom changes of source `name`.
async fn flush_low_zooms(
    shared: &WorkerShared,
    registry: &Registry,
    name: &str,
    low: &mut LowZooms,
) {
    let Some(mut source) = registry.get(name) else {
        *low = LowZooms::default();
        return;
    };
    let started = std::time::Instant::now();
    info!(
        "Applying {} held-back low-zoom change(s) for source '{}'",
        low.areas.len(),
        name
    );
    let result = loop {
        let reader = source.update_reader().unwrap_or(&shared.default_reader);
        let result = apply_areas(
            &shared.config,
            reader,
            &source.config,
            &source.store,
            &shared.outputs,
            &low.areas,
            &low.areas,
            low.layers.iter().cloned().collect(),
        )
        .await;
        #[cfg(test)]
        test::at_flush(name).await;
        // Replaced meanwhile: as for a batch (see `source_worker`), the
        // changes go to the successor too.
        if !source.is_retired() {
            break result;
        }
        match registry.get(name) {
            Some(next) if next.version != source.version => {
                info!(
                    "Source '{}' was replaced while updating its low zooms; applying them to the new definition",
                    name
                );
                source = next;
            }
            _ => break result,
        }
    };
    metrics()
        .update_duration
        .with(&[name])
        .observe_since(started);
    match result {
        Ok(()) => {
            metrics().low_zoom_flushes.with(&[name]).inc();
            *low = LowZooms::default();
        }
        Err(e) => {
            metrics().update_errors.with(&[name]).inc();
            source
                .stats
                .update_failures
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            source.stats.record_error(&e);
            low.failures += 1;
            if low.failures <= UPDATE_RETRIES {
                let wait = Duration::from_secs(1 << (low.failures - 1));
                error!(
                    "Failed to apply low-zoom changes of source '{}', retrying in {}s: {:#}",
                    name,
                    wait.as_secs(),
                    e
                );
                low.due = Some(Instant::now() + wait);
            } else {
                error!(
                    "Failed to apply low-zoom changes of source '{}', giving up on {} change(s): {:#}",
                    name,
                    low.areas.len(),
                    e
                );
                *low = LowZooms::default();
            }
        }
    }
}

/// Hooks for tests.
#[cfg(test)]
pub(crate) mod test {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use tokio::sync::Notify;

    /// Holds a source's next low-zoom flush once it has applied its
    /// changes: `started` fires, and it waits for `go`.
    #[derive(Default)]
    pub(crate) struct Gate {
        pub started: Notify,
        pub go: Notify,
    }

    fn gates() -> &'static Mutex<HashMap<String, Arc<Gate>>> {
        static GATES: std::sync::OnceLock<Mutex<HashMap<String, Arc<Gate>>>> =
            std::sync::OnceLock::new();
        GATES.get_or_init(Default::default)
    }

    pub(crate) fn hold_next_flush(source: &str) -> Arc<Gate> {
        let gate = Arc::new(Gate::default());
        gates()
            .lock()
            .unwrap()
            .insert(source.to_string(), gate.clone());
        gate
    }

    pub(crate) async fn at_flush(source: &str) {
        let gate = gates().lock().unwrap().remove(source);
        if let Some(gate) = gate {
            gate.started.notify_one();
            gate.go.notified().await;
        }
    }

    /// Holds a source's next catch-up regeneration once it has generated
    /// its scratch file, before the swap.
    pub(crate) fn hold_next_regeneration(source: &str) -> Arc<Gate> {
        hold_next_flush(&format!("regenerate:{source}"))
    }

    pub(crate) async fn at_regeneration(source: &str) {
        at_flush(&format!("regenerate:{source}")).await
    }
}

/// Apply one source's notifications, batch by batch, until it is removed.
async fn source_worker(
    shared: Arc<WorkerShared>,
    registry: Arc<Registry>,
    name: String,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<Job>,
) {
    let debounce_ms = shared.config.updates.debounce_ms.unwrap_or(200);
    let low_wait = shared.config.updates.low_zoom_debounce();
    let mut retry: Vec<UpdateEvent> = Vec::new();
    let mut failures = 0;
    let mut low = LowZooms::default();
    let mut catchup = Catchup::default();
    let mut stop = shared.stop.clone();
    loop {
        // Shutting down: what is held back is applied now, not lost.
        if is_stopped(&stop) {
            if low.due.is_some() {
                info!("Source '{name}': applying held-back low-zoom changes before shutting down");
                flush_low_zooms(&shared, &registry, &name, &mut low).await;
            }
            return;
        }
        let jobs = if retry.is_empty() {
            // Wait for a notification, for the low zooms to come due, or for
            // the next step of a catch-up.
            let first = tokio::select! {
                job = rx.recv() => job,
                _ = sleep_until(low.due) => {
                    flush_low_zooms(&shared, &registry, &name, &mut low).await;
                    continue;
                }
                step = catchup.next() => {
                    catch_up_step(&shared, &registry, &name, &mut catchup, &mut retry, step).await;
                    continue;
                }
                _ = stopped(&mut stop) => continue,
            };
            let Some(first) = first else {
                return;
            };
            fill_batch(&mut rx, first, debounce_ms).await
        } else {
            let mut jobs = Vec::new();
            while let Ok(job) = rx.try_recv() {
                jobs.push(job);
            }
            jobs
        };
        let mut events = std::mem::take(&mut retry);
        let mut catch_up = false;
        for job in jobs {
            match job {
                Job::Update(event) => events.push(event),
                Job::CatchUp => catch_up = true,
            }
        }
        // Before this batch's updates, so a regeneration starting now counts
        // them among those to apply again over its tiles.
        if catch_up {
            start_catch_up(&shared, &registry, &name, &mut catchup).await;
        }
        if events.is_empty() {
            continue;
        }
        // The source as it is now: a replaced source's updates go to its
        // successor.
        let Some(mut source) = registry.get(&name) else {
            return;
        };
        let result = loop {
            let result = apply_batch(&shared, &source, &events).await;
            // Replaced while the batch ran: what it wrote went to the old
            // definition (or a store the new one no longer reads), and a tile
            // the new one rendered meanwhile may predate the change. Apply the
            // batch again to the successor.
            if !source.is_retired() {
                break result;
            }
            match registry.get(&name) {
                Some(next) if next.version != source.version => {
                    info!(
                        "Source '{}' was replaced while updating; applying the batch to the new definition",
                        name
                    );
                    source = next;
                }
                _ => break result,
            }
        };
        match result {
            Ok(deferred) => {
                failures = 0;
                low.add(deferred, &events, low_wait);
                catchup.applied(&events);
            }
            Err(e) => {
                metrics().update_errors.with(&[&name]).inc();
                source
                    .stats
                    .update_failures
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                source.stats.record_error(&e);
                failures += 1;
                if failures <= UPDATE_RETRIES {
                    let wait = Duration::from_secs(1 << (failures - 1));
                    error!(
                        "Failed to update source '{}', retrying in {}s: {:#}",
                        name,
                        wait.as_secs(),
                        e
                    );
                    retry = events;
                    tokio::time::sleep(wait).await;
                } else {
                    failures = 0;
                    error!(
                        "Failed to update source '{}', giving up on {} change(s): {:#}",
                        name,
                        events.len(),
                        e
                    );
                    // A regeneration under way may still draw them.
                    catchup.applied(&events);
                }
            }
        }
    }
}

/// Resolves at `due`; never without one.
async fn sleep_until(due: Option<Instant>) {
    match due {
        Some(due) => tokio::time::sleep_until(due).await,
        None => std::future::pending().await,
    }
}

/// How a source catches up after the listener reconnected, when nothing
/// says what changed while it was down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CatchupKind {
    /// An on-demand source: drop every rendered tile (the store and the
    /// tile cache), so each is rendered afresh when next requested.
    Drop,
    /// A source tilefeed generates (the config file's): generate it again
    /// into a scratch file in the background, serving the current file
    /// meanwhile, and swap the result in through the open store.
    Regenerate,
    /// A file tilefeed doesn't generate (an admin source serving one), or a
    /// source whose regeneration keeps failing: render every stored tile
    /// again through the update path, a page at a time.
    Redraw,
}

impl CatchupKind {
    fn of(source: &LiveSource) -> Self {
        if source.config.renders_on_demand() {
            CatchupKind::Drop
        } else if source.origin == Origin::Config {
            CatchupKind::Regenerate
        } else {
            CatchupKind::Redraw
        }
    }

    fn action(self) -> &'static str {
        match self {
            CatchupKind::Drop => "dropped",
            CatchupKind::Regenerate => "regenerated",
            CatchupKind::Redraw => "redrawn",
        }
    }
}

/// Failed regenerations after which a catch-up redraws the stored tiles
/// instead (a backend that can't run here, say Tippecanoe missing under
/// `serve --skip-generate`).
const REGENERATE_ATTEMPTS: u32 = 3;

/// Stored tiles a redraw renders per step; updates are applied between steps.
const REDRAW_PAGE: usize = 64;

/// A source's catch-up after the listener reconnected. It runs in the
/// source's worker, which is the only writer of incremental updates to the
/// source, so an update is never overwritten by a catch-up that read the
/// database before it:
/// - a drop deletes tiles, which nothing stale can fill again (renders that
///   started before it aren't stored: it counts in `commit_count`);
/// - a redraw renders and writes each page between update batches, and an
///   update that commits while a page renders is applied after it;
/// - a regeneration runs beside the updates, which keep going to the served
///   file; once it is swapped in, every update applied since it started is
///   applied again over its tiles.
#[derive(Default)]
struct Catchup {
    regen: Option<Regen>,
    /// Another reconnect came while `regen` ran: it may have read the
    /// database before changes made during that outage, so it runs again
    /// once it is in.
    again: bool,
    redraw: Option<Redraw>,
    /// A failed catch-up is started again then.
    retry_at: Option<Instant>,
    failures: u32,
}

/// Distinct updates a regeneration keeps to apply again after its swap.
/// Past it, the swap would put back an older snapshot than the served
/// file without the means to bring it forward, so the result is discarded
/// and the source regenerated again (see [`Regen::overflowed`]).
const REPLAY_LIMIT: usize = 10_000;

/// A regeneration into a scratch file, running in a task of its own.
struct Regen {
    task: tokio::task::JoinHandle<Result<()>>,
    /// Its own file, never another run's: a run being dropped may still be
    /// writing its own.
    scratch: String,
    /// The definition it generates.
    source: crate::config::SourceConfig,
    version: u64,
    started: std::time::Instant,
    /// The store's `replacement_count` when it started: another swap since
    /// (a `watch_files` regeneration) is newer than what it read.
    replacements: u64,
    /// Updates applied to the served file since it started, each once.
    replay: Vec<UpdateEvent>,
    seen: std::collections::HashSet<ReplayKey>,
    /// More than [`REPLAY_LIMIT`] distinct updates came: `replay` is
    /// incomplete.
    overflowed: bool,
}

/// An update as far as applying it again goes: the layer, the row, and
/// where it was before (each old place has to be redrawn).
type ReplayKey = (String, i64, Option<[u64; 4]>);

impl Regen {
    fn record(&mut self, event: &UpdateEvent) {
        if self.overflowed {
            return;
        }
        let old = event
            .old_bounds
            .as_ref()
            .map(|b| [b.min_lon, b.min_lat, b.max_lon, b.max_lat].map(f64::to_bits));
        if !self
            .seen
            .insert((event.layer_name.clone(), event.feature_id, old))
        {
            return;
        }
        if self.replay.len() >= REPLAY_LIMIT {
            self.overflowed = true;
            self.replay = Vec::new();
            self.seen = Default::default();
            return;
        }
        self.replay.push(event.clone());
    }
}

impl Drop for Regen {
    fn drop(&mut self) {
        self.task.abort();
        // Generators kill their child processes when dropped; whatever the
        // run wrote goes with it.
        crate::filewatch::remove_scratch(&self.source, &self.scratch);
    }
}

/// A redraw of the stored tiles, in order, a page at a time.
struct Redraw {
    version: u64,
    /// The last tile done.
    after: Option<TileCoord>,
    tiles: usize,
    started: std::time::Instant,
    /// Failed attempts at the current page, and when to try it again.
    failures: u32,
    not_before: Option<Instant>,
}

impl Redraw {
    fn new(version: u64) -> Self {
        Self {
            version,
            after: None,
            tiles: 0,
            started: std::time::Instant::now(),
            failures: 0,
            not_before: None,
        }
    }
}

/// What a catch-up does next.
enum Step {
    Regenerated(Result<()>),
    Redraw,
    Retry,
}

impl Catchup {
    /// The next step; pending while there is none.
    async fn next(&mut self) -> Step {
        if let Some(regen) = &mut self.regen {
            return Step::Regenerated(match (&mut regen.task).await {
                Ok(result) => result,
                Err(e) => Err(anyhow::anyhow!("the regeneration task failed: {e}")),
            });
        }
        if let Some(redraw) = &self.redraw {
            if let Some(at) = redraw.not_before {
                tokio::time::sleep_until(at).await;
            }
            return Step::Redraw;
        }
        if let Some(at) = self.retry_at {
            tokio::time::sleep_until(at).await;
            return Step::Retry;
        }
        std::future::pending().await
    }

    /// `events` were applied to the served file.
    fn applied(&mut self, events: &[UpdateEvent]) {
        if let Some(regen) = &mut self.regen {
            for event in events {
                regen.record(event);
            }
        }
    }

    /// A catch-up of `source` failed: start it again after a backoff.
    fn failed(&mut self, source: &LiveSource, kind: CatchupKind, e: &anyhow::Error) {
        let name = source.name();
        metrics().update_errors.with(&[name]).inc();
        source
            .stats
            .update_failures
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        source.stats.record_error(e);
        self.failures += 1;
        let wait = Duration::from_secs(5 << (self.failures - 1).min(6));
        error!(
            "Source '{}': catching up after the reconnect ({}) failed, trying again in {}s: {:#}",
            name,
            kind.action(),
            wait.as_secs(),
            e
        );
        self.retry_at = Some(Instant::now() + wait);
    }
}

/// Start catching up source `name` (see [`Catchup`]).
async fn start_catch_up(
    shared: &Arc<WorkerShared>,
    registry: &Registry,
    name: &str,
    catchup: &mut Catchup,
) {
    let Some(source) = registry.get(name) else {
        return;
    };
    catchup.retry_at = None;
    let mut kind = CatchupKind::of(&source);
    if kind == CatchupKind::Regenerate && catchup.failures >= REGENERATE_ATTEMPTS {
        warn!(
            "Source '{}': regenerating failed {} times; redrawing its stored tiles instead \
             (rows added where it has no tile yet appear with their next update)",
            name, catchup.failures
        );
        kind = CatchupKind::Redraw;
    }
    match kind {
        CatchupKind::Drop => {
            if let Err(e) = drop_rendered(shared, &source).await {
                catchup.failed(&source, kind, &e);
            } else {
                catchup.failures = 0;
            }
        }
        CatchupKind::Regenerate if catchup.regen.is_some() => {
            info!(
                "Source '{}': reconnected again while regenerating; regenerating once more after this one",
                name
            );
            catchup.again = true;
        }
        CatchupKind::Regenerate => start_regeneration(shared, &source, catchup).await,
        CatchupKind::Redraw => {
            // From the start again: the new outage may have changed tiles
            // already redrawn.
            info!(
                "Source '{}': redrawing its stored tiles, {} at a time, after the reconnect",
                name, REDRAW_PAGE
            );
            catchup.redraw = Some(Redraw::new(source.version));
        }
    }
}

/// Run the next step of a catch-up.
async fn catch_up_step(
    shared: &Arc<WorkerShared>,
    registry: &Registry,
    name: &str,
    catchup: &mut Catchup,
    retry: &mut Vec<UpdateEvent>,
    step: Step,
) {
    match step {
        Step::Retry => start_catch_up(shared, registry, name, catchup).await,
        Step::Redraw => redraw_page(shared, registry, name, catchup).await,
        Step::Regenerated(result) => {
            finish_regeneration(shared, registry, name, catchup, retry, result).await
        }
    }
}

/// Drop every tile an on-demand source rendered, in its store and in the
/// tile cache; they are rendered afresh when next requested. `bounds`
/// widens to the data's extent, since nothing outside it is rendered and
/// rows may have been added beyond it. A running pre-build read an older
/// snapshot: it is stopped (writing nothing more) and started again.
async fn drop_rendered(shared: &WorkerShared, source: &Arc<LiveSource>) -> Result<()> {
    let started = std::time::Instant::now();
    let name = source.name();
    let config = &source.config;
    let reader = source.update_reader().unwrap_or(&shared.default_reader);
    let extent = crate::generator::data_extent(config, reader).await;
    if let Some(build) = source.build_status() {
        // Copies into the store skip dirty tiles, checked under its lock.
        build.mark_dirty(&[Bounds {
            min_lon: -180.0,
            min_lat: -90.0,
            max_lon: 180.0,
            max_lat: 90.0,
        }]);
        build.cancel();
    }
    let store = source.store.lock().await;
    let mut deleted = 0;
    in_transaction(&store, || {
        deleted = store.delete_all_tiles()?;
        if let Ok(Some(e)) = &extent {
            store.widen_bounds([[e.min_lon, e.min_lat, e.max_lon, e.max_lat]], true)?;
        }
        Ok(())
    })?;
    drop(store);
    if let Some(cache) = &shared.outputs.cache {
        cache.clear_source(name);
    }
    metrics().tiles_deleted.with(&[name]).add(deleted as u64);
    if config.prebuild_max_zoom().is_some() {
        crate::memory::spawn_prebuild(source);
    }
    info!(
        "Source '{}': dropped {} rendered tile(s) after the reconnect; they render afresh on request",
        name, deleted
    );
    caught_up(shared, source, CatchupKind::Drop, deleted, started).await;
    // The tiles are gone either way; a failed extent is read again.
    extent.map(|_| ()).context("reading the data's extent")
}

/// Start regenerating `source` into a scratch file in the background.
async fn start_regeneration(
    shared: &Arc<WorkerShared>,
    source: &LiveSource,
    catchup: &mut Catchup,
) {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let scratch = format!(
        "{}.catchup-{}-{}",
        source.config.mbtiles_path,
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let replacements = source.store.lock().await.replacement_count();
    let definition = source.config.clone();
    let task = {
        let shared = shared.clone();
        let definition = definition.clone();
        let scratch = scratch.clone();
        tokio::spawn(async move {
            let _turn = shared
                .regenerations
                .acquire()
                .await
                .context("regenerations closed")?;
            // A source with its own database generates through a pool of its
            // own settings, as at startup.
            let own = crate::generation_reader(&shared.config, &definition)?;
            let reader = own.as_ref().unwrap_or(&shared.default_reader);
            crate::filewatch::generate_into(&shared.config, reader, &definition, &scratch).await?;
            #[cfg(test)]
            test::at_regeneration(&definition.name).await;
            Ok(())
        })
    };
    info!(
        "Source '{}': regenerating after the reconnect; its current tiles are served meanwhile",
        source.name()
    );
    catchup.redraw = None;
    catchup.regen = Some(Regen {
        task,
        scratch,
        source: definition,
        version: source.version,
        started: std::time::Instant::now(),
        replacements,
        replay: Vec::new(),
        seen: Default::default(),
        overflowed: false,
    });
}

/// A regeneration ended: swap it in and apply again the updates made
/// meanwhile (they may postdate what it read), or try again later. Nothing
/// is swapped when the store's contents were replaced meanwhile (a
/// `watch_files` regeneration, newer than what this one read: it
/// regenerates again), or when more updates came than it could apply
/// again (a failure, retried and in the end redrawn instead).
async fn finish_regeneration(
    shared: &Arc<WorkerShared>,
    registry: &Registry,
    name: &str,
    catchup: &mut Catchup,
    retry: &mut Vec<UpdateEvent>,
    result: Result<()>,
) {
    let Some(mut regen) = catchup.regen.take() else {
        return;
    };
    let again = std::mem::take(&mut catchup.again);
    // Removed or replaced: nothing to swap into, and dropping `regen`
    // removes its file. Only config sources regenerate, and those are never
    // replaced or removed while the process runs; a successor would catch
    // up through a job of its own.
    let Some(source) = registry.get(name).filter(|s| s.version == regen.version) else {
        return;
    };
    let swapped = match result {
        Err(e) => Err(e),
        Ok(()) if regen.overflowed => Err(anyhow::anyhow!(
            "more than {REPLAY_LIMIT} updates arrived while regenerating, too many to apply again over its tiles"
        )),
        Ok(()) => {
            let store = source.store.lock().await;
            if store.replacement_count() != regen.replacements {
                Ok(false)
            } else {
                crate::filewatch::blocking(|| store.replace_contents_from(&regen.scratch))
                    .with_context(|| format!("Failed to swap in {}", regen.scratch))
                    .map(|()| true)
            }
        }
    };
    match swapped {
        Ok(false) => {
            drop(regen);
            info!(
                "Source '{}': its file was regenerated for a watched file while it caught up; \
                 regenerating again, since that one may predate the outage",
                name
            );
            start_regeneration(shared, &source, catchup).await;
        }
        Ok(true) => {
            crate::generator::record_generation(name, regen.started, &Ok(()));
            catchup.failures = 0;
            if let Some(cache) = &shared.outputs.cache {
                cache.clear_source(name);
            }
            info!(
                "Source '{}': regenerated after the reconnect in {:.1}s; applying {} update(s) made meanwhile again",
                name,
                regen.started.elapsed().as_secs_f64(),
                regen.replay.len()
            );
            retry.append(&mut regen.replay);
            let started = regen.started;
            drop(regen);
            caught_up(shared, &source, CatchupKind::Regenerate, 0, started).await;
            if again {
                start_regeneration(shared, &source, catchup).await;
            }
        }
        // The current tiles stay, with the updates applied to them.
        Err(e) => {
            let started = regen.started;
            drop(regen);
            catchup.failed(&source, CatchupKind::Regenerate, &e);
            crate::generator::record_generation(name, started, &Err(e));
        }
    }
}

/// Render the next page of stored tiles again, or finish the redraw.
async fn redraw_page(
    shared: &WorkerShared,
    registry: &Registry,
    name: &str,
    catchup: &mut Catchup,
) {
    let Some(source) = registry.get(name) else {
        catchup.redraw = None;
        return;
    };
    let Some(redraw) = catchup.redraw.as_mut() else {
        return;
    };
    if redraw.version != source.version {
        // Replaced: the new definition's tiles, from the start.
        *redraw = Redraw::new(source.version);
    }
    let config = &source.config;
    let page = source
        .store
        .lock()
        .await
        .tile_coords_after(redraw.after, REDRAW_PAGE);
    let page = match page {
        Ok(page) => page,
        Err(e) => {
            redraw_failed(redraw, &source, None, &e);
            return;
        }
    };
    let Some(last) = page.last().copied() else {
        let redraw = catchup.redraw.take().expect("a redraw");
        catchup.failures = 0;
        info!(
            "Source '{}': redrew {} stored tile(s) after the reconnect in {:.1}s",
            name,
            redraw.tiles,
            redraw.started.elapsed().as_secs_f64()
        );
        caught_up(
            shared,
            &source,
            CatchupKind::Redraw,
            redraw.tiles,
            redraw.started,
        )
        .await;
        return;
    };
    let tiles: Vec<TileCoord> = page
        .into_iter()
        .filter(|t| (config.min_zoom..=config.max_zoom).contains(&t.z))
        .collect();
    if !tiles.is_empty() {
        let reader = source.update_reader().unwrap_or(&shared.default_reader);
        let replacements = source.store.lock().await.replacement_count();
        let encoded = regenerate_tiles(&shared.config, reader, config, &tiles).await;
        let cache = shared.outputs.cache.as_ref();
        match write_tiles(
            config,
            &source.store,
            cache,
            &encoded,
            &[],
            Some(replacements),
        )
        .await
        {
            // Swapped meanwhile: this page again.
            Ok(false) => return,
            Ok(true) if encoded.len() == tiles.len() => {}
            Ok(true) => {
                let e = anyhow::anyhow!(
                    "{} of {} tile(s) failed to render",
                    tiles.len() - encoded.len(),
                    tiles.len()
                );
                if redraw_failed(redraw, &source, Some(last), &e) {
                    return;
                }
            }
            Err(e) => {
                if redraw_failed(redraw, &source, Some(last), &e) {
                    return;
                }
            }
        }
    }
    redraw.after = Some(last);
    redraw.tiles += tiles.len();
    redraw.failures = 0;
    redraw.not_before = None;
}

/// A page of a redraw failed. Returns true to try it again after a backoff,
/// false (after [`UPDATE_RETRIES`]) to move past it.
fn redraw_failed(
    redraw: &mut Redraw,
    source: &LiveSource,
    last: Option<TileCoord>,
    e: &anyhow::Error,
) -> bool {
    let name = source.name();
    metrics().update_errors.with(&[name]).inc();
    source.stats.record_error(e);
    redraw.failures += 1;
    if redraw.failures <= UPDATE_RETRIES || last.is_none() {
        let wait = Duration::from_secs(1 << (redraw.failures - 1).min(6));
        error!(
            "Source '{}': redrawing stored tiles after the reconnect failed, retrying in {}s: {:#}",
            name,
            wait.as_secs(),
            e
        );
        redraw.not_before = Some(Instant::now() + wait);
        return true;
    }
    error!(
        "Source '{}': redrawing stored tiles after the reconnect failed, moving past them: {:#}",
        name, e
    );
    false
}

/// A catch-up of `source` is done: count it, publish, and tell webhooks and
/// SSE clients the whole source may have changed (a regeneration as a
/// generation, the others as an update without `areas`, which every
/// viewport receives).
async fn caught_up(
    shared: &WorkerShared,
    source: &LiveSource,
    kind: CatchupKind,
    tiles: usize,
    started: std::time::Instant,
) {
    let name = source.name();
    let config = &shared.config;
    metrics()
        .reconnect_refreshes
        .with(&[name, kind.action()])
        .inc();
    let regenerated = kind == CatchupKind::Regenerate;
    if let Some(publisher) = &shared.outputs.publisher {
        let (enabled, reason) = if regenerated {
            (
                config.publish.publish_on_generate_enabled(),
                "full-generate",
            )
        } else {
            (
                config.publish.publish_on_update_enabled(),
                "incremental-update",
            )
        };
        if enabled {
            // Fold the WAL into the file first, or a copy misses the commits.
            let published = match source.store.lock().await.checkpoint() {
                Ok(()) => {
                    publisher
                        .publish_mbtiles(&source.config.mbtiles_path, reason)
                        .await
                }
                Err(e) => Err(e),
            };
            if let Err(e) = published {
                error!("Source '{}': publishing failed: {:#}", name, e);
            }
        }
    }
    let Some(event_tx) = &shared.outputs.event_tx else {
        return;
    };
    let event = if regenerated {
        crate::events::TileEvent::GenerateComplete {
            source: name.to_string(),
            duration_ms: started.elapsed().as_millis() as u64,
        }
    } else {
        let zooms = (source.config.min_zoom..=source.config.max_zoom).collect();
        let layers = source
            .config
            .layers
            .iter()
            .flat_map(|l| {
                std::iter::once(l.name.clone())
                    .chain(l.derived_layers().into_iter().map(|(n, _)| n))
            })
            .collect();
        crate::events::TileEvent::update_complete(
            name.to_string(),
            tiles,
            &zooms,
            source.config.max_zoom,
            layers,
        )
    };
    let _ = event_tx.send(event);
}

/// Apply `events` to `source` once, with its metrics. Returns the changes
/// held back for the low-zoom flush.
async fn apply_batch(
    shared: &WorkerShared,
    source: &LiveSource,
    events: &[UpdateEvent],
) -> Result<Vec<crate::events::ChangedArea>> {
    let name = source.name();
    info!(
        "Processing batch of {} notification(s) for source '{}'",
        events.len(),
        name
    );
    let reader = source.update_reader().unwrap_or(&shared.default_reader);
    let events: Vec<&UpdateEvent> = events.iter().collect();
    let started = std::time::Instant::now();
    let build = source.build_status().filter(|b| !b.phase().finished());
    let result = update_source(
        &shared.config,
        reader,
        &source.config,
        &source.store,
        &shared.outputs,
        &events,
        build.as_deref(),
        low_zoom_deferral(&shared.config, &source.config),
    )
    .await;
    metrics()
        .update_duration
        .with(&[name])
        .observe_since(started);
    metrics().update_batches.with(&[name]).inc();
    result
}

fn parse_notification(payload: &str) -> Result<UpdateEvent> {
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(payload) {
        let layer_name = json["layer"]
            .as_str()
            .context("Missing 'layer' in notification")?
            .to_string();
        let feature_id = json["id"]
            .as_i64()
            .context("Missing 'id' in notification")?;

        // The trigger sends nulls when the old geometry was NULL. Anything but
        // four numbers forming a box is no old location at all — defaulting
        // the gaps to 0 would regenerate (and announce) tiles at 0,0.
        let old_bounds = json.get("old_bounds").and_then(|ob| {
            let field = |k: &str| ob[k].as_f64().filter(|v| v.is_finite());
            let bounds = Bounds {
                min_lon: field("min_lon")?,
                min_lat: field("min_lat")?,
                max_lon: field("max_lon")?,
                max_lat: field("max_lat")?,
            };
            (bounds.min_lon <= bounds.max_lon && bounds.min_lat <= bounds.max_lat).then_some(bounds)
        });

        return Ok(UpdateEvent {
            layer_name,
            feature_id,
            old_bounds,
        });
    }

    let parts: Vec<&str> = payload.splitn(2, ':').collect();
    if parts.len() != 2 {
        anyhow::bail!("Expected format 'layer:id' or JSON");
    }

    Ok(UpdateEvent {
        layer_name: parts[0].to_string(),
        feature_id: parts[1].parse()?,
        old_bounds: None,
    })
}

/// Update a single source's MBTiles with affected tiles.
///
/// With `defer_low` (sources drawn by the memory encoder), the changes at
/// zooms up to it are not applied now but returned, for the worker to apply
/// together after `[updates] low_zoom_debounce_ms`: a low-zoom tile covers
/// a large area that a stream of edits would otherwise re-render each time.
/// `build`, a pre-build running for the source, learns where data changed,
/// so it doesn't write tiles there from its older snapshot.
#[allow(clippy::too_many_arguments)]
async fn update_source(
    config: &AppConfig,
    reader: &PostgisReader,
    source: &crate::config::SourceConfig,
    mbtiles: &Arc<Mutex<MbtilesStore>>,
    outputs: &UpdateOutputs,
    events: &[&UpdateEvent],
    build: Option<&crate::memory::status::BuildStatus>,
    defer_low: Option<u8>,
) -> Result<Vec<crate::events::ChangedArea>> {
    let mut areas: Vec<crate::events::ChangedArea> = Vec::new();

    // Current bounds of every changed feature, one query per layer: a batch
    // of hundreds of rows would otherwise be hundreds of round trips.
    let mut ids_by_layer: HashMap<&str, Vec<i64>> = HashMap::new();
    for event in events {
        if source.find_layer(&event.layer_name).is_some() {
            ids_by_layer
                .entry(event.layer_name.as_str())
                .or_default()
                .push(event.feature_id);
        }
    }
    let mut current: HashMap<&str, HashMap<i64, Bounds>> = HashMap::new();
    for (layer_name, mut ids) in ids_by_layer {
        ids.sort_unstable();
        ids.dedup();
        let layer = source.find_layer(layer_name).unwrap();
        current.insert(layer_name, reader.get_feature_bounds(layer, &ids).await?);
    }

    for event in events {
        let layer = match source.find_layer(&event.layer_name) {
            Some(l) => l,
            None => continue,
        };

        let (min_zoom, max_zoom) = source.layer_zoom_range(layer);
        if let Some(bounds) = current
            .get(event.layer_name.as_str())
            .and_then(|b| b.get(&event.feature_id))
        {
            areas.push(crate::events::ChangedArea::new(bounds, min_zoom, max_zoom));
        }
        if let Some(ref old_bounds) = event.old_bounds {
            areas.push(crate::events::ChangedArea::new(
                old_bounds, min_zoom, max_zoom,
            ));
        }
    }

    if let Some(build) = build {
        build.mark_dirty(&areas.iter().map(area_bounds).collect::<Vec<_>>());
    }
    let (now, deferred) = split_low_zooms(&areas, defer_low);
    let layers: Vec<String> = events
        .iter()
        .map(|e| e.layer_name.clone())
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
    apply_areas(
        config, reader, source, mbtiles, outputs, &now, &areas, layers,
    )
    .await?;
    Ok(deferred)
}

fn area_bounds(a: &crate::events::ChangedArea) -> Bounds {
    let [w, s, e, n] = a.bbox;
    Bounds {
        min_lon: w,
        min_lat: s,
        max_lon: e,
        max_lat: n,
    }
}

/// `areas` split at `defer_low`: the zooms above it, to apply now, and those
/// up to it, to apply later.
fn split_low_zooms(
    areas: &[crate::events::ChangedArea],
    defer_low: Option<u8>,
) -> (
    Vec<crate::events::ChangedArea>,
    Vec<crate::events::ChangedArea>,
) {
    let Some(low) = defer_low else {
        return (areas.to_vec(), Vec::new());
    };
    let mut now = Vec::new();
    let mut later = Vec::new();
    for a in areas {
        if a.min_zoom <= low {
            later.push(crate::events::ChangedArea {
                max_zoom: a.max_zoom.min(low),
                ..*a
            });
        }
        if a.max_zoom > low {
            now.push(crate::events::ChangedArea {
                min_zoom: a.min_zoom.max(low + 1),
                ..*a
            });
        }
    }
    (now, later)
}

/// Bring the tiles of `areas` up to date: re-render them, or for an
/// on-demand source drop them for the next request to render. `bounds` is
/// widened to cover `widen` (every area of the batch, deferred ones too).
/// Reports the update to the publisher, webhooks and SSE.
#[allow(clippy::too_many_arguments)]
async fn apply_areas(
    config: &AppConfig,
    reader: &PostgisReader,
    source: &crate::config::SourceConfig,
    mbtiles: &Arc<Mutex<MbtilesStore>>,
    outputs: &UpdateOutputs,
    areas: &[crate::events::ChangedArea],
    widen: &[crate::events::ChangedArea],
    layers: Vec<String>,
) -> Result<()> {
    let publisher = outputs.publisher.as_ref();
    let event_tx = outputs.event_tx.as_ref();
    let cache = outputs.cache.as_ref();
    let on_demand = source.renders_on_demand();

    let affected: usize;
    let zooms: std::collections::HashSet<u8>;
    if on_demand {
        // On-demand sources work on ranges: a big area at deep zooms is
        // millions of tiles, almost none of them ever rendered.
        let mut ranges: Vec<TileRange> = areas
            .iter()
            .flat_map(|a| tile_ranges_for_bounds(&area_bounds(a), a.min_zoom, a.max_zoom))
            .collect();
        // An edit in place has the same old and new bounds
        ranges.sort_by_key(|r| (r.z, r.x_min, r.x_max, r.y_min, r.y_max));
        ranges.dedup();
        if ranges.is_empty() {
            if !widen.is_empty() && areas.is_empty() {
                // Every change is at deferred zooms: nothing to do yet.
                return Ok(());
            }
            info!("No affected tiles for source '{}'", source.name);
            return Ok(());
        }
        // Dropping the tiles is enough: the server renders them afresh the
        // next time they are requested.
        let deleted = drop_tile_ranges(source, mbtiles, cache, &ranges, widen).await?;
        affected = ranges.iter().map(|r| r.tile_count() as usize).sum();
        zooms = ranges.iter().map(|r| r.z).collect();
        info!(
            "Dropped {} rendered tile(s) for on-demand source '{}'",
            deleted, source.name
        );
    } else {
        let mut all_affected: Vec<TileCoord> = areas
            .iter()
            .flat_map(|a| tiles_for_bounds(&area_bounds(a), a.min_zoom, a.max_zoom))
            .collect();
        all_affected.sort_by_key(|t| (t.z, t.x, t.y));
        all_affected.dedup();
        if all_affected.is_empty() {
            if !widen.is_empty() && areas.is_empty() {
                return Ok(());
            }
            info!("No affected tiles for source '{}'", source.name);
            return Ok(());
        }
        // A watched-file regeneration swapping in a new file while we encode
        // would be overwritten by tiles drawn before it: encode again.
        let mut attempt = 1;
        loop {
            let replacements = mbtiles.lock().await.replacement_count();
            let encoded = regenerate_tiles(config, reader, source, &all_affected).await;
            let expect = (attempt < 3).then_some(replacements);
            if write_tiles(source, mbtiles, cache, &encoded, widen, expect).await? {
                break;
            }
            attempt += 1;
            info!(
                "Source '{}' was regenerated while updating; encoding again",
                source.name
            );
        }
        affected = all_affected.len();
        zooms = all_affected.iter().map(|t| t.z).collect();
    }

    if let Some(publisher) = publisher {
        if config.publish.publish_on_update_enabled() {
            // Fold the WAL into the file, or a copy of it misses this batch
            mbtiles.lock().await.checkpoint()?;
            publisher
                .publish_mbtiles(&source.mbtiles_path, "incremental-update")
                .await?;
        }
    }

    info!(
        "Batch update complete for source '{}' ({} tiles)",
        source.name, affected
    );

    // Emit event for webhooks and SSE
    if let Some(event_tx) = event_tx {
        let _ = event_tx.send(
            crate::events::TileEvent::update_complete(
                source.name.clone(),
                affected,
                &zooms,
                source.max_zoom,
                layers,
            )
            .with_areas(areas.to_vec()),
        );
    }

    Ok(())
}

/// Write re-encoded tiles (deleting those now empty) and widen `bounds`, in
/// one transaction, then clear exactly those tiles from the server's cache.
/// Writes nothing and returns false if the store's contents were replaced
/// since `replacements` (the count the tiles were encoded after).
async fn write_tiles(
    source: &crate::config::SourceConfig,
    mbtiles: &Arc<Mutex<MbtilesStore>>,
    cache: Option<&Arc<TileCache>>,
    encoded: &[(TileCoord, Option<Vec<u8>>)],
    areas: &[crate::events::ChangedArea],
    replacements: Option<u64>,
) -> Result<bool> {
    let written = encoded.iter().filter(|(_, d)| d.is_some()).count();
    let deleted = encoded.len() - written;

    // Write to MBTiles under lock (no .await while holding)
    let store = mbtiles.lock().await;
    if replacements.is_some_and(|r| r != store.replacement_count()) {
        return Ok(false);
    }
    in_transaction(&store, || {
        for (coord, data) in encoded {
            match data {
                None => store.delete_tile(coord.z, coord.x, coord.y)?,
                Some(tile_data) => store.put_tile(coord.z, coord.x, coord.y, tile_data)?,
            }
        }
        // Keep `bounds` covering the data, for TileJSON and the map preview
        store.widen_bounds(areas.iter().map(|a| a.bbox), false)
    })?;
    drop(store);

    // Clear the old versions of exactly these tiles from the server's cache.
    // After the commit, so a request that misses reads the new tile; the
    // cache's generation check drops any read that started before it.
    if let Some(cache) = cache {
        let cleared = cache.invalidate(&source.name, encoded.iter().map(|(c, _)| (c.z, c.x, c.y)));
        if cleared > 0 {
            info!(
                "Cleared {} cached tile(s) for source '{}'",
                cleared, source.name
            );
        }
    }

    metrics()
        .tiles_written
        .with(&[&source.name])
        .add(written as u64);
    metrics()
        .tiles_deleted
        .with(&[&source.name])
        .add(deleted as u64);
    Ok(true)
}

/// Delete an on-demand source's stored tiles in `ranges` and widen (or
/// create) its `bounds`, in one transaction, then clear the ranges from the
/// server's cache (empty tiles included: a new feature may fill one).
/// Returns how many stored tiles were deleted.
async fn drop_tile_ranges(
    source: &crate::config::SourceConfig,
    mbtiles: &Arc<Mutex<MbtilesStore>>,
    cache: Option<&Arc<TileCache>>,
    ranges: &[TileRange],
    areas: &[crate::events::ChangedArea],
) -> Result<usize> {
    let store = mbtiles.lock().await;
    let mut deleted = 0;
    in_transaction(&store, || {
        for range in ranges {
            deleted += store.delete_tile_range(range)?;
        }
        store.widen_bounds(areas.iter().map(|a| a.bbox), true)
    })?;
    drop(store);

    if let Some(cache) = cache {
        cache.invalidate_ranges(&source.name, ranges);
    }
    metrics()
        .tiles_deleted
        .with(&[&source.name])
        .add(deleted as u64);
    Ok(deleted)
}

/// Run `f` in a transaction: committed if it succeeds, rolled back if not.
fn in_transaction(store: &MbtilesStore, f: impl FnOnce() -> Result<()>) -> Result<()> {
    store.begin_transaction()?;
    if let Err(e) = f() {
        let _ = store.rollback_transaction();
        return Err(e);
    }
    store.commit_transaction()
}

/// Re-encode `tiles` from PostGIS, concurrently. Tiles that fail are logged,
/// counted and left out, so they keep their previous contents.
async fn regenerate_tiles(
    config: &AppConfig,
    reader: &PostgisReader,
    source: &crate::config::SourceConfig,
    tiles: &[TileCoord],
) -> Vec<(TileCoord, Option<Vec<u8>>)> {
    info!(
        "Regenerating {} unique tiles for source '{}'",
        tiles.len(),
        source.name
    );

    // Regenerate tiles concurrently (bounded concurrency)
    let worker_count = config.updates.worker_concurrency.unwrap_or(8).max(1);
    let semaphore = Arc::new(tokio::sync::Semaphore::new(worker_count));
    let mut handles = Vec::new();

    for tile_coord in tiles.iter().copied() {
        let sem = semaphore.clone();
        let src = source.clone();
        let rdr = reader.clone();

        let handle = tokio::spawn(async move {
            let _permit = sem.acquire().await.unwrap();
            crate::generator::render_tile(&src, &rdr, &tile_coord).await
        });
        handles.push((tile_coord, handle));
    }

    // Collect the results; failed tiles are logged and left as they were
    let mut encoded: Vec<(TileCoord, Option<Vec<u8>>)> = Vec::new();
    for (coord, handle) in handles {
        match handle.await {
            Ok(Ok(data)) => encoded.push((coord, data)),
            Ok(Err(e)) => {
                metrics().tile_encode_errors.with(&[&source.name]).inc();
                error!("Failed to regenerate tile {:?}: {}", coord, e);
            }
            Err(e) => {
                metrics().tile_encode_errors.with(&[&source.name]).inc();
                error!("Task panicked for tile {:?}: {}", coord, e);
            }
        }
    }

    encoded
}

/// Tiles a change to `layer` within `bounds` can alter: only those at the zooms
/// the layer (and its derived layers) is encoded at.
#[cfg(test)]
fn affected_tiles(
    source: &crate::config::SourceConfig,
    layer: &crate::config::LayerConfig,
    bounds: &Bounds,
) -> Vec<TileCoord> {
    let (min_zoom, max_zoom) = source.layer_zoom_range(layer);
    tiles_for_bounds(bounds, min_zoom, max_zoom)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn low_zooms_split_off_for_later() {
        let area = |min_zoom, max_zoom| crate::events::ChangedArea {
            bbox: [1.0, 2.0, 3.0, 4.0],
            min_zoom,
            max_zoom,
        };
        let zooms = |v: &[crate::events::ChangedArea]| -> Vec<(u8, u8)> {
            v.iter().map(|a| (a.min_zoom, a.max_zoom)).collect()
        };
        let areas = [area(0, 14), area(2, 3), area(6, 10)];
        let (now, later) = split_low_zooms(&areas, Some(4));
        assert_eq!(zooms(&now), [(5, 14), (6, 10)]);
        assert_eq!(zooms(&later), [(0, 4), (2, 3)]);
        assert!(later.iter().all(|a| a.bbox == [1.0, 2.0, 3.0, 4.0]));
        let (now, later) = split_low_zooms(&areas, None);
        assert_eq!(zooms(&now), [(0, 14), (2, 3), (6, 10)]);
        assert!(later.is_empty());
    }

    // --- catch-up regenerations ---

    fn event(layer: &str, id: i64, old: Option<f64>) -> UpdateEvent {
        UpdateEvent {
            layer_name: layer.to_string(),
            feature_id: id,
            old_bounds: old.map(|x| Bounds {
                min_lon: x,
                min_lat: x,
                max_lon: x + 1.0,
                max_lat: x + 1.0,
            }),
        }
    }

    /// A worker's shared state over a database that refuses connections, a
    /// registry with `source`, and a regeneration of it into a scratch MBTiles
    /// holding one tile, `regenerated`, at 5/1/1.
    async fn regeneration_of(
        source: LiveSource,
    ) -> (Arc<WorkerShared>, Arc<Registry>, Arc<LiveSource>, Regen) {
        let config = Arc::new(crate::admin::tests::offline_config());
        let reader = PostgisReader::lazy(&config.database).unwrap();
        let shared = Workers::new(config, reader, UpdateOutputs::default(), None)
            .shared
            .clone();
        let registry = Arc::new(Registry::new());
        let source = Arc::new(source);
        registry.insert(source.clone());
        let scratch = format!("{}.catchup-test", source.config.mbtiles_path);
        let file = MbtilesStore::create(&scratch).unwrap();
        file.put_tile(5, 1, 1, b"regenerated").unwrap();
        drop(file);
        let regen = Regen {
            task: tokio::spawn(async { Ok(()) }),
            scratch,
            source: source.config.clone(),
            version: source.version,
            started: std::time::Instant::now(),
            replacements: source.store.lock().await.replacement_count(),
            replay: Vec::new(),
            seen: Default::default(),
            overflowed: false,
        };
        (shared, registry, source, regen)
    }

    async fn tile(source: &LiveSource) -> Option<Vec<u8>> {
        source.store.lock().await.get_tile(5, 1, 1).unwrap()
    }

    #[tokio::test]
    async fn a_regeneration_is_swapped_in_and_its_updates_applied_again() {
        let source = crate::registry::tests::test_source("rg_swap", "c", &["parks"]);
        let (shared, registry, source, mut regen) = regeneration_of(source).await;
        regen.record(&event("parks", 7, None));
        let scratch = regen.scratch.clone();
        let mut catchup = Catchup {
            regen: Some(regen),
            ..Default::default()
        };
        let mut retry = Vec::new();
        finish_regeneration(
            &shared,
            &registry,
            "rg_swap",
            &mut catchup,
            &mut retry,
            Ok(()),
        )
        .await;
        assert_eq!(tile(&source).await.as_deref(), Some(&b"regenerated"[..]));
        assert_eq!(retry.len(), 1, "the update is applied again");
        assert!(catchup.regen.is_none() && catchup.retry_at.is_none());
        assert!(!std::path::Path::new(&scratch).exists());
    }

    /// A `watch_files` regeneration swapped in while a catch-up regenerated
    /// is newer than what the catch-up read: the catch-up's tiles must not
    /// replace it, and it regenerates again.
    #[tokio::test]
    async fn a_catch_up_never_swaps_over_a_newer_regeneration() {
        let source = crate::registry::tests::test_source("rg_newer", "c", &["parks"]);
        let (shared, registry, source, regen) = regeneration_of(source).await;
        let scratch = regen.scratch.clone();
        // What filewatch swaps in meanwhile
        let other = format!("{}.regen", source.config.mbtiles_path);
        let file = MbtilesStore::create(&other).unwrap();
        file.put_tile(5, 1, 1, b"from the watched file").unwrap();
        drop(file);
        source
            .store
            .lock()
            .await
            .replace_contents_from(&other)
            .unwrap();
        MbtilesStore::remove_files(&other);

        let mut catchup = Catchup {
            regen: Some(regen),
            ..Default::default()
        };
        finish_regeneration(
            &shared,
            &registry,
            "rg_newer",
            &mut catchup,
            &mut Vec::new(),
            Ok(()),
        )
        .await;
        assert_eq!(
            tile(&source).await.as_deref(),
            Some(&b"from the watched file"[..]),
            "the catch-up swapped older tiles over a watched file's regeneration"
        );
        let again = catchup.regen.as_ref().expect("regenerating again");
        assert_ne!(again.scratch, scratch, "each run has a file of its own");
        assert!(!std::path::Path::new(&scratch).exists());
    }

    #[tokio::test]
    async fn the_replay_keeps_each_update_once_and_overflows_past_its_limit() {
        let source = crate::registry::tests::test_source("rg_replay", "c", &["parks"]);
        let mut regen = Regen {
            task: tokio::spawn(async { Ok(()) }),
            scratch: format!("{}.catchup-test", source.config.mbtiles_path),
            source: source.config.clone(),
            version: source.version,
            started: std::time::Instant::now(),
            replacements: 0,
            replay: Vec::new(),
            seen: Default::default(),
            overflowed: false,
        };
        for _ in 0..3 {
            regen.record(&event("parks", 1, None));
        }
        assert_eq!(
            regen.replay.len(),
            1,
            "an edit repeated in place is applied once"
        );
        regen.record(&event("parks", 1, Some(10.0)));
        regen.record(&event("roads", 1, None));
        assert_eq!(regen.replay.len(), 3, "a move and another layer are kept");
        for id in 2..=REPLAY_LIMIT as i64 + 1 {
            regen.record(&event("parks", id, None));
        }
        assert!(regen.overflowed);
        assert!(regen.replay.is_empty() && regen.seen.is_empty(), "freed");
    }

    /// Too many updates to apply again: the older snapshot isn't swapped in
    /// (the served file has them all), and the catch-up is retried.
    #[tokio::test]
    async fn an_overflowed_regeneration_is_not_swapped_in() {
        let source = crate::registry::tests::test_source("rg_over", "c", &["parks"]);
        let (shared, registry, source, mut regen) = regeneration_of(source).await;
        for id in 0..=REPLAY_LIMIT as i64 {
            regen.record(&event("parks", id, None));
        }
        let mut catchup = Catchup {
            regen: Some(regen),
            ..Default::default()
        };
        let mut retry = Vec::new();
        finish_regeneration(
            &shared,
            &registry,
            "rg_over",
            &mut catchup,
            &mut retry,
            Ok(()),
        )
        .await;
        assert_eq!(tile(&source).await, None, "swapped in without its updates");
        assert!(retry.is_empty());
        assert!(catchup.retry_at.is_some());
        assert_eq!(catchup.failures, 1);
    }

    /// A source replaced while it regenerated: nothing is swapped, and no
    /// second catch-up starts (the successor catches up through its own job).
    #[tokio::test]
    async fn a_replaced_source_gets_no_second_catch_up() {
        let source = crate::registry::tests::test_source("rg_replaced", "c", &["parks"]);
        let (shared, registry, old, regen) = regeneration_of(source).await;
        let scratch = regen.scratch.clone();
        let new = Arc::new(crate::registry::tests::test_source(
            "rg_replaced",
            "c",
            &["parks"],
        ));
        registry.insert(new.clone());
        let mut catchup = Catchup {
            regen: Some(regen),
            ..Default::default()
        };
        finish_regeneration(
            &shared,
            &registry,
            "rg_replaced",
            &mut catchup,
            &mut Vec::new(),
            Ok(()),
        )
        .await;
        assert_eq!(tile(&old).await, None);
        assert_eq!(tile(&new).await, None);
        assert!(catchup.regen.is_none() && catchup.redraw.is_none() && catchup.retry_at.is_none());
        assert!(!std::path::Path::new(&scratch).exists());
    }

    /// A regeneration dropped before it ends (its source gone, shutdown)
    /// stops its task and leaves no file behind.
    #[tokio::test]
    async fn dropping_a_regeneration_stops_it_and_removes_its_files() {
        let source = crate::registry::tests::test_source("rg_drop", "c", &["parks"]);
        let (_shared, _registry, _source, mut regen) = regeneration_of(source).await;
        let alive = Arc::new(());
        let held = alive.clone();
        regen.task = tokio::spawn(async move {
            let _held = held;
            std::future::pending::<()>().await;
            Ok(())
        });
        tokio::task::yield_now().await;
        let scratch = regen.scratch.clone();
        std::fs::write(format!("{scratch}-wal"), b"x").unwrap();
        drop(regen);
        for _ in 0..100 {
            if Arc::strong_count(&alive) == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(Arc::strong_count(&alive), 1, "the task still runs");
        assert!(!std::path::Path::new(&scratch).exists());
        assert!(!std::path::Path::new(&format!("{scratch}-wal")).exists());
    }

    // --- next_batch tests ---

    #[tokio::test]
    async fn test_next_batch_errors_when_channel_closes() {
        // A closed channel means the PostgreSQL connection task died. Reporting
        // that as a clean stop ends `start_listener`, which in `serve` ends the
        // process and takes the HTTP tile server down with it.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        drop(tx);

        let result = next_batch(&mut rx, 10).await;
        assert!(
            result.is_err(),
            "a closed channel must not look like a clean stop"
        );
    }

    #[tokio::test]
    async fn test_next_batch_collects_within_debounce_window() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        tx.send("a".to_string()).unwrap();
        tx.send("b".to_string()).unwrap();
        tx.send("c".to_string()).unwrap();

        let batch = next_batch(&mut rx, 50).await.unwrap();
        assert_eq!(batch, vec!["a", "b", "c"]);
    }

    #[tokio::test]
    async fn test_next_batch_returns_pending_items_when_channel_closes_mid_window() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        tx.send("only".to_string()).unwrap();
        drop(tx);

        // What arrived before the closure is still processed...
        let batch = next_batch(&mut rx, 50).await.unwrap();
        assert_eq!(batch, vec!["only"]);
        // ...and the closure surfaces on the next call
        assert!(next_batch(&mut rx, 50).await.is_err());
    }

    // --- per-layer zoom range ---

    fn zoom_source() -> crate::config::SourceConfig {
        let cfg: crate::config::SourceConfig = toml_source(
            r#"
            name = "s"
            mbtiles_path = "/tmp/s.mbtiles"
            min_zoom = 0
            max_zoom = 14

            [[layers]]
            name = "everywhere"
            table = "a"

            [[layers]]
            name = "detail"
            table = "b"
            min_zoom = 10
            generate_label_points = true
            "#,
        );
        cfg.validate_layer_zooms().unwrap();
        cfg
    }

    fn toml_source(src: &str) -> crate::config::SourceConfig {
        config::Config::builder()
            .add_source(config::File::from_str(src, config::FileFormat::Toml))
            .build()
            .unwrap()
            .try_deserialize()
            .unwrap()
    }

    fn small_bounds() -> Bounds {
        Bounds {
            min_lon: 10.0,
            min_lat: 50.0,
            max_lon: 10.001,
            max_lat: 50.001,
        }
    }

    #[test]
    fn test_affected_tiles_stay_within_layer_zoom_range() {
        let source = zoom_source();
        let detail = source.find_layer("detail").unwrap();

        let tiles = affected_tiles(&source, detail, &small_bounds());
        let zooms: std::collections::BTreeSet<u8> = tiles.iter().map(|t| t.z).collect();
        assert_eq!(zooms, (10..=14).collect());
    }

    #[test]
    fn test_affected_tiles_without_layer_range_cover_source_range() {
        let source = zoom_source();
        let everywhere = source.find_layer("everywhere").unwrap();

        let tiles = affected_tiles(&source, everywhere, &small_bounds());
        let zooms: std::collections::BTreeSet<u8> = tiles.iter().map(|t| t.z).collect();
        assert_eq!(zooms, (0..=14).collect());
    }

    #[test]
    fn test_regenerated_tiles_only_encode_layers_in_range() {
        // regenerate_single_tile queries and encodes exactly `tile_layers_at_zoom(z)`,
        // so a tile below a layer's min_zoom never gains it or its derived layers.
        let source = zoom_source();
        let names = |z: u8| -> Vec<String> {
            source
                .tile_layers_at_zoom(z)
                .into_iter()
                .map(|tl| tl.name)
                .collect()
        };
        assert_eq!(names(9), vec!["everywhere"]);
        assert_eq!(names(10), vec!["everywhere", "detail", "detail_labels"]);
        assert_eq!(names(14), vec!["everywhere", "detail", "detail_labels"]);
    }

    // --- parse_notification tests ---

    #[test]
    fn test_parse_notification_json_minimal() {
        let payload = r#"{"layer": "buildings", "id": 42}"#;
        let event = parse_notification(payload).unwrap();
        assert_eq!(event.layer_name, "buildings");
        assert_eq!(event.feature_id, 42);
        assert!(event.old_bounds.is_none());
    }

    #[test]
    fn test_parse_notification_json_with_old_bounds() {
        let payload = r#"{"layer": "roads", "id": 7, "old_bounds": {"min_lon": -0.5, "min_lat": 51.0, "max_lon": 0.5, "max_lat": 52.0}}"#;
        let event = parse_notification(payload).unwrap();
        assert_eq!(event.layer_name, "roads");
        assert_eq!(event.feature_id, 7);
        let bounds = event.old_bounds.unwrap();
        assert!((bounds.min_lon - (-0.5)).abs() < 1e-6);
        assert!((bounds.min_lat - 51.0).abs() < 1e-6);
        assert!((bounds.max_lon - 0.5).abs() < 1e-6);
        assert!((bounds.max_lat - 52.0).abs() < 1e-6);
    }

    #[test]
    fn test_parse_notification_simple_format() {
        let payload = "water:123";
        let event = parse_notification(payload).unwrap();
        assert_eq!(event.layer_name, "water");
        assert_eq!(event.feature_id, 123);
        assert!(event.old_bounds.is_none());
    }

    #[test]
    fn test_parse_notification_simple_negative_id() {
        let event = parse_notification("layer:-1").unwrap();
        assert_eq!(event.feature_id, -1);
    }

    #[test]
    fn test_parse_notification_invalid_format() {
        let result = parse_notification("no_colon_here");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_notification_invalid_id() {
        let result = parse_notification("layer:not_a_number");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_notification_json_missing_layer() {
        let payload = r#"{"id": 42}"#;
        let result = parse_notification(payload);
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_notification_json_missing_id() {
        let payload = r#"{"layer": "test"}"#;
        let result = parse_notification(payload);
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_notification_empty_string() {
        let result = parse_notification("");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_notification_json_large_id() {
        let payload = r#"{"layer": "test", "id": 9999999999}"#;
        let event = parse_notification(payload).unwrap();
        assert_eq!(event.feature_id, 9999999999);
    }

    #[test]
    fn test_parse_notification_json_old_bounds_partial() {
        // A partial or null box (old geometry was NULL) is no old location,
        // not a box at 0,0.
        for payload in [
            r#"{"layer": "test", "id": 1, "old_bounds": {"min_lon": 5.0}}"#,
            r#"{"layer": "test", "id": 1, "old_bounds": {"min_lon": null, "min_lat": null, "max_lon": null, "max_lat": null}}"#,
            r#"{"layer": "test", "id": 1, "old_bounds": {"min_lon": 5, "min_lat": 0, "max_lon": 1, "max_lat": 1}}"#,
        ] {
            assert!(
                parse_notification(payload).unwrap().old_bounds.is_none(),
                "{payload}"
            );
        }
    }
}
