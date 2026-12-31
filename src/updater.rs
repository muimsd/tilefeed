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
use crate::status::{Generated, Pending};
use crate::storage::StoragePublisher;
use crate::tiles::{
    tile_ranges_for_bounds, tiles_for_bounds, tiles_for_buffered_bounds, TileCoord, TileRange,
};

#[derive(Debug)]
struct UpdateEvent {
    layer_name: String,
    /// The changed row's id as text: a JSON number's digits, or a string
    /// (a uuid, text, …), as the trigger sends it. `None` for a row whose
    /// id is NULL: it can't be looked up, but its old place (`old_bounds`)
    /// is still redrawn.
    feature_id: Option<String>,
    old_bounds: Option<Bounds>,
    /// Counts the notification in its source's `pending_updates` until it
    /// is drawn or let go (see [`crate::status`]).
    pending: Pending,
}

impl UpdateEvent {
    /// This event for a source it is routed to, counted there as `pending`.
    fn counted(&self, pending: Pending) -> Self {
        Self {
            layer_name: self.layer_name.clone(),
            feature_id: self.feature_id.clone(),
            old_bounds: self.old_bounds,
            pending,
        }
    }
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

/// [`start_listener`], until `stop` turns true: then the listener stops
/// listening, sends each source what its connection had already received,
/// and each source applies everything it was sent (its queue, a failed
/// batch's retry, the low-zoom changes it holds back) at once; this returns
/// when they are written. The caller bounds how long that may take.
pub async fn start_listener_until(
    config: Arc<AppConfig>,
    registry: Arc<Registry>,
    outputs: UpdateOutputs,
    stop: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<()> {
    start_listener_with(config, registry, outputs, stop, ListenTiming::default()).await
}

/// [`start_listener`] with its connection's timing changed, for tests.
#[cfg(test)]
pub(crate) async fn start_listener_timed(
    config: Arc<AppConfig>,
    registry: Arc<Registry>,
    outputs: UpdateOutputs,
    timing: ListenTiming,
) -> Result<()> {
    start_listener_with(config, registry, outputs, None, timing).await
}

async fn start_listener_with(
    config: Arc<AppConfig>,
    registry: Arc<Registry>,
    outputs: UpdateOutputs,
    stop: Option<tokio::sync::watch::Receiver<bool>>,
    timing: ListenTiming,
) -> Result<()> {
    let listen_db = match &config.updates.listen_database {
        Some(db) => db
            .resolve(&config.database)
            .context("[updates] listen_database")?,
        None => config.database.clone(),
    };
    // The workers stop after the listener: once it has sent them every
    // notification its connection received, so none is left in between.
    let (workers_stop, workers_stopped) = tokio::sync::watch::channel(false);
    // Config sources on `[database]` update through this pool; the others
    // through their own.
    let workers = Workers::new(
        config.clone(),
        PostgisReader::lazy(&config.database)?,
        outputs,
        stop.as_ref().map(|_| workers_stopped),
    );
    let mut stop = stop;
    let result = listen(&listen_db, &registry, &workers, timing, &mut stop).await;
    let _ = workers_stop.send(true);
    workers.finish().await;
    result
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

/// How long the LISTEN connection may take to connect (TCP, TLS, startup and
/// authentication) before the attempt fails and is retried with backoff.
pub(crate) const LISTEN_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// A LISTEN connection that stayed up this long starts the reconnect backoff
/// over: its loss is retried after 2 s again, not after the delay the losses
/// before it had grown to.
const LISTEN_STABLE: Duration = Duration::from_secs(60);

/// [`LISTEN_CONNECT_TIMEOUT`] and [`LISTEN_STABLE`] (shorter in tests).
#[derive(Clone, Copy, Debug)]
pub(crate) struct ListenTiming {
    pub connect_timeout: Duration,
    pub stable: Duration,
}

impl Default for ListenTiming {
    fn default() -> Self {
        Self {
            connect_timeout: LISTEN_CONNECT_TIMEOUT,
            stable: LISTEN_STABLE,
        }
    }
}

/// Listen until `stop` turns true (never without one), reconnecting.
async fn listen(
    listen_db: &crate::config::DatabaseConfig,
    registry: &Arc<Registry>,
    workers: &Workers,
    timing: ListenTiming,
    stop: &mut Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<()> {
    let mut retry_count: u32 = 0;
    let max_retry_delay_secs: u64 = 60;

    loop {
        // After a lost connection (or a first attempt that failed), whatever
        // was written meanwhile was announced to nobody: PostgreSQL doesn't
        // keep notifications for a listener that isn't connected.
        let catch_up = retry_count > 0;
        let mut connected_at = None;
        // The listener only stops when the connection is gone. A real shutdown
        // aborts this task instead, so neither outcome here means "we are done":
        // returning would end the process, taking the HTTP tile server with it.
        let reason = match run_listener(
            listen_db,
            registry,
            workers,
            catch_up,
            timing.connect_timeout,
            &mut connected_at,
            stop,
        )
        .await
        {
            Ok(()) => "listener stopped without an error".to_string(),
            Err(e) => format!("{:#}", e),
        };
        registry.listener.set_connected(false);
        if is_stopped(stop) {
            return Ok(());
        }

        // Up for a while: this loss starts the backoff over (and still
        // catches up, as `retry_count` is 1 again).
        if connected_at.is_some_and(|at: Instant| at.elapsed() >= timing.stable) {
            retry_count = 0;
        }
        retry_count += 1;
        metrics().listener_reconnects.get().inc();
        let delay_secs = (2u64.pow(retry_count.min(6))).min(max_retry_delay_secs);
        error!(
            "Listener connection lost: {}. Reconnecting in {}s (attempt {})...",
            reason, delay_secs, retry_count
        );
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(delay_secs)) => {}
            _ = stopped(stop) => return Ok(()),
        }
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

/// The LISTEN connection: its client, the task pumping its messages (stops
/// when dropped) and the notifications it receives. Set up as the pools'
/// connections are ([`crate::postgis::set_up_session`]). A connect that gets
/// no answer within `connect_timeout` fails ([`connect_within`]).
pub(crate) async fn connect_listener(
    listen_db: &crate::config::DatabaseConfig,
    connect_timeout: Duration,
) -> Result<(
    tokio_postgres::Client,
    AbortOnDrop,
    tokio::sync::mpsc::UnboundedReceiver<tokio_postgres::Notification>,
)> {
    let tls = crate::pgtls::make_tls_connector(listen_db)?;
    let (client, mut connection) =
        connect_within(connect_timeout, listen_db.pg_config().connect(tls))
            .await
            .with_context(|| {
                format!(
                    "Failed to connect for LISTEN/NOTIFY (sslmode={})",
                    listen_db.sslmode.as_str()
                )
            })?;

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<tokio_postgres::Notification>();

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
    let pump = AbortOnDrop(pump);
    if let Some(setup) = listen_db.session_setup() {
        crate::postgis::set_up_session(&client, setup)
            .await
            .context("Failed to set up the LISTEN/NOTIFY connection")?;
    }
    Ok((client, pump, rx))
}

/// LISTEN on every source's channel and dispatch notifications until the
/// connection is lost, or `stop` turns true: then what the connection had
/// received is dispatched too, and this returns. With `catch_up`, once LISTEN
/// is in place every source is brought up to date, for the notifications
/// missed while no connection listened. `connected_at` is set once LISTEN is
/// in place.
async fn run_listener(
    listen_db: &crate::config::DatabaseConfig,
    registry: &Arc<Registry>,
    workers: &Workers,
    catch_up: bool,
    connect_timeout: Duration,
    connected_at: &mut Option<Instant>,
    stop: &mut Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<()> {
    let (client, _pump, mut rx) = tokio::select! {
        connected = connect_listener(listen_db, connect_timeout) => connected?,
        _ = stopped(stop) => return Ok(()),
    };

    let mut changes = registry.subscribe();
    let mut listening = BTreeSet::new();
    // Shutting down meanwhile: what the connection received is applied, and
    // this returns (a LISTEN or a first-LISTEN drop that hangs mustn't keep
    // the workers from being told to stop).
    macro_rules! or_stop {
        ($step:expr) => {
            tokio::select! {
                result = $step => result,
                _ = stopped(stop) => {
                    while let Ok(notification) = rx.try_recv() {
                        workers.dispatch(registry, &notification);
                    }
                    return Ok(());
                }
            }
        };
    }
    or_stop!(sync_channels(&client, registry, &mut listening))?;
    registry.listener.set_connected(true);
    *connected_at = Some(Instant::now());
    let none = BTreeSet::new();
    or_stop!(workers.hear(registry, &listening, &none));
    if catch_up {
        // In this order: with LISTEN in place first, a change committed from
        // here on is announced, and its notification reaches the source's
        // worker after the catch-up request, so it is applied on top of the
        // catch-up, never under it. Sources added or removed while nothing
        // listened are in the registry as it is now.
        workers.prune(registry);
        workers.catch_up(registry, &listening);
    } else {
        workers.catch_up_unfinished(registry, &listening);
    }

    loop {
        tokio::select! {
            notification = rx.recv() => {
                let notification = notification.context("PostgreSQL notification channel closed")?;
                workers.dispatch(registry, &notification);
            }
            // Shutting down: nothing more is read from the connection, but
            // what it already received is applied with the rest.
            _ = stopped(stop) => {
                while let Ok(notification) = rx.try_recv() {
                    workers.dispatch(registry, &notification);
                }
                return Ok(());
            }
            changed = changes.changed() => {
                if changed.is_err() {
                    return Ok(());
                }
                let already = listening.clone();
                or_stop!(sync_channels(&client, registry, &mut listening))?;
                workers.prune(registry);
                or_stop!(workers.hear(registry, &listening, &already));
            }
        }
    }
}

/// `connect`, failed once `limit` has passed: a server that never answers
/// (a dropped SYN, a stalled proxy) would otherwise hold the first attempt
/// until the OS gives up, with nothing listening and nothing caught up.
async fn connect_within<T, E>(
    limit: Duration,
    connect: impl std::future::Future<Output = std::result::Result<T, E>>,
) -> Result<T>
where
    E: std::error::Error + Send + Sync + 'static,
{
    match tokio::time::timeout(limit, connect).await {
        Ok(result) => Ok(result?),
        Err(_) => anyhow::bail!("timed out after {}s", limit.as_secs_f64()),
    }
}

pub(crate) struct AbortOnDrop(tokio::task::JoinHandle<()>);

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
    /// The on-demand sources (name, version) told their channel is LISTENed
    /// on ([`Job::Heard`]).
    heard: std::sync::Mutex<BTreeSet<(String, u64)>>,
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
    /// See [`WIDENINGS`].
    widenings: tokio::sync::Semaphore,
}

/// What a source's worker is asked to do.
enum Job {
    Update(UpdateEvent),
    /// The listener reconnected: changes made while it was down were never
    /// announced, so bring the whole source up to date.
    CatchUp,
    /// The listener LISTENs on the on-demand source's channel now, and
    /// dropped the tiles rendered before ([`drop_unheard`], [`hear`]).
    Heard(Told),
    /// A sync notification on the source's channel: reached once everything
    /// before it is applied ([`reach_syncs`]).
    Sync(SyncJob),
}

/// A sync heard for a source: its token, and the tiles the source had then.
struct SyncJob {
    token: String,
    /// A source whose tiles were replaced meanwhile (a PUT of another file)
    /// can't say the new ones hold what came before the sync.
    store: Arc<Mutex<MbtilesStore>>,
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
                widenings: tokio::sync::Semaphore::new(WIDENINGS),
            }),
            queues: Default::default(),
            heard: Default::default(),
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
        match parse_sync(payload) {
            Some(Ok(token)) => {
                metrics().notifications.with(&["sync"]).inc();
                for source in registry.on_channel(notification.channel()) {
                    let sync = SyncJob {
                        token: token.clone(),
                        store: source.store.clone(),
                    };
                    self.send(registry, source.name(), Job::Sync(sync));
                }
                return;
            }
            Some(Err(e)) => {
                metrics().notifications.with(&["invalid_payload"]).inc();
                warn!("Invalid sync notification '{}': {}", payload, e);
                return;
            }
            None => {}
        }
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
            let event = event.counted(source.status.heard());
            self.send(registry, source.name(), Job::Update(event));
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

    /// At the first connection: catch up the sources on a channel in
    /// `listening` that a stopped process left catching up
    /// ([`pending_marker`]).
    fn catch_up_unfinished(&self, registry: &Arc<Registry>, listening: &BTreeSet<String>) {
        for source in registry.list() {
            if source.origin == Origin::Config
                && listening.contains(&source.channel)
                && std::path::Path::new(&pending_marker(&source.config)).exists()
            {
                info!(
                    "Source '{}': an earlier run stopped before catching it up after a lost \
                     connection; catching up now",
                    source.name()
                );
                self.send(registry, source.name(), Job::CatchUp);
            }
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
        self.heard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(name, version)| registry.get(name).is_some_and(|s| s.version == *version));
    }

    /// Drop the tiles each on-demand source on a channel in `listening`
    /// rendered before it was LISTENed on ([`drop_unheard`]), once per
    /// definition, and tell its worker ([`hear`]).
    /// A definition on a channel in `already` (LISTENed on before this
    /// sync, on this connection) was heard from its start: nothing to drop,
    /// it only stops listing its renders.
    async fn hear(
        &self,
        registry: &Arc<Registry>,
        listening: &BTreeSet<String>,
        already: &BTreeSet<String>,
    ) {
        for source in registry.list() {
            if !source.config.renders_on_demand() || !listening.contains(&source.channel) {
                continue;
            }
            let new = self
                .heard
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert((source.name().to_string(), source.version));
            if new && already.contains(&source.channel) {
                source.store.lock().await.heard();
            } else if new {
                let heard = drop_unheard(&self.shared, &source).await;
                let told = Told {
                    version: source.version,
                    store: source.store.clone(),
                    heard,
                };
                self.send(registry, source.name(), Job::Heard(told));
            }
        }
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
    /// The notifications whose changes these are, pending until they are
    /// applied (or given up on).
    pending: Pending,
}

impl LowZooms {
    /// Hold back `areas`, the low-zoom changes of the notifications that
    /// `pending` counts (from the batch `layers`).
    fn add(
        &mut self,
        areas: Vec<crate::events::ChangedArea>,
        layers: &[UpdateEvent],
        wait: Duration,
        pending: Pending,
    ) {
        if areas.is_empty() {
            return;
        }
        self.pending.absorb(pending);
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
        Ok(tiles) => {
            metrics().low_zoom_flushes.with(&[name]).inc();
            if let Some(tiles) = tiles {
                source.status.updated(tiles);
            }
            // Their notifications stop counting now.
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
                source.store.lock().await.note_missed();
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
    /// its scratch file, before the swap (the worker waits there, holding
    /// the source's updates).
    /// Holds source `source`'s next on-demand render between its query and
    /// storing its tile.
    pub(crate) fn hold_next_render_store(source: &str) -> Arc<Gate> {
        hold_next_flush(&format!("render-store:{source}"))
    }

    pub(crate) async fn at_render_store(source: &str) {
        at_flush(&format!("render-store:{source}")).await
    }

    pub(crate) fn hold_next_regeneration(source: &str) -> Arc<Gate> {
        hold_next_flush(&format!("regenerate:{source}"))
    }

    pub(crate) async fn at_regeneration(source: &str) {
        at_flush(&format!("regenerate:{source}")).await
    }

    /// Makes a source's next catch-up generation write an empty MBTiles
    /// instead of reading the database, as if it had succeeded.
    pub(crate) fn fake_next_generation(source: &str) {
        faked().lock().unwrap().insert(source.to_string());
    }

    pub(crate) fn take_fake_generation(source: &str) -> bool {
        faked().lock().unwrap().remove(source)
    }

    fn faked() -> &'static Mutex<std::collections::HashSet<String>> {
        static FAKED: std::sync::OnceLock<Mutex<std::collections::HashSet<String>>> =
            std::sync::OnceLock::new();
        FAKED.get_or_init(Default::default)
    }

    /// Holds a source's next catch-up generation before it starts (the
    /// worker waits in its regeneration, taking notifications).
    pub(crate) fn hold_next_generation_start(source: &str) -> Arc<Gate> {
        hold_next_flush(&format!("generation:{source}"))
    }

    pub(crate) async fn at_generation_start(source: &str) {
        at_flush(&format!("generation:{source}")).await
    }

    /// Holds a source's next redraw page once it is rendered, before it is
    /// written.
    pub(crate) fn hold_next_redraw_write(source: &str) -> Arc<Gate> {
        hold_next_flush(&format!("redraw:{source}"))
    }

    pub(crate) async fn at_redraw_write(source: &str) {
        at_flush(&format!("redraw:{source}")).await
    }
}

/// Apply one source's notifications, batch by batch, until it is removed.
async fn source_worker(
    shared: Arc<WorkerShared>,
    registry: Arc<Registry>,
    name: String,
    rx: tokio::sync::mpsc::UnboundedReceiver<Job>,
) {
    source_worker_with(shared, registry, name, rx, Catchup::default()).await
}

/// [`source_worker`], starting from `catchup`.
async fn source_worker_with(
    shared: Arc<WorkerShared>,
    registry: Arc<Registry>,
    name: String,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<Job>,
    mut catchup: Catchup,
) {
    let debounce_ms = shared.config.updates.debounce_ms.unwrap_or(200);
    let low_wait = shared.config.updates.low_zoom_debounce();
    let mut retry: Vec<UpdateEvent> = Vec::new();
    let mut failures = 0;
    let mut low = LowZooms::default();
    let mut stop = shared.stop.clone();
    // Syncs heard, waiting for what came before them.
    let mut syncs: Vec<SyncJob> = Vec::new();
    loop {
        // Shutting down: what is held back is applied now, not lost, and so
        // is what was sent before the stop (the listener sent everything its
        // connection received first). A catch-up still owed keeps its marker
        // for the next start.
        if is_stopped(&stop) {
            while let Ok(job) = rx.try_recv() {
                match job {
                    Job::Update(event) => retry.push(event),
                    // Owed, not run now: the next start catches up.
                    Job::CatchUp => {
                        if let Some(source) = registry.get(&name) {
                            mark_pending(&source, &mut catchup);
                        }
                    }
                    Job::Heard(_) | Job::Sync(_) => {}
                }
            }
            apply_before_shutdown(
                &shared,
                &registry,
                &name,
                &mut retry,
                &mut catchup,
                &mut low,
            )
            .await;
            if low.due.is_some() {
                info!("Source '{name}': applying held-back low-zoom changes before shutting down");
                flush_low_zooms(&shared, &registry, &name, &mut low).await;
            }
            return;
        }
        settle(&shared, &registry, &name, &mut catchup).await;
        if let Some(source) = registry.get(&name) {
            source.status.set_catching_up(catchup.owes());
        }
        if !syncs.is_empty() {
            reach_syncs(
                &shared, &registry, &name, &mut syncs, &retry, &catchup, &mut low,
            )
            .await;
        }
        let mut held = false;
        let jobs = if retry.is_empty() && catchup.backlog.is_empty() {
            // Wait for a notification, for the low zooms to come due, or for
            // the next step of a catch-up.
            let first = tokio::select! {
                job = rx.recv() => job,
                _ = sleep_until(low.due) => {
                    flush_low_zooms(&shared, &registry, &name, &mut low).await;
                    continue;
                }
                step = catchup.next(&shared.regenerations) => {
                    match step {
                        // Its turn: regenerate here, holding the updates
                        // that arrive meanwhile (they land in the backlog).
                        Step::Regenerate(turn) => {
                            regenerate(
                                &shared, &registry, &name, &mut catchup, &mut rx, &mut stop, turn,
                                &mut syncs,
                            )
                            .await
                        }
                        step => catch_up_step(&shared, &registry, &name, &mut catchup, step).await,
                    }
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
        if events.is_empty() && !catchup.backlog.is_empty() {
            events = catchup.backlog_chunk();
            held = true;
        }
        let mut catch_up = false;
        let mut heard = None;
        for job in jobs {
            match job {
                Job::Update(event) => events.push(event),
                Job::CatchUp => catch_up = true,
                // Two in one batch (a definition replaced in between):
                // neither's catch-up or event may be lost.
                Job::Heard(told) => heard = Some(Told::then(heard, told)),
                Job::Sync(sync) => syncs.push(sync),
            }
        }
        if let Some(told) = heard {
            hear(&shared, &registry, &name, told, &mut catchup).await;
        }
        if catch_up {
            start_catch_up(&shared, &registry, &name, &mut catchup, true).await;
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
            Ok(applied) => {
                failures = 0;
                if let Some(tiles) = applied.tiles {
                    source.status.updated(tiles);
                }
                // Pending until their low zooms are flushed; the rest stop
                // counting as the batch goes.
                let mut deferred = Pending::default();
                for &i in &applied.deferred_events {
                    deferred.absorb(std::mem::take(&mut events[i].pending));
                }
                low.add(applied.deferred, &events, low_wait, deferred);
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
                    if held {
                        // Back where the catch-up keeps what it still owes.
                        for event in events.into_iter().rev() {
                            catchup.backlog.push_front(event);
                        }
                    } else {
                        retry = events;
                    }
                    tokio::time::sleep(wait).await;
                } else if held {
                    // Changes the regenerated file doesn't have: a catch-up
                    // reads them from the database instead, and they wait
                    // for it.
                    failures = 0;
                    for event in &mut events {
                        catchup.owed.absorb(std::mem::take(&mut event.pending));
                    }
                    error!(
                        "Failed to apply {} update(s) held while source '{}' regenerated; \
                         catching it up again for them: {:#}",
                        events.len(),
                        name,
                        e
                    );
                    start_catch_up(&shared, &registry, &name, &mut catchup, false).await;
                } else {
                    failures = 0;
                    error!(
                        "Failed to update source '{}', giving up on {} change(s): {:#}",
                        name,
                        events.len(),
                        e
                    );
                    source.store.lock().await.note_missed();
                }
            }
        }
    }
}

/// Reach the waiting `syncs` once nothing heard before them still waits:
/// no failed batch to retry, no catch-up owed, no low-zoom changes held
/// back. Low-zoom changes held for their flush are applied now rather than
/// at their due time (unless their flush failed: then the sync waits for
/// its retry). Each is recorded in the source's status, `complete` unless
/// its tiles may lack a change ([`MbtilesStore::note_missed`]) or aren't
/// those it had when the sync was heard.
async fn reach_syncs(
    shared: &WorkerShared,
    registry: &Registry,
    name: &str,
    syncs: &mut Vec<SyncJob>,
    retry: &[UpdateEvent],
    catchup: &Catchup,
    low: &mut LowZooms,
) {
    if !retry.is_empty() || catchup.owes() {
        return;
    }
    if low.due.is_some() && low.failures == 0 {
        flush_low_zooms(shared, registry, name, low).await;
    }
    if low.due.is_some() {
        return;
    }
    let Some(source) = registry.get(name) else {
        syncs.clear();
        return;
    };
    let missed = source.store.lock().await.missed();
    for sync in syncs.drain(..) {
        let complete = !missed && Arc::ptr_eq(&sync.store, &source.store);
        info!(
            "Source '{name}': reached sync '{}' (complete: {complete})",
            sync.token
        );
        source.status.synced(&sync.token, complete);
    }
}

/// Shutting down: apply what a regeneration held (and a failed batch's
/// retry) to the served file as far as the shutdown's grace allows, a chunk
/// at a time, so a shutdown during a catch-up loses none of it. A shutdown
/// never settles a catch-up: one still owed when it began keeps its
/// [`pending_marker`], which makes the next start redo it.
async fn apply_before_shutdown(
    shared: &WorkerShared,
    registry: &Registry,
    name: &str,
    retry: &mut Vec<UpdateEvent>,
    catchup: &mut Catchup,
    low: &mut LowZooms,
) {
    catchup.backlog.extend(retry.drain(..));
    if catchup.backlog.is_empty() {
        return;
    }
    info!(
        "Source '{}': applying {} held update(s) before shutting down",
        name,
        catchup.backlog.len()
    );
    let wait = shared.config.updates.low_zoom_debounce();
    while !catchup.backlog.is_empty() {
        let Some(source) = registry.get(name) else {
            return;
        };
        let mut events = catchup.backlog_chunk();
        match apply_batch(shared, &source, &events).await {
            Ok(applied) => {
                if let Some(tiles) = applied.tiles {
                    source.status.updated(tiles);
                }
                let mut deferred = Pending::default();
                for &i in &applied.deferred_events {
                    deferred.absorb(std::mem::take(&mut events[i].pending));
                }
                low.add(applied.deferred, &events, wait, deferred);
            }
            Err(e) => {
                error!(
                    "Source '{}': applying held updates before shutting down failed, {} left \
                     for the next start's catch-up: {:#}",
                    name,
                    events.len() + catchup.backlog.len(),
                    e
                );
                // Still owed (the marker stays).
                for event in events.into_iter().rev() {
                    catchup.backlog.push_front(event);
                }
                return;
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
    /// into a scratch file, serving the current file meanwhile, and swap
    /// the result in through the open store.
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

/// Distinct updates a regenerating source holds for after its swap. Past
/// it they are let go and the source regenerates once more after the swap
/// (a regeneration that starts later reads them from the database), with
/// twice the room, up to [`HELD_LIMIT_MAX`].
const HELD_LIMIT: usize = 10_000;

/// The most a regenerating source holds, however often it overflowed.
const HELD_LIMIT_MAX: usize = 16 * HELD_LIMIT;

/// How often a regeneration holding a source's updates says so.
const HELD_REPORT: Duration = Duration::from_secs(30);

/// Extent queries (widening on-demand sources' `bounds` after a drop) run
/// at once over every source.
const WIDENINGS: usize = 2;

/// The scratch file a catch-up regeneration of `source` writes: one per
/// source, so a memory build killed in it leaves its crash journal where
/// the next attempt finds it (and steps down), and startup removes what it
/// left ([`crate::filewatch::remove_stale_scratch`]).
pub(crate) fn catchup_scratch(source: &crate::config::SourceConfig) -> String {
    format!("{}.catchup", source.mbtiles_path)
}

/// How soon a catch-up tries again when another process holds its scratch.
const SCRATCH_BUSY_RETRY: Duration = Duration::from_secs(30);

/// Held updates applied in one batch after a regeneration.
const BACKLOG_CHUNK: usize = 1_000;

/// The file beside a config source's MBTiles that says it is catching up
/// after a reconnect: written when the catch-up is asked for, removed once
/// nothing of it is left (held updates included). One left by a process
/// that stopped or was killed meanwhile makes the next start catch the
/// source up as soon as it LISTENs (`serve --skip-generate` and `watch`
/// don't generate at startup), unless a startup generation brought it up
/// to date first ([`clear_pending_catchup`]).
pub(crate) fn pending_marker(source: &crate::config::SourceConfig) -> String {
    format!("{}.pending-catchup", source.mbtiles_path)
}

/// Remove `source`'s [`pending_marker`]: it is up to date.
pub(crate) fn clear_pending_catchup(source: &crate::config::SourceConfig) {
    let _ = std::fs::remove_file(pending_marker(source));
}

/// Write the [`pending_marker`] of a config source starting a catch-up
/// (admin sources aren't kept across restarts).
fn mark_pending(source: &LiveSource, catchup: &mut Catchup) {
    if source.origin != Origin::Config || catchup.marked {
        return;
    }
    let path = pending_marker(&source.config);
    match std::fs::write(&path, b"") {
        Ok(()) => catchup.marked = true,
        Err(e) => warn!(
            "Source '{}': couldn't write {} (a restart before the catch-up ends won't redo it): {}",
            source.name(),
            path,
            e
        ),
    }
}

/// Once the source owes no catch-up ([`Catchup::owes`]): tell what it did
/// (count it, publish the file with every held update in it, send the
/// event), and remove its [`pending_marker`].
async fn settle(shared: &WorkerShared, registry: &Registry, name: &str, catchup: &mut Catchup) {
    if catchup.owes() {
        return;
    }
    if catchup.done.is_some() || catchup.marked {
        let source = registry.get(name);
        if let (Some(done), Some(source)) = (catchup.done.take(), &source) {
            caught_up(shared, source, done.kind, done.tiles, done.started).await;
        }
        if std::mem::take(&mut catchup.marked) {
            if let Some(source) = &source {
                clear_pending_catchup(&source.config);
            }
        }
    }
    // What it let go is in the source now.
    catchup.owed = Pending::default();
}

/// A source's catch-up after the listener reconnected. It runs in the
/// source's worker, which is the only writer of incremental updates to the
/// source, so an update is never overwritten by a catch-up that read the
/// database before it:
/// - a drop deletes tiles, which nothing stale can fill again (renders that
///   started before it aren't stored: it counts in `commit_count`);
/// - a redraw renders and writes each page between update batches, and an
///   update that commits while a page renders is applied after it;
/// - a regeneration runs in the worker itself ([`regenerate`]): the updates
///   that arrive meanwhile are held, deduplicated, and applied over the
///   regenerated tiles once they are swapped in. Waiting for the
///   regeneration slot (one at a time over every source) holds nothing.
#[derive(Default)]
struct Catchup {
    /// Wants the regeneration slot. It is asked for only while the worker
    /// waits for work ([`Catchup::next`]), and the request is dropped (with
    /// a permit it was given) when other work comes first, so a worker busy
    /// with a batch never sits on the one slot every source shares.
    wants_turn: bool,
    redraw: Option<Redraw>,
    /// A failed catch-up is started again then.
    retry_at: Option<Instant>,
    /// Failed regenerations since the last reconnect asked for one.
    failures: u32,
    /// Regenerations in a row that held more updates than they could.
    overflows: u32,
    /// Updates a regeneration held, applied after its swap a chunk of
    /// [`BACKLOG_CHUNK`] at a time.
    backlog: std::collections::VecDeque<UpdateEvent>,
    /// What this catch-up must cover changed up to then (the last
    /// reconnect, or updates it let go since): a `watch_files` regeneration
    /// that started reading after it covers it ([`Catchup::must_cover_now`]).
    requested: Option<std::time::Instant>,
    /// [`pending_marker`] is written for this catch-up.
    marked: bool,
    /// What the catch-up did, told (published, sent to clients) once it
    /// owes nothing more ([`settle`]).
    done: Option<Done>,
    /// The one widening of an on-demand source's `bounds` running.
    widening: Option<tokio::task::JoinHandle<()>>,
    /// Notifications the catch-up let go (held past its limit, or given up
    /// on after a regeneration) for a later step to read from the database:
    /// pending until it owes nothing more ([`settle`]).
    owed: Pending,
}

/// A step of a catch-up that finished, for [`settle`] to tell.
#[derive(Debug, Clone, Copy)]
struct Done {
    kind: CatchupKind,
    tiles: usize,
    started: std::time::Instant,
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
    Regenerate(tokio::sync::OwnedSemaphorePermit),
    Redraw,
    Retry,
}

impl Catchup {
    /// The next step; pending while there is none. Polled only while the
    /// worker has nothing else to do: dropping it gives back a turn of
    /// `slot` it was waiting for or had just been given.
    async fn next(&mut self, slot: &Arc<tokio::sync::Semaphore>) -> Step {
        if self.wants_turn {
            match slot.clone().acquire_owned().await {
                Ok(permit) => {
                    self.wants_turn = false;
                    return Step::Regenerate(permit);
                }
                // Never closed; if it were, nothing would regenerate.
                Err(_) => return std::future::pending().await,
            }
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

    /// Regenerate (again) once the slot is free.
    fn queue(&mut self) {
        self.wants_turn = true;
    }

    /// Whether the source still owes a catch-up: one to start again, a
    /// regeneration to run, a redraw to finish, or held updates (a chunk
    /// being retried included) to apply. The one test of it: the marker
    /// goes, and the catch-up is told, only once it is false.
    fn owes(&self) -> bool {
        self.wants_turn
            || self.redraw.is_some()
            || self.retry_at.is_some()
            || !self.backlog.is_empty()
    }

    /// A reconnect asked `source` to catch up: what changed is newer than
    /// any regeneration that started before now, and regenerating gets its
    /// attempts again (a fallback to redrawing doesn't stick).
    fn reconnected(&mut self, source: &LiveSource) {
        self.failures = 0;
        self.must_cover_now();
        mark_pending(source, self);
    }

    /// The catch-up must cover what changed up to now: a reconnect, updates
    /// let go (held past their limit, or given up on) or a step started
    /// again. Only a regeneration that starts reading after now covers it;
    /// one that read earlier may miss those rows.
    fn must_cover_now(&mut self) {
        self.requested = Some(std::time::Instant::now());
    }

    /// A step finished; told once nothing more is owed. A regeneration is
    /// told as one, whatever else ran.
    fn finished(&mut self, step: Done) {
        self.done = Some(match self.done {
            Some(prev) if prev.kind == CatchupKind::Regenerate => prev,
            _ => step,
        });
    }

    /// The next chunk of the held updates.
    fn backlog_chunk(&mut self) -> Vec<UpdateEvent> {
        let n = self.backlog.len().min(BACKLOG_CHUNK);
        self.backlog.drain(..n).collect()
    }

    /// How many distinct updates the next regeneration holds.
    fn held_limit(&self) -> usize {
        (HELD_LIMIT << self.overflows.min(8)).min(HELD_LIMIT_MAX)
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

/// Start catching up source `name` (see [`Catchup`]): `reconnected` for a
/// reconnect's request, else to carry on with one (a retry, a source
/// replaced meanwhile, held updates given up on).
async fn start_catch_up(
    shared: &Arc<WorkerShared>,
    registry: &Registry,
    name: &str,
    catchup: &mut Catchup,
    reconnected: bool,
) {
    let Some(source) = registry.get(name) else {
        return;
    };
    // Whatever it catches up on was missed until then (and a redraw doesn't
    // draw rows where the file has no tile yet).
    source.store.lock().await.note_missed();
    if reconnected {
        catchup.reconnected(&source);
    } else {
        // A retry, a replaced source, held updates given up on: whatever
        // reads the database for this one has to read it from now.
        catchup.must_cover_now();
    }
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
        CatchupKind::Drop => match drop_rendered(shared, &source, catchup).await {
            Ok(()) => catchup.failures = 0,
            // Rendered tiles left in the store would be served again once
            // the cache misses: try the drop again soon.
            Err(e) => catchup.failed(&source, CatchupKind::Drop, &e),
        },
        CatchupKind::Regenerate => {
            catchup.redraw = None;
            catchup.queue();
        }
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

/// What [`drop_unheard`] did when the listener LISTENed on an on-demand
/// source's channel.
enum Heard {
    /// Told before (a definition sharing its store): nothing to drop.
    Before,
    /// Dropped `tiles` tiles rendered before; `rendered`: whether any render
    /// read the database before.
    Dropped { rendered: bool, tiles: usize },
    /// Couldn't: the source catches up as after a reconnect.
    Failed(anyhow::Error),
}

impl Heard {
    /// One for both: a catch-up if either needs one, else the event if
    /// either rendered (with both counts), else nothing.
    fn merge(a: Heard, b: Heard) -> Heard {
        match (a, b) {
            (Heard::Failed(e), _) | (_, Heard::Failed(e)) => Heard::Failed(e),
            (
                Heard::Dropped {
                    rendered: r1,
                    tiles: t1,
                },
                Heard::Dropped {
                    rendered: r2,
                    tiles: t2,
                },
            ) => Heard::Dropped {
                rendered: r1 || r2,
                tiles: t1 + t2,
            },
            (dropped @ Heard::Dropped { .. }, Heard::Before)
            | (Heard::Before, dropped @ Heard::Dropped { .. }) => dropped,
            (Heard::Before, Heard::Before) => Heard::Before,
        }
    }
}

/// The listener LISTENs on on-demand `source`'s channel now. Tiles rendered
/// before may have read rows changed meanwhile, announced to nobody: they
/// are dropped, from the store and the tile cache, and a render that read
/// before stores nothing ([`MbtilesStore::heard`]). Only those: the tiles an
/// earlier run left (`serve --skip-generate`) stay. Done here, in the
/// listener, before a notification is read: a request served meanwhile
/// reads nothing stale.
async fn drop_unheard(shared: &WorkerShared, source: &LiveSource) -> Heard {
    let store = source.store.lock().await;
    // A pre-build from before (a watched file's regeneration, an admin
    // reset or definition, while the startup one waits) read the tables
    // before LISTEN: the tiles it copied are listed and dropped below, and
    // one still running is stopped here, under the store lock its copies
    // take, so none lands after. The worker starts it afresh (`hear`).
    if let Some(build) = source.build_status() {
        use crate::memory::status::Phase;
        match build.phase() {
            Phase::Queued | Phase::Loading | Phase::Cutting => {
                source.prebuild_when_heard_with(stop_build(source));
            }
            Phase::Done => source.prebuild_when_heard(),
            Phase::Failed | Phase::Cancelled | Phase::Disabled => {}
        }
    }
    let Some(unheard) = store.heard() else {
        return Heard::Before;
    };
    let deleted = if unheard.overflowed {
        Err(anyhow::anyhow!(
            "more than {} tiles were rendered",
            crate::mbtiles::UNHEARD_MAX
        ))
    } else {
        in_transaction(&store, || {
            for &(z, x, y) in &unheard.tiles {
                store.delete_tile(z, x, y)?;
            }
            Ok(())
        })
    };
    drop(store);
    if let Some(cache) = &shared.outputs.cache {
        if unheard.rendered {
            // Its renders' tiles, stored or not (one may have been discarded
            // and cached all the same)
            cache.clear_source(source.name());
        } else {
            // Nothing rendered, nothing cached from it; a render in flight
            // caches nothing under the old generation
            cache.invalidate(source.name(), std::iter::empty());
        }
    }
    match deleted {
        Ok(()) => Heard::Dropped {
            rendered: unheard.rendered,
            tiles: unheard.tiles.len(),
        },
        Err(e) => Heard::Failed(e),
    }
}

/// A [`Heard`] for definition `version` of a source, whose tiles are in
/// `store`.
struct Told {
    version: u64,
    store: Arc<Mutex<MbtilesStore>>,
    heard: Heard,
}

impl Told {
    /// `later` after `earlier`, in one batch: merged when they are about one
    /// store (a definition replaced, its store kept), else the newer
    /// definition's (the older one is gone, and its tiles with it).
    fn then(earlier: Option<Told>, later: Told) -> Told {
        match earlier {
            Some(earlier) if Arc::ptr_eq(&earlier.store, &later.store) => Told {
                version: earlier.version.max(later.version),
                heard: Heard::merge(earlier.heard, later.heard),
                store: later.store,
            },
            Some(earlier) if earlier.version > later.version => earlier,
            _ => later,
        }
    }

    /// Whether it is about `source`: that on-demand definition, or one that
    /// replaced it and serves the same store. Not one after it on another
    /// store (its own first LISTEN tells it), nor a source that doesn't
    /// render on demand.
    fn is_for(&self, source: &LiveSource) -> bool {
        source.config.renders_on_demand()
            && (source.version == self.version || Arc::ptr_eq(&source.store, &self.store))
    }
}

/// After [`drop_unheard`], in source `name`'s worker: tell the clients when
/// it served tiles read before, and start `serve`'s startup pre-build
/// ([`LiveSource::prebuild_when_heard`]). When the tiles couldn't be dropped
/// (past [`crate::mbtiles::UNHEARD_MAX`], or an error), the source catches up
/// as after a reconnect instead.
async fn hear(
    shared: &Arc<WorkerShared>,
    registry: &Registry,
    name: &str,
    told: Told,
    catchup: &mut Catchup,
) {
    let Some(source) = registry.get(name).filter(|s| told.is_for(s)) else {
        tracing::debug!(
            "Source '{}': definition {} was heard, but is no longer served",
            name,
            told.version
        );
        return;
    };
    let heard = told.heard;
    let prebuild = source.take_prebuild_when_heard();
    match heard {
        Heard::Before => {}
        // What they read was served too, stored or not.
        Heard::Dropped {
            rendered: false, ..
        } => {}
        Heard::Dropped { tiles, .. } => {
            info!(
                "Source '{}': dropped {} tile(s) rendered before the listener LISTENed on {}",
                name, tiles, source.channel
            );
            // Its rendered tiles were dropped: an on-demand source's update.
            source.status.updated(tiles);
            if let Some(event_tx) = &shared.outputs.event_tx {
                let _ = event_tx.send(whole_source_changed(&source, tiles));
            }
        }
        // The catch-up's drop restarts the pre-build itself.
        Heard::Failed(e) => {
            warn!(
                "Source '{}': tiles were rendered before the listener LISTENed on {} ({:#}); \
                 catching up as after a reconnect",
                name, source.channel, e
            );
            start_catch_up(shared, registry, name, catchup, true).await;
            return;
        }
    }
    if let Some(start) = prebuild {
        crate::memory::spawn_prebuild_with(&source, start);
    }
}

/// A held update's layer, feature id and old place (as bits).
type HeldKey = (String, Option<String>, Option<[u64; 4]>);

/// Updates that arrived while a source regenerated, each row and old place
/// once (each old place has to be redrawn): applying an update reads the
/// row as it is then, so one application stands for every notification of
/// it, and its `pending` counts them all. At most `limit` of them; past it
/// they are let go.
struct Held {
    limit: usize,
    events: Vec<UpdateEvent>,
    /// Where each held update is in `events`.
    seen: HashMap<HeldKey, usize>,
    /// The notifications let go past the limit, for the catch-up that
    /// reads them from the database.
    let_go: Pending,
    /// Notifications received, duplicates included.
    arrived: usize,
    /// More than `limit` distinct ones: let go, regenerate again.
    overflowed: bool,
    /// The listener reconnected again meanwhile: regenerate again.
    again: bool,
}

impl Held {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            events: Vec::new(),
            seen: Default::default(),
            let_go: Pending::default(),
            arrived: 0,
            overflowed: false,
            again: false,
        }
    }

    fn add(&mut self, mut event: UpdateEvent) {
        self.arrived += 1;
        if self.overflowed {
            self.let_go.absorb(std::mem::take(&mut event.pending));
            return;
        }
        let old = event
            .old_bounds
            .as_ref()
            .map(|b| [b.min_lon, b.min_lat, b.max_lon, b.max_lat].map(f64::to_bits));
        let key = (event.layer_name.clone(), event.feature_id.clone(), old);
        if let Some(&at) = self.seen.get(&key) {
            self.events[at]
                .pending
                .absorb(std::mem::take(&mut event.pending));
            return;
        }
        if self.events.len() >= self.limit {
            self.overflowed = true;
            for mut held in std::mem::take(&mut self.events) {
                self.let_go.absorb(std::mem::take(&mut held.pending));
            }
            self.let_go.absorb(std::mem::take(&mut event.pending));
            self.seen = Default::default();
            return;
        }
        self.seen.insert(key, self.events.len());
        self.events.push(event);
    }
}

/// Regenerate source `name` once in its worker after a reconnect, holding
/// the slot `turn` until the swap. Tiles are served from the current file
/// meanwhile; the updates that arrive are held ([`Held`]) and go into the
/// backlog, which the worker applies over the regenerated tiles once they
/// are swapped in. Nothing is swapped in if the store's contents were
/// replaced meanwhile by a `watch_files` regeneration: one that started
/// reading after the reconnect covers the catch-up, an older one is
/// regenerated over. That, a reconnect meanwhile, or more updates than it
/// holds, queue the source for another regeneration: the slot goes to
/// whoever waits first, so a source under a steady stream of edits can't
/// keep it.
///
/// The generation is never dropped half-way but at shutdown (`stop`):
/// Tippecanoe and ogr2ogr are killed with it (`kill_on_drop`), and a memory
/// build is cancelled with every other (`memory::crash::stop_all`, which
/// the shutdown calls first). Its scratch file is left for the next start
/// to remove ([`crate::filewatch::remove_stale_scratch`]): a cancelled
/// build may still be finishing a step on a blocking thread. The held
/// updates are applied to the served file before the worker stops, and the
/// [`pending_marker`] stays for the next start. A source removed or
/// replaced meanwhile lets it finish, then removes the scratch. A sync
/// heard meanwhile goes to `syncs`, reached once the catch-up is done.
#[allow(clippy::too_many_arguments)]
async fn regenerate(
    shared: &Arc<WorkerShared>,
    registry: &Registry,
    name: &str,
    catchup: &mut Catchup,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<Job>,
    stop: &mut Option<tokio::sync::watch::Receiver<bool>>,
    turn: tokio::sync::OwnedSemaphorePermit,
    syncs: &mut Vec<SyncJob>,
) {
    let m = metrics();
    let Some(source) = registry.get(name) else {
        return;
    };
    let scratch = catchup_scratch(&source.config);
    // Held until the swap is done and the scratch removed.
    let lock = match crate::filewatch::lock_scratch(&scratch) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            // Another tilefeed serving the same config regenerates there.
            // Not a failure of this source: no step towards a redraw.
            info!(
                "Source '{}': another tilefeed process is regenerating into {}; trying again in {}s",
                name,
                scratch,
                SCRATCH_BUSY_RETRY.as_secs()
            );
            catchup.retry_at = Some(Instant::now() + SCRATCH_BUSY_RETRY);
            return;
        }
        Err(e) => {
            catchup.failed(&source, CatchupKind::Regenerate, &e);
            return;
        }
    };
    let replacements = source.store.lock().await.replacement_count();
    let started = std::time::Instant::now();
    info!(
        "Source '{}': regenerating after the reconnect; its current tiles are served \
         meanwhile, and its updates wait until the new ones are in",
        name
    );
    m.catchup_regenerating.with(&[name]).set(1);
    source.status.set_catching_up(true);
    let mut held = Held::new(catchup.held_limit());
    let mut open = true;
    // First-LISTEN results for an on-demand successor, merged as the
    // worker merges a batch's: handled once the regeneration ends.
    let mut heard: Option<Told> = None;
    let ended = {
        let generation = generate_scratch(shared, &source.config, &scratch, &lock);
        tokio::pin!(generation);
        let mut report = tokio::time::interval_at(Instant::now() + HELD_REPORT, HELD_REPORT);
        loop {
            tokio::select! {
                result = &mut generation => break Some(result),
                job = rx.recv(), if open => match job {
                    Some(Job::Update(event)) => {
                        held.add(event);
                        m.catchup_held_updates.with(&[name]).set(held.arrived as i64);
                    }
                    // Another reconnect: newer changes, so a watched file's
                    // regeneration from before now no longer covers it.
                    Some(Job::CatchUp) => {
                        catchup.reconnected(&source);
                        held.again = true;
                    }
                    // For an on-demand definition that replaced this one:
                    // kept for it (its catch-up or event must not be lost).
                    Some(Job::Heard(told)) => heard = Some(Told::then(heard.take(), told)),
                    // Reached once the catch-up is done.
                    Some(Job::Sync(sync)) => syncs.push(sync),
                    // Removed: finish, and swap nothing in.
                    None => open = false,
                },
                _ = report.tick() => info!(
                    "Source '{}': regenerating for {}s; holding {} update(s) until it is in",
                    name,
                    started.elapsed().as_secs(),
                    held.arrived
                ),
                _ = stopped(stop) => break None,
            }
        }
    };
    m.catchup_regenerating.with(&[name]).set(0);
    m.catchup_held_updates.with(&[name]).set(0);
    // Let go for the next regeneration to read; dropped with the worker if
    // the source went.
    catchup.owed.absorb(std::mem::take(&mut held.let_go));
    if held.overflowed {
        // Their rows changed before now, maybe after a watched file's
        // regeneration started reading.
        catchup.must_cover_now();
    }
    let Some(result) = ended else {
        info!(
            "Source '{}': regeneration stopped for the shutdown; applying the {} update(s) it \
             held to the served file, and catching the source up again at the next start",
            name, held.arrived
        );
        catchup.backlog.extend(held.events);
        // Unfinished: its marker stays.
        catchup.queue();
        return;
    };
    // Replaced or removed meanwhile: nothing to swap into. A successor
    // gets the held updates (it may serve a file they change), or catches
    // up itself if they were let go.
    let current = registry.get(name).filter(|_| open);
    if current
        .as_ref()
        .map_or(true, |s| s.version != source.version)
    {
        crate::filewatch::remove_scratch(&source.config, &scratch, false);
        drop(turn);
        if current.is_some() {
            if let Some(told) = heard {
                hear(shared, registry, name, told, catchup).await;
            }
            catchup.backlog.extend(held.events);
            if held.overflowed || held.again {
                start_catch_up(shared, registry, name, catchup, false).await;
            }
        }
        return;
    }
    let swapped = match result {
        Ok(()) => swap_in(&source, &scratch, replacements, catchup.requested).await,
        Err(e) => Err(e),
    };
    // The next source may regenerate while this one publishes.
    drop(turn);
    // The journal goes only with a finished build: one killed in the
    // scratch (an OOM, say) steps the next attempt down.
    let finished = matches!(swapped, Ok(Swap::Done | Swap::Covered));
    crate::filewatch::remove_scratch(&source.config, &scratch, finished);
    if held.overflowed {
        catchup.overflows += 1;
        warn!(
            "Source '{}': {} updates arrived while it regenerated, more than {} to hold; \
             regenerating again to pick them up",
            name, held.arrived, held.limit
        );
    } else {
        catchup.overflows = 0;
        // Applied over the new tiles, or (if none came) over the old.
        catchup.backlog.extend(held.events);
    }
    match swapped {
        Ok(Swap::Done) => {
            crate::generator::record_generation(name, started, &Ok(()));
            source.status.generated(Generated {
                at: std::time::SystemTime::now(),
                duration: started.elapsed(),
            });
            catchup.failures = 0;
            if let Some(cache) = &shared.outputs.cache {
                cache.clear_source(name);
            }
            info!(
                "Source '{}': regenerated after the reconnect in {:.1}s; applying {} held update(s)",
                name,
                started.elapsed().as_secs_f64(),
                catchup.backlog.len()
            );
            // Told once its held updates are in too (`settle`).
            catchup.finished(Done {
                kind: CatchupKind::Regenerate,
                tiles: 0,
                started,
            });
            if held.overflowed || held.again {
                catchup.queue();
            }
        }
        Ok(Swap::Covered) => {
            catchup.failures = 0;
            catchup.finished(Done {
                kind: CatchupKind::Regenerate,
                tiles: 0,
                started,
            });
            info!(
                "Source '{}': a watched file's regeneration that read the database after the \
                 reconnect was swapped in meanwhile, which brings it up to date; applying {} \
                 held update(s)",
                name,
                catchup.backlog.len()
            );
            if held.overflowed || held.again {
                catchup.queue();
            }
        }
        Ok(Swap::Stale) => {
            info!(
                "Source '{}': its file was regenerated for a watched file meanwhile, from the \
                 database as it was before the reconnect; regenerating again",
                name
            );
            catchup.queue();
        }
        Err(e) => {
            // The retry reads what an overflow let go.
            catchup.failed(&source, CatchupKind::Regenerate, &e);
            crate::generator::record_generation(name, started, &Err(e));
        }
    }
    // Only an on-demand definition is told; should one have replaced this
    // one since, it is handled as in the worker.
    if let Some(told) = heard {
        hear(shared, registry, name, told, catchup).await;
    }
}

/// Generate `definition` into `scratch` for a catch-up.
async fn generate_scratch(
    shared: &WorkerShared,
    definition: &crate::config::SourceConfig,
    scratch: &str,
    lock: &crate::filewatch::ScratchLock,
) -> Result<()> {
    // A source with its own database generates through a pool of its own
    // settings, as at startup.
    #[cfg(test)]
    {
        test::at_generation_start(&definition.name).await;
        if test::take_fake_generation(&definition.name) {
            drop(crate::mbtiles::MbtilesStore::create(scratch)?);
            return Ok(());
        }
    }
    let own = crate::generation_reader(&shared.config, definition)?;
    let reader = own.as_ref().unwrap_or(&shared.default_reader);
    crate::filewatch::generate_into(&shared.config, reader, definition, scratch, lock).await?;
    #[cfg(test)]
    test::at_regeneration(&definition.name).await;
    Ok(())
}

/// What [`swap_in`] did.
#[derive(Debug, PartialEq, Eq)]
enum Swap {
    /// Swapped in.
    Done,
    /// Not swapped in: the contents were replaced meanwhile by a generation
    /// that read the database after the catch-up was asked for, which
    /// brings the source up to date as well.
    Covered,
    /// Not swapped in: the contents were replaced meanwhile by a generation
    /// that may have read the database before the catch-up was asked for
    /// (or that said nothing about when it read).
    Stale,
}

/// Swap `scratch` into `source`'s store, unless its contents were replaced
/// since `replacements`: then what is there is newer than what the scratch
/// file was generated from, or may be. Whether that covers a catch-up asked
/// for at `requested` depends on when its generation started reading.
async fn swap_in(
    source: &LiveSource,
    scratch: &str,
    replacements: u64,
    requested: Option<std::time::Instant>,
) -> Result<Swap> {
    let store = source.store.lock().await;
    if store.replacement_count() != replacements {
        let covered = matches!(
            (store.replacement_read_since(), requested),
            (Some(read), Some(asked)) if read >= asked
        );
        return Ok(if covered { Swap::Covered } else { Swap::Stale });
    }
    // A watched file's regeneration that read before this doesn't swap
    // over it.
    store.note_catch_up_write();
    // Copying a large file takes a while; keep it off the async workers.
    crate::filewatch::blocking(|| store.replace_contents_from(scratch))
        .with_context(|| format!("Failed to swap in {scratch}"))?;
    Ok(Swap::Done)
}

/// Run the next step of a catch-up other than a regeneration.
async fn catch_up_step(
    shared: &Arc<WorkerShared>,
    registry: &Registry,
    name: &str,
    catchup: &mut Catchup,
    step: Step,
) {
    match step {
        Step::Retry => start_catch_up(shared, registry, name, catchup, false).await,
        Step::Redraw => redraw_page(shared, registry, name, catchup).await,
        Step::Regenerate(_) => unreachable!("the worker regenerates"),
    }
}

/// Stop `source`'s pre-build, if any, so it writes nothing more: copies into
/// the store skip dirty tiles, checked under its lock. Returns how the one
/// replacing it starts: as an admin reset if it was one that hadn't ended
/// (the crash count may not have started over yet).
fn stop_build(source: &LiveSource) -> crate::memory::Start {
    let Some(build) = source.build_status() else {
        return crate::memory::Start::default();
    };
    let reset = build.is_reset() && build.phase() != crate::memory::status::Phase::Done;
    build.mark_dirty(&[Bounds {
        min_lon: -180.0,
        min_lat: -90.0,
        max_lon: 180.0,
        max_lat: 90.0,
    }]);
    build.cancel();
    crate::memory::Start {
        reset,
        ..Default::default()
    }
}

/// Drop every tile an on-demand source rendered, in its store and in the
/// tile cache; they are rendered afresh when next requested. No query: a
/// running pre-build read an older snapshot, so it is stopped (writing
/// nothing more) and started again, and `bounds` (outside which nothing is
/// rendered) widens to the data's extent in the background
/// ([`spawn_widening`]), since rows may have been added beyond it.
async fn drop_rendered(
    shared: &Arc<WorkerShared>,
    source: &Arc<LiveSource>,
    catchup: &mut Catchup,
) -> Result<()> {
    let started = std::time::Instant::now();
    let name = source.name();
    let start = stop_build(source);
    let deleted = {
        let store = source.store.lock().await;
        store.note_catch_up_write();
        let mut deleted = 0;
        let result = in_transaction(&store, || {
            deleted = store.delete_all_tiles()?;
            Ok(())
        });
        result.map(|()| deleted)
    };
    // Cleared either way: a tile dropped from the store but not the cache
    // would be served stale.
    if let Some(cache) = &shared.outputs.cache {
        cache.clear_source(name);
    }
    let deleted = deleted?;
    metrics().tiles_deleted.with(&[name]).add(deleted as u64);
    // Its rendered tiles were dropped: an on-demand source's update.
    source.status.updated(deleted);
    if source.config.prebuild_max_zoom().is_some() {
        crate::memory::spawn_prebuild_with(source, start);
    }
    // One per source: a widening still running from an earlier reconnect
    // may have read the extent before this outage's rows.
    if let Some(running) = catchup
        .widening
        .replace(spawn_widening(shared, source.clone()))
    {
        running.abort();
    }
    info!(
        "Source '{}': dropped {} rendered tile(s) after the reconnect; they render afresh on request",
        name, deleted
    );
    catchup.finished(Done {
        kind: CatchupKind::Drop,
        tiles: deleted,
        started,
    });
    Ok(())
}

/// Tries at widening `bounds` after a drop before giving up (the next
/// reconnect, or the rows' next updates, widen it then).
const WIDEN_ATTEMPTS: u32 = 5;

/// Widen an on-demand source's `bounds` to its data's current extent, off
/// its worker and at most [`WIDENINGS`] at once over every source (the
/// extent reads whole tables, against a database that may just have
/// restarted). Tried [`WIDEN_ATTEMPTS`] times with backoff, until it works
/// or the source is replaced or removed. If `bounds` grew, the source's cached tiles go (an
/// empty answer outside the old bounds may be cached), and clients are told
/// again that the whole source may have changed.
fn spawn_widening(
    shared: &Arc<WorkerShared>,
    source: Arc<LiveSource>,
) -> tokio::task::JoinHandle<()> {
    let shared = shared.clone();
    tokio::spawn(async move {
        let name = source.name().to_string();
        let mut failures = 0u32;
        while !source.is_retired() {
            let widened = async {
                let _turn = shared.widenings.acquire().await?;
                let reader = source.update_reader().unwrap_or(&shared.default_reader);
                let Some(e) = crate::generator::data_extent(&source.config, reader).await? else {
                    return Ok(false);
                };
                let store = source.store.lock().await;
                let before = store.metadata_bounds()?;
                in_transaction(&store, || {
                    store.widen_bounds([[e.min_lon, e.min_lat, e.max_lon, e.max_lat]], true)
                })?;
                anyhow::Ok(store.metadata_bounds()? != before)
            }
            .await;
            match widened {
                Ok(grew) => {
                    if grew {
                        info!(
                            "Source '{}': bounds widened to the data after the reconnect",
                            name
                        );
                        if let Some(cache) = &shared.outputs.cache {
                            cache.clear_source(&name);
                        }
                        // Tiles beyond the old bounds were empty, and now
                        // may not be.
                        if let Some(event_tx) = &shared.outputs.event_tx {
                            let _ = event_tx.send(whole_source_changed(&source, 0));
                        }
                    }
                    return;
                }
                Err(e) => {
                    failures += 1;
                    if failures >= WIDEN_ATTEMPTS {
                        warn!(
                            "Source '{}': reading the data's extent after the reconnect failed {} \
                             times; giving up (rows outside its bounds render once an update \
                             or the next reconnect widens them): {:#}",
                            name, failures, e
                        );
                        return;
                    }
                    let wait = Duration::from_secs(5 << (failures - 1).min(6));
                    warn!(
                        "Source '{}': reading the data's extent after the reconnect failed, trying again in {}s: {:#}",
                        name,
                        wait.as_secs(),
                        e
                    );
                    tokio::time::sleep(wait).await;
                }
            }
        }
    })
}

/// Render the next page of stored tiles again, or finish the redraw.
async fn redraw_page(
    shared: &Arc<WorkerShared>,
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
        // Replaced: the new definition catches up in its own way (it may
        // not even be drawn from stored tiles), from the start.
        info!(
            "Source '{}' was replaced while its stored tiles were redrawn; catching up the new definition",
            name
        );
        catchup.redraw = None;
        start_catch_up(shared, registry, name, catchup, false).await;
        return;
    }
    let config = &source.config;
    let zooms = (config.min_zoom, config.max_zoom);
    // Once per redraw: its first page, first attempt.
    if redraw.after.is_none() && redraw.tiles == 0 && redraw.failures == 0 {
        match source.store.lock().await.count_tiles_not_listed(zooms) {
            Ok(0) => {}
            Ok(n) => warn!(
                "Source '{}': {} stored row(s) aren't tiles of zoom {}-{} and won't be redrawn",
                name, n, zooms.0, zooms.1
            ),
            Err(e) => warn!(
                "Source '{}': counting its stored tiles failed: {:#}",
                name, e
            ),
        }
    }
    let page = source
        .store
        .lock()
        .await
        .tile_coords_after(redraw.after, zooms, REDRAW_PAGE);
    let page = match page {
        Ok(page) => page,
        Err(e) => {
            if redraw_failed(redraw, &source, &e) == Retry::GiveUp {
                error!(
                    "Source '{}': giving up redrawing its stored tiles after {} of them",
                    name, redraw.tiles
                );
                catchup.redraw = None;
                // The catch-up isn't done: start it over later, as any
                // failed one.
                catchup.failed(&source, CatchupKind::Redraw, &e);
            }
            return;
        }
    };
    let Some(last) = page.last().copied() else {
        let redraw = catchup.redraw.take().expect("a redraw");
        catchup.failures = 0;
        source.status.updated(redraw.tiles);
        info!(
            "Source '{}': redrew {} stored tile(s) after the reconnect in {:.1}s",
            name,
            redraw.tiles,
            redraw.started.elapsed().as_secs_f64()
        );
        catchup.finished(Done {
            kind: CatchupKind::Redraw,
            tiles: redraw.tiles,
            started: redraw.started,
        });
        return;
    };
    let reader = source.update_reader().unwrap_or(&shared.default_reader);
    let replacements = source.store.lock().await.replacement_count();
    let encoded = regenerate_tiles(&shared.config, reader, config, &page).await;
    #[cfg(test)]
    test::at_redraw_write(name).await;
    // Replaced while the page rendered: these tiles are the old
    // definition's, and must not be stored (the store may be the new one's).
    // The next step hands over to the successor.
    if source.is_retired() {
        return;
    }
    let cache = shared.outputs.cache.as_ref();
    // Before the write: a watched file's regeneration checking between the
    // two takes it for one.
    source.store.lock().await.note_catch_up_write();
    let written = write_tiles(
        config,
        &source.store,
        cache,
        &encoded,
        &[],
        Some(replacements),
    )
    .await;
    if source.is_retired() {
        // Replaced during the write: the successor's catch-up covers it.
        return;
    }
    let failed = match written {
        // Swapped meanwhile: this page again.
        Ok(false) => return,
        Ok(true) if encoded.len() == page.len() => None,
        Ok(true) => Some(anyhow::anyhow!(
            "{} of {} tile(s) failed to render",
            page.len() - encoded.len(),
            page.len()
        )),
        Err(e) => Some(e),
    };
    if let Some(e) = failed {
        if redraw_failed(redraw, &source, &e) == Retry::Later {
            return;
        }
        error!(
            "Source '{}': redrawing stored tiles after the reconnect failed, moving past them",
            name
        );
    }
    redraw.after = Some(last);
    redraw.tiles += page.len();
    redraw.failures = 0;
    redraw.not_before = None;
}

#[derive(Debug, PartialEq, Eq)]
enum Retry {
    Later,
    GiveUp,
}

/// A step of a redraw failed: try it again after a backoff, or after
/// [`UPDATE_RETRIES`] give up on it.
fn redraw_failed(redraw: &mut Redraw, source: &LiveSource, e: &anyhow::Error) -> Retry {
    let name = source.name();
    metrics().update_errors.with(&[name]).inc();
    source.stats.record_error(e);
    redraw.failures += 1;
    if redraw.failures > UPDATE_RETRIES {
        error!(
            "Source '{}': redrawing stored tiles after the reconnect failed {} times: {:#}",
            name, redraw.failures, e
        );
        redraw.failures = 0;
        redraw.not_before = None;
        return Retry::GiveUp;
    }
    let wait = Duration::from_secs(1 << (redraw.failures - 1));
    error!(
        "Source '{}': redrawing stored tiles after the reconnect failed, retrying in {}s: {:#}",
        name,
        wait.as_secs(),
        e
    );
    redraw.not_before = Some(Instant::now() + wait);
    Retry::Later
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
            // Fold the WAL into the file first, or a copy misses the commits;
            // the lock goes before the upload starts.
            let checkpoint = source.store.lock().await.checkpoint();
            let published = match checkpoint {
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
        whole_source_changed(source, tiles)
    };
    let _ = event_tx.send(event);
}

/// An update without `areas` (every viewport receives it): any tile of
/// `source` may have changed.
fn whole_source_changed(source: &LiveSource, tiles: usize) -> crate::events::TileEvent {
    let zooms = (source.config.min_zoom..=source.config.max_zoom).collect();
    let layers = source
        .config
        .layers
        .iter()
        .flat_map(|l| {
            std::iter::once(l.name.clone()).chain(l.derived_layers().into_iter().map(|(n, _)| n))
        })
        .collect();
    crate::events::TileEvent::update_complete(
        source.name().to_string(),
        tiles,
        &zooms,
        source.config.max_zoom,
        layers,
    )
}

/// What applying a batch did.
#[derive(Debug, Default)]
struct Applied {
    /// The changes held back for the low-zoom flush.
    deferred: Vec<crate::events::ChangedArea>,
    /// The batch's events some of whose changes are in `deferred`.
    deferred_events: Vec<usize>,
    /// The tiles brought up to date now; `None` when every change was held
    /// back.
    tiles: Option<usize>,
}

/// Apply `events` to `source` once, with its metrics.
async fn apply_batch(
    shared: &WorkerShared,
    source: &LiveSource,
    events: &[UpdateEvent],
) -> Result<Applied> {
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

/// The longest sync token.
const SYNC_TOKEN_MAX: usize = 128;

/// A sync notification's token: `Some` for a JSON object with a `sync` key
/// and no `layer` (`{"sync": "<token>"}`), an error when its token isn't 1 to
/// [`SYNC_TOKEN_MAX`] ASCII letters, digits, `-`, `_`, `.` or `:`. `None`
/// for any other payload.
fn parse_sync(payload: &str) -> Option<std::result::Result<String, &'static str>> {
    if !payload.contains("\"sync\"") {
        return None;
    }
    let json: serde_json::Value = serde_json::from_str(payload).ok()?;
    let object = json.as_object()?;
    // An update whose row has a `sync` column (a trigger sending the whole
    // row) stays an update.
    if object.contains_key("layer") {
        return None;
    }
    let token = object.get("sync")?;
    let Some(token) = token.as_str() else {
        return Some(Err("its sync token is not a string"));
    };
    let valid = !token.is_empty()
        && token.len() <= SYNC_TOKEN_MAX
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b));
    Some(if valid {
        Ok(token.to_string())
    } else {
        Err("its sync token must be 1 to 128 ASCII letters, digits, '-', '_', '.' or ':'")
    })
}

fn parse_notification(payload: &str) -> Result<UpdateEvent> {
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(payload) {
        let layer_name = json["layer"]
            .as_str()
            .context("Missing 'layer' in notification")?
            .to_string();
        // A number (integer ids) or a string (any other type, sent as its
        // text), kept as text; looking it up parses it as the layer's id
        // column needs.
        let feature_id = match json.get("id").context("Missing 'id' in notification")? {
            serde_json::Value::Null => None,
            serde_json::Value::String(id) => Some(id.clone()),
            serde_json::Value::Number(id) => Some(id.to_string()),
            other => anyhow::bail!("'id' in notification is not a number or a string: {other}"),
        };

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
            pending: Pending::default(),
        });
    }

    let parts: Vec<&str> = payload.splitn(2, ':').collect();
    if parts.len() != 2 {
        anyhow::bail!("Expected format 'layer:id' or JSON");
    }

    // Everything after the first ':' is the id, colons included.
    Ok(UpdateEvent {
        layer_name: parts[0].to_string(),
        feature_id: Some(parts[1].to_string()),
        old_bounds: None,
        pending: Pending::default(),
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
) -> Result<Applied> {
    let mut areas: Vec<crate::events::ChangedArea> = Vec::new();
    let mut deferred_events = Vec::new();

    // Current bounds of every changed feature, one query per layer: a batch
    // of hundreds of rows would otherwise be hundreds of round trips.
    let mut ids_by_layer: HashMap<&str, Vec<String>> = HashMap::new();
    for event in events {
        if source.find_layer(&event.layer_name).is_some() {
            let ids = ids_by_layer.entry(event.layer_name.as_str()).or_default();
            ids.extend(event.feature_id.clone());
        }
    }
    let mut current: HashMap<&str, HashMap<String, Vec<Bounds>>> = HashMap::new();
    for (layer_name, mut ids) in ids_by_layer {
        ids.sort_unstable();
        ids.dedup();
        let layer = source.find_layer(layer_name).unwrap();
        current.insert(layer_name, reader.get_feature_bounds(layer, &ids).await?);
    }

    for (i, event) in events.iter().enumerate() {
        let layer = match source.find_layer(&event.layer_name) {
            Some(l) => l,
            None => continue,
        };

        let (min_zoom, max_zoom) = source.layer_zoom_range(layer);
        let before = areas.len();
        // Every row with the id, where it is now.
        let now = event.feature_id.as_ref().and_then(|id| {
            current
                .get(event.layer_name.as_str())
                .and_then(|b| b.get(id))
        });
        for bounds in now.into_iter().flatten() {
            areas.push(crate::events::ChangedArea::new(bounds, min_zoom, max_zoom));
        }
        if let Some(ref old_bounds) = event.old_bounds {
            areas.push(crate::events::ChangedArea::new(
                old_bounds, min_zoom, max_zoom,
            ));
        }
        // `split_low_zooms` holds back an area reaching `defer_low`.
        if areas.len() > before && defer_low.is_some_and(|low| min_zoom <= low) {
            deferred_events.push(i);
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
    let tiles = apply_areas(
        config, reader, source, mbtiles, outputs, &now, &areas, layers,
    )
    .await?;
    Ok(Applied {
        deferred,
        deferred_events,
        tiles,
    })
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
/// Reports the update to the publisher, webhooks and SSE. Returns the tiles
/// it covered (as the event's `tiles`), `None` when `areas` is empty for
/// being held back.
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
) -> Result<Option<usize>> {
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
                return Ok(None);
            }
            info!("No affected tiles for source '{}'", source.name);
            return Ok(Some(0));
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
        // A file Tippecanoe or GDAL drew copies features near a tile's edge
        // into its neighbours: those copies are redrawn too.
        let (buffer, wrap) = (source.generator_buffer(), source.generator_buffer_wraps());
        let mut all_affected: Vec<TileCoord> = areas
            .iter()
            .flat_map(|a| {
                let b = area_bounds(a);
                match buffer {
                    Some(buffer) => {
                        tiles_for_buffered_bounds(&b, a.min_zoom, a.max_zoom, buffer, wrap)
                    }
                    None => tiles_for_bounds(&b, a.min_zoom, a.max_zoom),
                }
            })
            .collect();
        all_affected.sort_by_key(|t| (t.z, t.x, t.y));
        all_affected.dedup();
        if all_affected.is_empty() {
            if !widen.is_empty() && areas.is_empty() {
                return Ok(None);
            }
            info!("No affected tiles for source '{}'", source.name);
            return Ok(Some(0));
        }
        // A watched-file regeneration swapping in a new file while we encode
        // would be overwritten by tiles drawn before it: encode again.
        let mut attempt = 1;
        loop {
            let replacements = mbtiles.lock().await.replacement_count();
            let encoded = regenerate_tiles(config, reader, source, &all_affected).await;
            let expect = (attempt < 3).then_some(replacements);
            if write_tiles(source, mbtiles, cache, &encoded, widen, expect).await? {
                // A tile that failed kept its old contents.
                if encoded.len() < all_affected.len() {
                    mbtiles.lock().await.note_missed();
                }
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

    // Emit event for webhooks and SSE: the areas the redrawn tiles draw,
    // a file's buffers included, so viewport filters see the neighbours.
    if let Some(event_tx) = event_tx {
        let drawn = match source.generator_buffer().filter(|_| !on_demand) {
            Some(buffer) => {
                let wrap = source.generator_buffer_wraps();
                areas
                    .iter()
                    .flat_map(|a| {
                        crate::tiles::buffered_bounds(&area_bounds(a), a.min_zoom, buffer, wrap)
                            .into_iter()
                            .map(|b| crate::events::ChangedArea::new(&b, a.min_zoom, a.max_zoom))
                    })
                    .collect()
            }
            None => areas.to_vec(),
        };
        let _ = event_tx.send(
            crate::events::TileEvent::update_complete(
                source.name.clone(),
                affected,
                &zooms,
                source.max_zoom,
                layers,
            )
            .with_areas(drawn),
        );
    }

    Ok(Some(affected))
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

    /// A LISTEN connect the server never answers (a stalled proxy, a lost
    /// SYN) fails once its timeout has passed, so the attempt is retried
    /// with backoff and the next connection catches up.
    #[tokio::test]
    async fn a_listen_connect_that_hangs_times_out() {
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = server.local_addr().unwrap().port();
        // Accepts, and never says a word.
        let held = tokio::spawn(async move {
            let mut sockets = Vec::new();
            while let Ok((socket, _)) = server.accept().await {
                sockets.push(socket);
            }
        });
        let mut config = crate::admin::tests::offline_config();
        config.database.host = "127.0.0.1".into();
        config.database.port = port;
        config.database.sslmode = crate::config::SslMode::Disable;
        let config = Arc::new(config);
        let registry = Arc::new(Registry::new());
        let reader = PostgisReader::lazy(&config.database).unwrap();
        let workers = Workers::new(config.clone(), reader, UpdateOutputs::default(), None);
        let mut connected_at = None;
        let mut stop = None;
        let attempt = run_listener(
            &config.database,
            &registry,
            &workers,
            false,
            Duration::from_millis(200),
            &mut connected_at,
            &mut stop,
        );
        let result = tokio::time::timeout(Duration::from_secs(10), attempt)
            .await
            .expect("the connect never gave up");
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains("timed out after 0.2s"), "{error}");
        assert!(connected_at.is_none());
        assert!(!registry.listener.is_connected());
        held.abort();
    }

    // --- catch-ups ---

    /// A reader of `config`'s unreachable database whose connects give up
    /// after `[source_pools] connect_timeout_secs`, for tests on a paused
    /// clock: a refused connect fails at once on Linux and macOS, but takes
    /// about two seconds of real time on Windows, which a paused clock (with
    /// nothing else to do) runs ahead of.
    fn offline_reader(config: &crate::config::AppConfig) -> PostgisReader {
        let limits = crate::pools::Pools::new(&config.source_pools).limits();
        PostgisReader::lazy_with_limits(&config.database, limits).unwrap()
    }

    fn event(layer: &str, id: i64, old: Option<f64>) -> UpdateEvent {
        UpdateEvent {
            layer_name: layer.to_string(),
            feature_id: Some(id.to_string()),
            old_bounds: old.map(|x| Bounds {
                min_lon: x,
                min_lat: x,
                max_lon: x + 1.0,
                max_lat: x + 1.0,
            }),
            pending: Pending::default(),
        }
    }

    /// A scratch MBTiles beside `source`'s file holding one tile,
    /// `regenerated`, at 5/1/1.
    fn scratch_of(source: &LiveSource) -> String {
        let scratch = catchup_scratch(&source.config);
        let file = MbtilesStore::create(&scratch).unwrap();
        file.put_tile(5, 1, 1, b"regenerated").unwrap();
        scratch
    }

    async fn tile(source: &LiveSource) -> Option<Vec<u8>> {
        source.store.lock().await.get_tile(5, 1, 1).unwrap()
    }

    #[tokio::test]
    async fn a_regeneration_is_swapped_in() {
        let source = crate::registry::tests::test_source("rg_swap", "c", &["parks"]);
        let scratch = scratch_of(&source);
        let replacements = source.store.lock().await.replacement_count();
        assert_eq!(
            swap_in(&source, &scratch, replacements, None)
                .await
                .unwrap(),
            Swap::Done
        );
        assert_eq!(tile(&source).await.as_deref(), Some(&b"regenerated"[..]));
        MbtilesStore::remove_files(&scratch);
    }

    /// A `watch_files` regeneration swapped in while a catch-up regenerated
    /// is newer than what the catch-up read: the catch-up's tiles must not
    /// replace it.
    #[tokio::test]
    async fn a_catch_up_never_swaps_over_a_newer_regeneration() {
        let source = crate::registry::tests::test_source("rg_newer", "c", &["parks"]);
        let scratch = scratch_of(&source);
        let replacements = source.store.lock().await.replacement_count();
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

        assert_eq!(
            swap_in(&source, &scratch, replacements, None)
                .await
                .unwrap(),
            Swap::Stale
        );
        assert_eq!(
            tile(&source).await.as_deref(),
            Some(&b"from the watched file"[..]),
            "the catch-up swapped older tiles over a watched file's regeneration"
        );
        MbtilesStore::remove_files(&scratch);
    }

    #[test]
    fn held_updates_are_kept_once_and_let_go_past_their_limit() {
        let status = crate::status::SourceStatus::new();
        let mut held = Held::new(HELD_LIMIT);
        for _ in 0..3 {
            held.add(heard(&status, "parks", 1));
        }
        assert_eq!(
            held.events.len(),
            1,
            "an edit repeated in place is held once"
        );
        assert_eq!(held.events[0].pending.count(), 3, "for each notification");
        held.add(event("parks", 1, Some(10.0)).counted(status.heard()));
        held.add(heard(&status, "roads", 1));
        assert_eq!(held.events.len(), 3, "a move and another layer are kept");
        assert_eq!(status.pending(), 5);
        for id in 2..=HELD_LIMIT as i64 + 1 {
            held.add(heard(&status, "parks", id));
        }
        assert!(held.overflowed);
        assert!(held.events.is_empty() && held.seen.is_empty(), "freed");
        held.add(heard(&status, "parks", -1));
        assert!(held.events.is_empty());
        assert_eq!(held.arrived, HELD_LIMIT + 6, "every notification counted");
        // Let go for the next regeneration, still pending.
        assert_eq!(held.let_go.count(), HELD_LIMIT as u64 + 6);
        assert_eq!(status.pending(), HELD_LIMIT as u64 + 6);
        drop(held);
        assert_eq!(status.pending(), 0);
    }

    /// An on-demand source's drop after a reconnect queries nothing: with
    /// its database unreachable (it may just have restarted) its tiles
    /// still go at once and clients are told, and only the widening of
    /// `bounds` waits, in the background, for the database.
    #[tokio::test]
    async fn a_drop_never_waits_for_the_database() {
        let source = Arc::new(crate::registry::tests::test_source(
            "od_drop",
            "c",
            &["parks"],
        ));
        source.store.lock().await.put_tile(5, 1, 1, b"old").unwrap();
        let registry = Registry::new();
        registry.insert(source.clone());
        let bus = crate::events::create_event_bus();
        let mut rx = bus.subscribe();
        let config = Arc::new(crate::admin::tests::offline_config());
        let reader = PostgisReader::lazy(&config.database).unwrap();
        let outputs = UpdateOutputs {
            event_tx: Some(bus),
            ..Default::default()
        };
        let shared = Workers::new(config, reader, outputs, None).shared.clone();
        let mut catchup = Catchup::default();
        tokio::time::timeout(
            Duration::from_secs(5),
            drop_rendered(&shared, &source, &mut catchup),
        )
        .await
        .expect("the drop waited")
        .expect("the drop failed");
        assert_eq!(tile(&source).await, None, "a rendered tile left");
        assert_eq!(
            source.store.lock().await.catch_up_writes(),
            1,
            "a watched regeneration would swap over the drop"
        );
        settle(&shared, &registry, "od_drop", &mut catchup).await;
        let event = rx.try_recv().expect("no event").event;
        assert!(
            matches!(&event, crate::events::TileEvent::UpdateComplete { areas, .. } if areas.is_empty()),
            "{event:?}"
        );
        source.retire();
    }

    /// A first-LISTEN result reaches the definition it was for, or one that
    /// replaced it on the same store; not one on another store (told at its
    /// own first LISTEN).
    #[tokio::test]
    async fn a_heard_reaches_only_its_definition_or_its_store() {
        let failed = || Heard::Failed(anyhow::anyhow!("more than 10000 tiles were rendered"));
        let config = Arc::new(crate::admin::tests::offline_config());
        let reader = PostgisReader::lazy(&config.database).unwrap();
        let workers = Workers::new(config, reader, UpdateOutputs::default(), None);
        let gone = |source: Arc<LiveSource>| async move {
            for _ in 0..40 {
                if tile(&source).await.is_none() {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            false
        };
        let on_demand = |name: &str| {
            Arc::new(crate::registry::tests::on_demand_test_source(
                name,
                "c",
                &["parks"],
            ))
        };

        // Replaced on another store: its catch-up isn't the new one's
        let registry = Arc::new(Registry::new());
        let old = on_demand("od_heard_other");
        let new = on_demand("od_heard_other");
        new.store.lock().await.put_tile(5, 1, 1, b"new").unwrap();
        registry.insert(new.clone());
        workers.send(
            &registry,
            "od_heard_other",
            Job::Heard(told(&old, failed())),
        );
        assert!(
            !gone(new.clone()).await,
            "a catch-up for the definition before reached the new one"
        );

        // Replaced on the same store: its tiles are the new one's
        let same = Arc::new(LiveSource::new(crate::registry::SourceParts {
            config: new.config.clone(),
            store: new.store.clone(),
            reader: new.reader.clone(),
            pool: None,
            origin: new.origin,
            channel: "c".to_string(),
            render_timeout: None,
        }));
        registry.insert(same.clone());
        workers.send(
            &registry,
            "od_heard_other",
            Job::Heard(told(&new, failed())),
        );
        assert!(gone(same.clone()).await, "the store wasn't caught up");

        old.retire();
        new.retire();
        same.retire();
    }

    /// What the listener sends `source`'s worker at its first LISTEN.
    fn told(source: &LiveSource, heard: Heard) -> Told {
        Told {
            version: source.version,
            store: source.store.clone(),
            heard,
        }
    }

    /// Two first-LISTEN results in one batch (a definition replaced right
    /// after, on the same store, whose own finds it taken): the earlier
    /// one's catch-up still runs.
    #[tokio::test]
    async fn a_catch_up_heard_is_kept_when_another_follows_in_the_batch() {
        let source = Arc::new(crate::registry::tests::on_demand_test_source(
            "od_heard_twice",
            "c",
            &["parks"],
        ));
        source.store.lock().await.put_tile(5, 1, 1, b"old").unwrap();
        let registry = Arc::new(Registry::new());
        registry.insert(source.clone());
        let config = Arc::new(crate::admin::tests::offline_config());
        let reader = PostgisReader::lazy(&config.database).unwrap();
        let workers = Workers::new(config, reader, UpdateOutputs::default(), None);
        // Queued before the worker runs: one batch
        let failed = Heard::Failed(anyhow::anyhow!("more than 10000 tiles were rendered"));
        workers.send(
            &registry,
            "od_heard_twice",
            Job::Heard(told(&source, failed)),
        );
        workers.send(
            &registry,
            "od_heard_twice",
            Job::Heard(told(&source, Heard::Before)),
        );
        let mut gone = false;
        for _ in 0..100 {
            if tile(&source).await.is_none() {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(gone, "no catch-up dropped the rendered tile");
        source.retire();
    }

    /// An on-demand source widens `bounds` once at a time, however many
    /// reconnects ask (the newest replaces an older one, which may have
    /// read the extent before the newest outage), and gives up after
    /// `WIDEN_ATTEMPTS` against a database that stays unreachable.
    #[tokio::test(start_paused = true)]
    async fn a_source_widens_once_at_a_time_and_gives_up() {
        let source = Arc::new(crate::registry::tests::test_source(
            "od_widen",
            "c",
            &["parks"],
        ));
        let config = Arc::new(crate::admin::tests::offline_config());
        let reader = offline_reader(&config);
        let shared = Workers::new(config, reader, UpdateOutputs::default(), None)
            .shared
            .clone();
        let alone = Arc::strong_count(&source);
        let mut catchup = Catchup::default();
        for _ in 0..3 {
            drop_rendered(&shared, &source, &mut catchup).await.unwrap();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            Arc::strong_count(&source),
            alone + 1,
            "more than one widening running"
        );
        // The clock is paused, the refused connections are real: let both run.
        for _ in 0..2000 {
            if catchup.widening.as_ref().unwrap().is_finished() {
                break;
            }
            tokio::task::spawn_blocking(|| std::thread::sleep(std::time::Duration::from_millis(1)))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
        assert!(
            catchup.widening.as_ref().unwrap().is_finished(),
            "the widening never gives up"
        );
        assert_eq!(Arc::strong_count(&source), alone);
    }

    /// Publishing after a catch-up runs with the store unlocked: an upload
    /// can take minutes, and tile reads and updates wait on that lock.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_catch_up_publishes_without_the_store_lock() {
        let source = crate::registry::tests::test_source("cu_publish", "c", &["parks"]);
        let dir = std::env::temp_dir().join(format!("tilefeed-cu-publish-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let started = dir.join("started");
        let outputs = UpdateOutputs {
            publisher: Some(Arc::new(StoragePublisher::Command {
                command: format!("touch '{}'; sleep 2", started.display()),
            })),
            ..Default::default()
        };
        let config = Arc::new(crate::admin::tests::offline_config());
        let reader = PostgisReader::lazy(&config.database).unwrap();
        let shared = Workers::new(config, reader, outputs, None).shared.clone();
        let publishing = async {
            caught_up(
                &shared,
                &source,
                CatchupKind::Redraw,
                0,
                std::time::Instant::now(),
            )
            .await
        };
        let probe = async {
            for _ in 0..200 {
                if started.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(started.exists(), "the publish command never ran");
            source.store.try_lock().is_ok()
        };
        let ((), unlocked) = tokio::join!(publishing, probe);
        assert!(unlocked, "the store stayed locked while publishing");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A drop that fails (the store refuses the delete) is tried again by
    /// the source's catch-up: rendered tiles left behind would be served
    /// again once the cache misses.
    #[tokio::test]
    async fn a_failed_drop_is_tried_again() {
        let base = crate::registry::tests::test_source("od_drop_again", "c", &["parks"]);
        let mut config = base.config.clone();
        config.generation_backend = crate::config::GenerationBackend::OnDemand;
        let registry = Registry::new();
        registry.insert(Arc::new(LiveSource::new(crate::registry::SourceParts {
            config,
            store: base.store.clone(),
            reader: base.reader.clone(),
            pool: None,
            origin: Origin::Admin,
            channel: "c".to_string(),
            render_timeout: None,
        })));
        base.store
            .lock()
            .await
            .conn()
            .execute_batch("DROP TABLE tiles")
            .unwrap();
        let config = Arc::new(crate::admin::tests::offline_config());
        let reader = PostgisReader::lazy(&config.database).unwrap();
        let shared = Workers::new(config, reader, UpdateOutputs::default(), None)
            .shared
            .clone();
        let mut catchup = Catchup::default();
        start_catch_up(&shared, &registry, "od_drop_again", &mut catchup, true).await;
        assert!(catchup.retry_at.is_some(), "not tried again");
        assert_eq!(catchup.failures, 1);
    }

    /// A config source (as the config file's are) over `base`'s store and
    /// unreachable database.
    fn config_source(base: &LiveSource) -> Arc<LiveSource> {
        Arc::new(LiveSource::new(crate::registry::SourceParts {
            config: base.config.clone(),
            store: base.store.clone(),
            reader: base.reader.clone(),
            pool: None,
            origin: Origin::Config,
            channel: "c".to_string(),
            render_timeout: None,
        }))
    }

    /// A worker that is busy (a batch, a retry's wait) never holds the
    /// regeneration slot every source shares: its wait for it is dropped
    /// when other work comes first, so the slot goes to a source that can
    /// use it, and it asks again once idle.
    #[tokio::test]
    async fn a_busy_source_never_sits_on_the_regeneration_slot() {
        use futures_util::FutureExt;
        let slot = Arc::new(tokio::sync::Semaphore::new(1));
        let regenerating = slot.clone().acquire_owned().await.unwrap();
        let mut a = Catchup::default();
        a.queue();
        // Idle: A waits for its turn; then a batch arrives first.
        assert!(a.next(&slot).now_or_never().is_none());
        // The other source's regeneration ends while A applies the batch.
        drop(regenerating);
        let b = slot.clone().try_acquire_owned();
        assert!(b.is_ok(), "the slot went to a worker that is busy");
        drop(b);
        // Idle again, A gets its turn.
        assert!(matches!(
            a.next(&slot).now_or_never(),
            Some(Step::Regenerate(_))
        ));
        assert!(!a.wants_turn);
    }

    /// A `watch_files` regeneration swapped in during a catch-up's covers
    /// it when it started reading after the catch-up was asked for; an
    /// older one, or one that didn't say, is regenerated over.
    #[tokio::test]
    async fn a_watched_regeneration_after_the_reconnect_covers_the_catch_up() {
        let source = crate::registry::tests::test_source("rg_covered", "c", &["parks"]);
        let scratch = scratch_of(&source);
        let other = format!("{}.regen", source.config.mbtiles_path);
        drop(MbtilesStore::create(&other).unwrap());
        let replace = |read: Option<std::time::Instant>| {
            let store = source.store.try_lock().unwrap();
            store.replace_contents_from(&other).unwrap();
            if let Some(read) = read {
                store.note_replacement_read_since(read);
            }
            store.replacement_count() - 1
        };
        let asked = std::time::Instant::now();
        let before = asked - Duration::from_secs(1);
        let after = asked + Duration::from_millis(1);
        for (read, want) in [
            (Some(after), Swap::Covered),
            (Some(asked), Swap::Covered),
            (Some(before), Swap::Stale),
            (None, Swap::Stale),
        ] {
            let replacements = replace(read);
            assert_eq!(
                swap_in(&source, &scratch, replacements, Some(asked))
                    .await
                    .unwrap(),
                want,
                "read since {read:?}"
            );
        }
        let replacements = replace(Some(after));
        assert_eq!(
            swap_in(&source, &scratch, replacements, None)
                .await
                .unwrap(),
            Swap::Stale,
            "no request time"
        );
        MbtilesStore::remove_files(&scratch);
        MbtilesStore::remove_files(&other);
    }

    /// Falling back to redrawing doesn't stick: the next reconnect tries
    /// regenerating again.
    #[tokio::test]
    async fn a_reconnect_regenerates_again_after_a_fallback() {
        let base = crate::registry::tests::test_source("rg_fallback", "c", &["parks"]);
        let registry = Registry::new();
        registry.insert(config_source(&base));
        let config = Arc::new(crate::admin::tests::offline_config());
        let reader = PostgisReader::lazy(&config.database).unwrap();
        let shared = Workers::new(config, reader, UpdateOutputs::default(), None)
            .shared
            .clone();
        let mut catchup = Catchup {
            failures: REGENERATE_ATTEMPTS,
            ..Default::default()
        };
        start_catch_up(&shared, &registry, "rg_fallback", &mut catchup, false).await;
        assert!(catchup.redraw.is_some(), "a retry falls back");
        start_catch_up(&shared, &registry, "rg_fallback", &mut catchup, true).await;
        assert!(catchup.wants_turn, "a reconnect still only redraws");
        assert!(catchup.redraw.is_none());
        clear_pending_catchup(&base.config);
    }

    /// Updates held through a regeneration are applied a chunk at a time,
    /// and a chunk given up on (after the usual retries) is caught up
    /// again from the database, never dropped: the regenerated file
    /// doesn't have them.
    #[tokio::test(start_paused = true)]
    async fn held_updates_go_in_chunks_and_are_never_given_up() {
        let base = crate::registry::tests::test_source("held_chunks", "c", &["parks"]);
        let registry = Arc::new(Registry::new());
        registry.insert(config_source(&base));
        let config = Arc::new(crate::admin::tests::offline_config());
        let reader = offline_reader(&config);
        let shared = Workers::new(config, reader, UpdateOutputs::default(), None)
            .shared
            .clone();
        let held = 2 * BACKLOG_CHUNK + BACKLOG_CHUNK / 2;
        let catchup = Catchup {
            backlog: (0..held as i64)
                .map(|id| event("parks", id, None))
                .collect(),
            ..Default::default()
        };
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let worker = tokio::spawn(source_worker_with(
            shared,
            registry,
            "held_chunks".to_string(),
            rx,
            catchup,
        ));
        let m = metrics();
        let regenerations = || m.generate_total.with(&["held_chunks", "failure"]).get();
        for _ in 0..600 {
            if regenerations() > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(regenerations() > 0, "given up on without a catch-up");
        assert_eq!(
            m.update_batches.with(&["held_chunks"]).get(),
            3 * (1 + UPDATE_RETRIES as u64),
            "three chunks, each tried and retried"
        );
        drop(tx);
        tokio::time::timeout(Duration::from_secs(600), worker)
            .await
            .expect("the worker stops")
            .unwrap();
    }

    /// `event`, counted in `status`.
    fn heard(status: &crate::status::SourceStatus, layer: &str, id: i64) -> UpdateEvent {
        event(layer, id, None).counted(status.heard())
    }

    /// Wait (on the paused clock) until `done`.
    async fn until(mut done: impl FnMut() -> bool, what: &str) {
        for _ in 0..6000 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("never {what}");
    }

    /// A batch that keeps failing is pending while it is retried, and stops
    /// counting once it is given up on.
    #[tokio::test(start_paused = true)]
    async fn a_failed_batch_stops_counting_once_given_up() {
        let source = Arc::new(crate::registry::tests::test_source(
            "st_fail",
            "c",
            &["parks"],
        ));
        let registry = Arc::new(Registry::new());
        registry.insert(source.clone());
        let config = Arc::new(crate::admin::tests::offline_config());
        let reader = offline_reader(&config);
        let shared = Workers::new(config, reader, UpdateOutputs::default(), None)
            .shared
            .clone();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        for id in 1..=2 {
            tx.send(Job::Update(heard(&source.status, "parks", id)))
                .unwrap();
        }
        assert_eq!(source.status.pending(), 2);
        let worker = tokio::spawn(source_worker(shared, registry, "st_fail".to_string(), rx));
        let failures = || {
            source
                .stats
                .update_failures
                .load(std::sync::atomic::Ordering::Relaxed)
        };
        until(|| failures() >= 1, "failed").await;
        assert_eq!(source.status.pending(), 2, "pending while retried");
        until(|| source.status.pending() == 0, "given up on").await;
        assert_eq!(failures(), 1 + u64::from(UPDATE_RETRIES));
        let view = source.status.view();
        assert_eq!(view.last_update_at, None, "nothing was drawn");
        assert!(view.last_change_at.is_some());
        drop(tx);
        worker.await.unwrap();
    }

    /// Updates held during a regeneration and given up on are read by the
    /// catch-up that follows: they count until it is done, not before.
    #[tokio::test(start_paused = true)]
    async fn held_updates_given_up_count_until_the_catch_up_reads_them() {
        let base = crate::registry::tests::test_source("st_owed", "c", &["parks"]);
        let source = config_source(&base);
        let registry = Arc::new(Registry::new());
        registry.insert(source.clone());
        let config = Arc::new(crate::admin::tests::offline_config());
        let reader = offline_reader(&config);
        let shared = Workers::new(config, reader, UpdateOutputs::default(), None)
            .shared
            .clone();
        let catchup = Catchup {
            backlog: (0..3)
                .map(|id| heard(&source.status, "parks", id))
                .collect(),
            ..Default::default()
        };
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let worker = tokio::spawn(source_worker_with(
            shared,
            registry,
            "st_owed".to_string(),
            rx,
            catchup,
        ));
        let m = metrics();
        let regenerations = || m.generate_total.with(&["st_owed", "failure"]).get();
        until(|| regenerations() > 0, "caught up again").await;
        assert_eq!(source.status.pending(), 3, "still owed");
        assert_eq!(source.status.state(), crate::status::State::CatchingUp);
        // The worker stops (its source removed): nothing is pending any more.
        drop(tx);
        worker.await.unwrap();
        assert_eq!(source.status.pending(), 0);
    }

    /// A catch-up lets go of what it owes only once it owes nothing more.
    #[tokio::test]
    async fn a_catch_up_releases_what_it_let_go_once_settled() {
        let source = crate::registry::tests::test_source("st_settle", "c", &["parks"]);
        let registry = Registry::new();
        let source = Arc::new(source);
        registry.insert(source.clone());
        let shared = offline_shared(UpdateOutputs::default());
        let mut catchup = Catchup {
            redraw: Some(Redraw::new(source.version)),
            ..Default::default()
        };
        catchup.owed.absorb(source.status.heard());
        catchup.owed.absorb(source.status.heard());
        settle(&shared, &registry, "st_settle", &mut catchup).await;
        assert_eq!(source.status.pending(), 2, "a redraw is still owed");
        catchup.redraw = None;
        settle(&shared, &registry, "st_settle", &mut catchup).await;
        assert_eq!(source.status.pending(), 0);
    }

    /// Low-zoom changes held back keep their notifications counted until
    /// they are flushed or given up on.
    #[test]
    fn held_low_zooms_count_their_notifications() {
        let status = crate::status::SourceStatus::new();
        let batch = [heard(&status, "parks", 1), heard(&status, "parks", 2)];
        let area = crate::events::ChangedArea {
            bbox: [1.0, 2.0, 3.0, 4.0],
            min_zoom: 0,
            max_zoom: 4,
        };
        let mut low = LowZooms::default();
        let [mut one, two] = batch;
        let pending = std::mem::take(&mut one.pending);
        low.add(
            vec![area],
            std::slice::from_ref(&one),
            Duration::from_secs(1),
            pending,
        );
        drop((one, two));
        assert_eq!(status.pending(), 1, "the one with low zooms waits");
        low = LowZooms::default();
        assert_eq!(status.pending(), 0);
        drop(low);
    }

    /// Shared state of a worker over the offline config, with `outputs`.
    fn offline_shared(outputs: UpdateOutputs) -> Arc<WorkerShared> {
        let config = Arc::new(crate::admin::tests::offline_config());
        let reader = PostgisReader::lazy(&config.database).unwrap();
        Workers::new(config, reader, outputs, None).shared.clone()
    }

    /// A catch-up whose marker is written, owing `held` updates.
    fn marked_with(source: &LiveSource, held: usize) -> Catchup {
        std::fs::write(pending_marker(&source.config), b"").unwrap();
        Catchup {
            backlog: (0..held as i64)
                .map(|id| event("parks", id, None))
                .collect(),
            marked: true,
            ..Default::default()
        }
    }

    fn marker_exists(source: &LiveSource) -> bool {
        std::path::Path::new(&pending_marker(&source.config)).exists()
    }

    /// A catch-up still queued when the shutdown comes isn't run, but it is
    /// owed: its marker is written for the next start.
    #[tokio::test]
    async fn a_catch_up_queued_at_shutdown_is_owed_to_the_next_start() {
        let base = crate::registry::tests::test_source("cu_stop", "c", &["parks"]);
        let registry = Arc::new(Registry::new());
        registry.insert(config_source(&base));
        let config = Arc::new(crate::admin::tests::offline_config());
        let reader = PostgisReader::lazy(&config.database).unwrap();
        let (_stop, stopped) = tokio::sync::watch::channel(true);
        let shared = Workers::new(config, reader, UpdateOutputs::default(), Some(stopped))
            .shared
            .clone();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(Job::CatchUp).unwrap();
        tokio::time::timeout(
            Duration::from_secs(5),
            source_worker(shared, registry, "cu_stop".into(), rx),
        )
        .await
        .expect("the worker stops");
        assert!(marker_exists(&base), "the catch-up was dropped");
    }

    /// Held updates that fail to apply at shutdown are still owed: the
    /// marker stays for the next start.
    #[tokio::test]
    async fn held_updates_failing_at_shutdown_keep_the_marker() {
        let base = crate::registry::tests::test_source("held_stop", "c", &["parks"]);
        let registry = Registry::new();
        registry.insert(config_source(&base));
        let shared = offline_shared(UpdateOutputs::default());
        let mut catchup = marked_with(&base, 10);
        let mut low = LowZooms::default();
        apply_before_shutdown(
            &shared,
            &registry,
            "held_stop",
            &mut Vec::new(),
            &mut catchup,
            &mut low,
        )
        .await;
        assert_eq!(catchup.backlog.len(), 10, "the failed chunk is gone");
        settle(&shared, &registry, "held_stop", &mut catchup).await;
        assert!(marker_exists(&base), "marker removed with updates owed");
        clear_pending_catchup(&base.config);
    }

    /// While a held chunk waits to be retried, it is still owed: the marker
    /// stays (a kill during the backoff would otherwise lose it).
    #[tokio::test]
    async fn the_marker_stays_while_a_held_chunk_is_retried() {
        let base = crate::registry::tests::test_source("held_retry", "c", &["parks"]);
        let registry = Arc::new(Registry::new());
        registry.insert(config_source(&base));
        let shared = offline_shared(UpdateOutputs::default());
        let catchup = marked_with(&base, 10);
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let worker = tokio::spawn(source_worker_with(
            shared,
            registry,
            "held_retry".to_string(),
            rx,
            catchup,
        ));
        let batches = || metrics().update_batches.with(&["held_retry"]).get();
        // Past the first backoff: the worker went round its loop.
        for _ in 0..500 {
            if batches() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(batches() >= 2, "never retried");
        assert!(marker_exists(&base), "marker removed during the retry");
        worker.abort();
        clear_pending_catchup(&base.config);
    }

    /// The catch-up is told (published, `generate_complete`) only once its
    /// held updates are in, so the published file has them.
    #[tokio::test]
    async fn a_catch_up_is_told_once_its_held_updates_are_in() {
        let base = crate::registry::tests::test_source("told_once", "c", &["parks"]);
        let registry = Registry::new();
        registry.insert(config_source(&base));
        let bus = crate::events::create_event_bus();
        let mut rx = bus.subscribe();
        let shared = offline_shared(UpdateOutputs {
            event_tx: Some(bus),
            ..Default::default()
        });
        let mut catchup = marked_with(&base, 3);
        catchup.finished(Done {
            kind: CatchupKind::Regenerate,
            tiles: 0,
            started: std::time::Instant::now(),
        });
        settle(&shared, &registry, "told_once", &mut catchup).await;
        assert!(
            rx.try_recv().is_err(),
            "told before its held updates are in"
        );
        assert!(marker_exists(&base));
        catchup.backlog.clear();
        settle(&shared, &registry, "told_once", &mut catchup).await;
        assert!(matches!(
            rx.try_recv().unwrap().event,
            crate::events::TileEvent::GenerateComplete { .. }
        ));
        assert!(!marker_exists(&base));
    }

    /// A reconnect during a regeneration counts as one: it is newer than a
    /// watched file's regeneration that started before it, gives
    /// regenerating its attempts back, and marks the source.
    #[tokio::test]
    async fn a_reconnect_during_a_regeneration_is_recorded() {
        let base = crate::registry::tests::test_source("rg_again", "c", &["parks"]);
        clear_pending_catchup(&base.config);
        let registry = Registry::new();
        registry.insert(config_source(&base));
        let shared = offline_shared(UpdateOutputs::default());
        let first = std::time::Instant::now();
        let mut catchup = Catchup {
            failures: 2,
            requested: Some(first),
            ..Default::default()
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let turn = shared.regenerations.clone().acquire_owned().await.unwrap();
        // The generation waits until the reconnect has been taken in: the
        // order is the test's, not the database connection's.
        let gate = test::hold_next_generation_start("rg_again");
        let reconnect = async {
            gate.started.notified().await;
            tx.send(Job::CatchUp).unwrap();
            // Taken in once it marked the source; give up waiting after 2s
            // (then the assertions below say what is missing).
            for _ in 0..200 {
                if marker_exists(&base) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            gate.go.notify_one();
        };
        let mut widening = None;
        let mut syncs = Vec::new();
        let regeneration = regenerate(
            &shared,
            &registry,
            "rg_again",
            &mut catchup,
            &mut rx,
            &mut widening,
            turn,
            &mut syncs,
        );
        tokio::join!(regeneration, reconnect);
        assert!(
            catchup.requested > Some(first),
            "the reconnect wasn't recorded"
        );
        assert_eq!(
            catchup.failures, 1,
            "attempts not given back (this one failed)"
        );
        assert!(marker_exists(&base), "not marked");
        clear_pending_catchup(&base.config);
    }

    /// Updates a regeneration let go (more than it could hold) changed rows
    /// until it ended: only a watched file's regeneration that reads after
    /// that covers the catch-up, not one that started after the reconnect.
    /// The swap is noted as a catch-up write.
    #[tokio::test]
    async fn updates_let_go_move_what_the_catch_up_must_cover() {
        let base = crate::registry::tests::test_source("rg_let_go", "c", &["parks"]);
        let registry = Registry::new();
        registry.insert(config_source(&base));
        let shared = offline_shared(UpdateOutputs::default());
        let first = std::time::Instant::now();
        let mut catchup = Catchup {
            requested: Some(first),
            ..Default::default()
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let arrived = HELD_LIMIT + 1;
        for id in 0..arrived as i64 {
            tx.send(Job::Update(event("parks", id, None))).unwrap();
        }
        let sent = std::time::Instant::now();
        let turn = shared.regenerations.clone().acquire_owned().await.unwrap();
        let gate = test::hold_next_generation_start("rg_let_go");
        test::fake_next_generation("rg_let_go");
        let held = || metrics().catchup_held_updates.with(&["rg_let_go"]).get();
        let all_held = async {
            gate.started.notified().await;
            for _ in 0..500 {
                if held() == arrived as i64 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(held(), arrived as i64, "not all taken in");
            gate.go.notify_one();
        };
        let mut widening = None;
        let mut syncs = Vec::new();
        let regeneration = regenerate(
            &shared,
            &registry,
            "rg_let_go",
            &mut catchup,
            &mut rx,
            &mut widening,
            turn,
            &mut syncs,
        );
        tokio::join!(regeneration, all_held);
        assert_eq!(catchup.overflows, 1, "didn't overflow");
        assert!(catchup.wants_turn, "not regenerating again");
        assert!(
            catchup.requested >= Some(sent),
            "a read from before the let-go rows still covers it"
        );
        assert_eq!(base.store.lock().await.catch_up_writes(), 1);
    }

    /// A first-LISTEN result for an on-demand definition that replaced a
    /// regenerating one reaches the successor once the regeneration ends: a
    /// `Failed` still starts its catch-up.
    #[tokio::test]
    async fn a_heard_during_a_regeneration_reaches_the_successor() {
        let base = crate::registry::tests::test_source("rg_heard", "c", &["parks"]);
        let registry = Registry::new();
        registry.insert(config_source(&base));
        let shared = offline_shared(UpdateOutputs::default());
        let mut catchup = Catchup {
            requested: Some(std::time::Instant::now()),
            ..Default::default()
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let turn = shared.regenerations.clone().acquire_owned().await.unwrap();
        let gate = test::hold_next_generation_start("rg_heard");
        test::fake_next_generation("rg_heard");
        let successor = Arc::new(crate::registry::tests::on_demand_test_source(
            "rg_heard",
            "c",
            &["parks"],
        ));
        successor
            .store
            .lock()
            .await
            .put_tile(5, 1, 1, b"rendered before LISTEN")
            .unwrap();
        let replaced = async {
            gate.started.notified().await;
            registry.insert(successor.clone());
            let failed = Heard::Failed(anyhow::anyhow!("more than 10000 tiles were rendered"));
            tx.send(Job::Heard(told(&successor, failed))).unwrap();
            // Taken in by the regeneration before it goes on
            tokio::time::sleep(Duration::from_millis(100)).await;
            gate.go.notify_one();
        };
        let mut widening = None;
        let mut syncs = Vec::new();
        let regeneration = regenerate(
            &shared,
            &registry,
            "rg_heard",
            &mut catchup,
            &mut rx,
            &mut widening,
            turn,
            &mut syncs,
        );
        tokio::join!(regeneration, replaced);
        assert_eq!(
            tile(&successor).await,
            None,
            "the successor didn't catch up"
        );
        successor.retire();
    }

    /// A catch-up started again (a retry, held updates given up on, a
    /// replaced source) is only covered by a read from then on.
    #[tokio::test]
    async fn a_catch_up_started_again_covers_what_changed_until_then() {
        let base = crate::registry::tests::test_source("rg_again_cover", "c", &["parks"]);
        let registry = Registry::new();
        registry.insert(config_source(&base));
        let shared = offline_shared(UpdateOutputs::default());
        let first = std::time::Instant::now();
        let mut catchup = Catchup {
            requested: Some(first),
            ..Default::default()
        };
        std::thread::sleep(Duration::from_millis(2));
        let later = std::time::Instant::now();
        start_catch_up(&shared, &registry, "rg_again_cover", &mut catchup, false).await;
        assert!(catchup.wants_turn);
        assert!(
            catchup.requested >= Some(later),
            "a read from before the restart still covers it"
        );
    }

    /// A redraw page is noted as a catch-up write before it is written, so
    /// a watched file's regeneration doesn't swap over it.
    #[tokio::test]
    async fn a_redraw_page_is_a_catch_up_write() {
        let source = crate::registry::tests::test_source("rd_noted", "c", &["parks"]);
        source.store.lock().await.put_tile(3, 1, 1, b"old").unwrap();
        let shared = offline_shared(UpdateOutputs::default());
        let registry = Registry::new();
        registry.insert(Arc::new(source));
        let source = registry.get("rd_noted").unwrap();
        let mut catchup = Catchup {
            redraw: Some(Redraw::new(source.version)),
            ..Default::default()
        };
        redraw_page(&shared, &registry, "rd_noted", &mut catchup).await;
        assert_eq!(source.store.lock().await.catch_up_writes(), 1);
        source.retire();
    }

    /// Another tilefeed serving the same config holds the scratch file: a
    /// catch-up neither removes it nor generates into it, and tries again
    /// later without counting a failure.
    #[tokio::test]
    async fn a_catch_up_leaves_a_scratch_another_process_holds() {
        let base = crate::registry::tests::test_source("rg_locked", "c", &["parks"]);
        let registry = Registry::new();
        registry.insert(config_source(&base));
        let shared = offline_shared(UpdateOutputs::default());
        let scratch = scratch_of(&base);
        let theirs = crate::filewatch::lock_scratch(&scratch).unwrap().unwrap();
        let mut catchup = Catchup::default();
        let (_tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let turn = shared.regenerations.clone().acquire_owned().await.unwrap();
        let mut syncs = Vec::new();
        regenerate(
            &shared,
            &registry,
            "rg_locked",
            &mut catchup,
            &mut rx,
            &mut None,
            turn,
            &mut syncs,
        )
        .await;
        assert!(
            std::path::Path::new(&scratch).exists(),
            "removed under its holder"
        );
        assert!(catchup.retry_at.is_some(), "never tried again");
        assert_eq!(catchup.failures, 0, "counted as a failure");
        // Startup leaves it too.
        crate::filewatch::remove_stale_scratch(&base.config);
        assert!(
            std::path::Path::new(&scratch).exists(),
            "startup removed it"
        );
        drop(theirs);
        crate::filewatch::remove_stale_scratch(&base.config);
        assert!(!std::path::Path::new(&scratch).exists());
    }

    /// A source that keeps overflowing gets more room each time, up to a
    /// bound, and its full room back once a regeneration held everything.
    #[test]
    fn a_regeneration_that_overflowed_holds_more_next_time() {
        let mut catchup = Catchup::default();
        assert_eq!(catchup.held_limit(), HELD_LIMIT);
        catchup.overflows = 1;
        assert_eq!(catchup.held_limit(), 2 * HELD_LIMIT);
        catchup.overflows = 40;
        assert_eq!(catchup.held_limit(), HELD_LIMIT_MAX);
    }

    /// A redraw step that keeps failing gives up after `UPDATE_RETRIES`,
    /// listing included (it has no page to move past).
    #[test]
    fn a_redraw_step_gives_up_after_its_retries() {
        let source = crate::registry::tests::test_source("rd_give_up", "c", &["parks"]);
        let mut redraw = Redraw::new(source.version);
        let e = anyhow::anyhow!("no");
        for _ in 0..UPDATE_RETRIES {
            assert_eq!(redraw_failed(&mut redraw, &source, &e), Retry::Later);
            assert!(redraw.not_before.is_some());
        }
        assert_eq!(redraw_failed(&mut redraw, &source, &e), Retry::GiveUp);
        assert_eq!(redraw.failures, 0, "the next step starts afresh");
    }

    /// A listing that keeps failing ends the redraw instead of trying forever.
    #[tokio::test]
    async fn a_redraw_whose_listing_keeps_failing_ends() {
        let source = crate::registry::tests::test_source("rd_list", "c", &["parks"]);
        source
            .store
            .lock()
            .await
            .conn()
            .execute_batch("DROP TABLE tiles")
            .unwrap();
        let config = Arc::new(crate::admin::tests::offline_config());
        let reader = PostgisReader::lazy(&config.database).unwrap();
        let shared = Workers::new(config, reader, UpdateOutputs::default(), None)
            .shared
            .clone();
        let registry = Registry::new();
        registry.insert(Arc::new(source));
        let mut catchup = Catchup {
            redraw: Some(Redraw::new(registry.get("rd_list").unwrap().version)),
            ..Default::default()
        };
        for _ in 0..=UPDATE_RETRIES {
            assert!(catchup.redraw.is_some());
            redraw_page(&shared, &registry, "rd_list", &mut catchup).await;
        }
        assert!(catchup.redraw.is_none(), "still redrawing");
        assert!(
            catchup.retry_at.is_some(),
            "the catch-up given up is never tried again"
        );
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
        assert_eq!(event.feature_id.as_deref(), Some("42"));
        assert!(event.old_bounds.is_none());
    }

    #[test]
    fn test_parse_notification_json_with_old_bounds() {
        let payload = r#"{"layer": "roads", "id": 7, "old_bounds": {"min_lon": -0.5, "min_lat": 51.0, "max_lon": 0.5, "max_lat": 52.0}}"#;
        let event = parse_notification(payload).unwrap();
        assert_eq!(event.layer_name, "roads");
        assert_eq!(event.feature_id.as_deref(), Some("7"));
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
        assert_eq!(event.feature_id.as_deref(), Some("123"));
        assert!(event.old_bounds.is_none());
    }

    #[test]
    fn test_parse_notification_simple_negative_id() {
        let event = parse_notification("layer:-1").unwrap();
        assert_eq!(event.feature_id.as_deref(), Some("-1"));
    }

    #[test]
    fn test_parse_notification_invalid_format() {
        let result = parse_notification("no_colon_here");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_notification_simple_text_id() {
        // Any id text: the layer's id column decides what it must be.
        let event = parse_notification("layer:not_a_number").unwrap();
        assert_eq!(event.feature_id.as_deref(), Some("not_a_number"));
        let event = parse_notification("layer:a:b").unwrap();
        assert_eq!(event.layer_name, "layer");
        assert_eq!(event.feature_id.as_deref(), Some("a:b"));
    }

    #[test]
    fn test_parse_notification_json_string_ids_round_trip() {
        // uuids and text ids come as JSON strings, whatever they hold.
        for id in [
            "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11",
            r#"it's "quoted", back\slashed"#,
            "ünïcødé 東京 🗺",
            "",
            "42",
        ] {
            let payload = serde_json::json!({"layer": "t", "id": id, "op": "update"}).to_string();
            let event = parse_notification(&payload).unwrap();
            assert_eq!(event.feature_id.as_deref(), Some(id), "{payload}");
        }
    }

    #[test]
    fn test_parse_notification_json_null_id_keeps_old_bounds() {
        // A row with a NULL id: nothing to look up, but its old place is
        // still redrawn.
        let payload = r#"{"layer": "t", "id": null, "old_bounds": {"min_lon": 1, "min_lat": 2, "max_lon": 3, "max_lat": 4}}"#;
        let event = parse_notification(payload).unwrap();
        assert_eq!(event.feature_id, None);
        assert!(event.old_bounds.is_some());
    }

    #[test]
    fn test_parse_notification_json_other_ids_are_rejected() {
        for payload in [
            r#"{"layer": "t", "id": {"a": 1}}"#,
            r#"{"layer": "t", "id": [1]}"#,
            r#"{"layer": "t", "id": true}"#,
        ] {
            assert!(parse_notification(payload).is_err(), "{payload}");
        }
        // A decimal number is kept as written (a numeric id column).
        let event = parse_notification(r#"{"layer": "t", "id": 1.5}"#).unwrap();
        assert_eq!(event.feature_id.as_deref(), Some("1.5"));
    }

    #[test]
    fn sync_notifications_carry_a_plain_token() {
        assert_eq!(
            parse_sync(r#"{"sync": "deploy-42:a.b_c"}"#),
            Some(Ok("deploy-42:a.b_c".to_string()))
        );
        for payload in [
            r#"{"sync": ""}"#,
            r#"{"sync": "two words"}"#,
            r#"{"sync": "naïve"}"#,
            r#"{"sync": 7}"#,
            r#"{"sync": null}"#,
        ] {
            assert!(matches!(parse_sync(payload), Some(Err(_))), "{payload}");
        }
        let long = format!(r#"{{"sync": "{}"}}"#, "a".repeat(SYNC_TOKEN_MAX + 1));
        assert!(matches!(parse_sync(&long), Some(Err(_))));
        let longest = format!(r#"{{"sync": "{}"}}"#, "a".repeat(SYNC_TOKEN_MAX));
        assert!(matches!(parse_sync(&longest), Some(Ok(_))));
        // Anything else is an update (or not a notification at all).
        for payload in [
            r#"{"layer": "sync", "id": 1}"#,
            r#"{"layer": "t", "id": 1, "sync": "a row's sync column"}"#,
            r#"{"layer": "t", "id": 1, "note": "\"sync\" in a value"}"#,
            "sync:1",
            r#"["sync"]"#,
        ] {
            assert_eq!(parse_sync(payload), None, "{payload}");
        }
    }

    /// A sync waits for a failed batch's retry and a catch-up; once nothing
    /// is left it is reached, complete unless the tiles missed a change.
    #[tokio::test]
    async fn syncs_wait_for_what_came_before_them() {
        let base = crate::registry::tests::test_source("sync_wait", "c", &["parks"]);
        let registry = Registry::new();
        registry.insert(config_source(&base));
        let shared = offline_shared(UpdateOutputs::default());
        let synced = || status_of_source(&registry, "sync_wait").last_sync;
        let mut low = LowZooms::default();
        let sync = |token: &str| SyncJob {
            token: token.to_string(),
            store: base.store.clone(),
        };
        let mut syncs = vec![sync("a")];

        let retry = vec![event("parks", 1, None)];
        reach_syncs(
            &shared,
            &registry,
            "sync_wait",
            &mut syncs,
            &retry,
            &Catchup::default(),
            &mut low,
        )
        .await;
        assert_eq!(synced(), None, "reached with a retry owed");
        let catchup = marked_with(&base, 1);
        reach_syncs(
            &shared,
            &registry,
            "sync_wait",
            &mut syncs,
            &[],
            &catchup,
            &mut low,
        )
        .await;
        assert_eq!(synced(), None, "reached with a catch-up owed");

        reach_syncs(
            &shared,
            &registry,
            "sync_wait",
            &mut syncs,
            &[],
            &Catchup::default(),
            &mut low,
        )
        .await;
        let reached = synced().expect("reached");
        assert_eq!((reached.token.as_str(), reached.complete), ("a", true));
        assert!(syncs.is_empty());

        base.store.lock().await.note_missed();
        syncs.push(sync("b"));
        reach_syncs(
            &shared,
            &registry,
            "sync_wait",
            &mut syncs,
            &[],
            &Catchup::default(),
            &mut low,
        )
        .await;
        let reached = synced().expect("reached");
        assert_eq!((reached.token.as_str(), reached.complete), ("b", false));

        // Heard for other tiles than the source has when it is reached.
        let other = crate::registry::tests::test_source("sync_other", "c", &["parks"]);
        let registry = Registry::new();
        registry.insert(config_source(&other));
        let mut syncs = vec![sync("c")];
        reach_syncs(
            &shared,
            &registry,
            "sync_other",
            &mut syncs,
            &[],
            &Catchup::default(),
            &mut low,
        )
        .await;
        let reached = status_of_source(&registry, "sync_other")
            .last_sync
            .expect("reached");
        assert_eq!((reached.token.as_str(), reached.complete), ("c", false));
    }

    fn status_of_source(registry: &Registry, name: &str) -> crate::status::StatusView {
        registry.get(name).unwrap().status.view()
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
        assert_eq!(event.feature_id.as_deref(), Some("9999999999"));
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
