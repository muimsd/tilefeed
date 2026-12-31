//! The sources a running process serves, by name.
//!
//! Every request, notification and admin call resolves its source here.
//! Entries are `Arc`s swapped whole: replacing a source puts a new
//! [`LiveSource`] in the map, so a request that resolved the old one finishes
//! on it while new requests get the new one, and other sources are never
//! touched. A replaced or removed source is *retired*: what it renders or
//! reads from then on is still served to the request that asked, but neither
//! stored nor cached, so nothing drawn from an old definition outlives it.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock};
use std::time::{Duration, SystemTime};

use tokio::sync::{watch, Mutex, Semaphore};

use crate::config::SourceConfig;
use crate::mbtiles::MbtilesStore;
use crate::pools::SharedPool;
use crate::postgis::PostgisReader;
use crate::status::SourceStatus;

/// Where a source was defined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// A `[[sources]]` entry of the config file.
    Config,
    /// `PUT /admin/sources/{id}`.
    Admin,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Origin::Config => "config",
            Origin::Admin => "admin",
        }
    }
}

/// Every definition of a source gets a new version, so state keyed by it
/// (in-flight renders, the external-write watch) never mixes two of them.
static NEXT_VERSION: AtomicU64 = AtomicU64::new(1);

/// A source as it is served: its definition, its MBTiles and its database.
pub struct LiveSource {
    pub config: SourceConfig,
    pub store: Arc<Mutex<MbtilesStore>>,
    /// Reads the source's tables: its shared pool, or for a config source on
    /// `[database]` the renderer's pool.
    pub reader: PostgisReader,
    /// The pool shared with the other sources that have the same connection
    /// settings. `None` for a config source on `[database]`, whose updates
    /// use the updater's own pool.
    pub pool: Option<Arc<SharedPool>>,
    pub origin: Origin,
    pub version: u64,
    pub updated_at: SystemTime,
    /// The NOTIFY channel the source's tables announce changes on.
    pub channel: String,
    /// The source's own cap on concurrent on-demand renders, taken before the
    /// renderer's global one.
    pub render_permits: Semaphore,
    pub max_renders: usize,
    /// Deadline of one on-demand render (sources on a source pool).
    pub render_timeout: Option<Duration>,
    pub stats: SourceStats,
    /// What its updates are doing (`pending_updates`, the last change,
    /// update and generation).
    pub status: Arc<SourceStatus>,
    /// The source's latest pre-build (`[sources.memory] prebuild_max_zoom`).
    build: StdMutex<Option<Arc<crate::memory::status::BuildStatus>>>,
    retired: AtomicBool,
    /// Its startup pre-build waits for the listener to LISTEN on its
    /// channel ([`Self::prebuild_when_heard`]).
    prebuild_when_heard: AtomicBool,
    /// And starts as an admin reset ([`Self::prebuild_when_heard_with`]).
    prebuild_reset_when_heard: AtomicBool,
    /// Declared last: fields drop in order, so the store's connection is
    /// closed before its files are removed.
    cleanup: FileCleanup,
}

/// Per-source counters for the admin API's health and source views.
#[derive(Default)]
pub struct SourceStats {
    pub renders_in_flight: AtomicUsize,
    pub render_failures: AtomicU64,
    pub update_failures: AtomicU64,
    last_error: StdMutex<Option<(String, SystemTime)>>,
}

impl SourceStats {
    /// Remember the latest failure. Errors name tables and servers, never
    /// passwords (connection settings are never formatted into them).
    pub fn record_error(&self, error: &anyhow::Error) {
        *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((format!("{error:#}"), SystemTime::now()));
    }

    pub fn last_error(&self) -> Option<(String, SystemTime)> {
        self.last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// Removes an MBTiles file (with its WAL and shared-memory files) when armed
/// and dropped: an admin source's render cache, once nothing uses it.
#[derive(Default)]
struct FileCleanup {
    path: Option<PathBuf>,
    armed: AtomicBool,
}

impl Drop for FileCleanup {
    fn drop(&mut self) {
        if !self.armed.load(Ordering::Acquire) {
            return;
        }
        if let Some(path) = &self.path {
            remove_mbtiles_files(path);
        }
    }
}

/// Remove an MBTiles file and its `-wal`, `-shm` and `-journal` companions.
pub fn remove_mbtiles_files(path: &std::path::Path) {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(name));
    }
}

/// What a [`LiveSource`] is built from.
pub struct SourceParts {
    pub config: SourceConfig,
    pub store: Arc<Mutex<MbtilesStore>>,
    pub reader: PostgisReader,
    pub pool: Option<Arc<SharedPool>>,
    pub origin: Origin,
    pub channel: String,
    pub render_timeout: Option<Duration>,
}

impl LiveSource {
    pub fn new(parts: SourceParts) -> Self {
        let max_renders = parts
            .config
            .max_concurrent_renders
            .unwrap_or_else(|| parts.reader.max_connections())
            .max(1);
        Self {
            config: parts.config,
            store: parts.store,
            reader: parts.reader,
            pool: parts.pool,
            origin: parts.origin,
            version: NEXT_VERSION.fetch_add(1, Ordering::Relaxed),
            updated_at: SystemTime::now(),
            channel: parts.channel,
            render_permits: Semaphore::new(max_renders),
            max_renders,
            render_timeout: parts.render_timeout,
            stats: SourceStats::default(),
            status: Arc::new(SourceStatus::new()),
            build: StdMutex::new(None),
            retired: AtomicBool::new(false),
            prebuild_when_heard: AtomicBool::new(false),
            prebuild_reset_when_heard: AtomicBool::new(false),
            cleanup: FileCleanup::default(),
        }
    }

    pub fn name(&self) -> &str {
        &self.config.name
    }

    /// The source was replaced or removed: what it reads or renders from now
    /// on must be neither stored nor cached.
    pub fn retire(&self) {
        self.retired.store(true, Ordering::Release);
        if let Some(build) = self.build_status() {
            build.cancel();
        }
    }

    /// The source's latest pre-build, running or finished.
    pub fn build_status(&self) -> Option<Arc<crate::memory::status::BuildStatus>> {
        self.build.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Take the pre-build away without cancelling it, for a definition
    /// that replaces this one with the same tiles to carry on.
    pub fn take_build(&self) -> Option<Arc<crate::memory::status::BuildStatus>> {
        self.build.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// Record a new pre-build, cancelling the one before it.
    pub fn set_build(&self, build: Arc<crate::memory::status::BuildStatus>) {
        let old = self
            .build
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(build);
        if let Some(old) = old {
            old.cancel();
        }
    }

    pub fn is_retired(&self) -> bool {
        self.retired.load(Ordering::Acquire)
    }

    /// The source's status is `status` (a replaced source's, or its
    /// successor's): see [`SourceStatus`].
    pub fn with_status(mut self, status: Arc<SourceStatus>) -> Self {
        self.status = status;
        self
    }

    /// Start its pre-build once the listener LISTENs on its channel, not
    /// now: a build reading the tables before would miss the changes made
    /// until then, which nobody announces. Set too when one ran before
    /// (`updater::drop_unheard`).
    pub fn prebuild_when_heard(&self) {
        self.prebuild_when_heard_with(crate::memory::Start::default());
    }

    /// [`Self::prebuild_when_heard`], started as `start` says: an admin
    /// reset's stopped, it starts again as one.
    pub fn prebuild_when_heard_with(&self, start: crate::memory::Start) {
        if start.reset {
            self.prebuild_reset_when_heard
                .store(true, Ordering::Release);
        }
        self.prebuild_when_heard.store(true, Ordering::Release);
    }

    /// How its pre-build that waited for the listener starts
    /// ([`Self::prebuild_when_heard`]), if one did; only once.
    pub fn take_prebuild_when_heard(&self) -> Option<crate::memory::Start> {
        if !self.prebuild_when_heard.swap(false, Ordering::AcqRel) {
            return None;
        }
        Some(crate::memory::Start {
            reset: self.prebuild_reset_when_heard.swap(false, Ordering::AcqRel),
            ..Default::default()
        })
    }

    /// Delete the source's MBTiles files once the last user of this
    /// definition lets go of it. For render caches only; never for an MBTiles
    /// tilefeed didn't create.
    pub fn delete_files_when_dropped(mut self) -> Self {
        self.cleanup.path = Some(PathBuf::from(&self.config.mbtiles_path));
        self
    }

    /// Arm [`delete_files_when_dropped`](Self::delete_files_when_dropped).
    pub fn discard_files(&self) {
        self.cleanup.armed.store(true, Ordering::Release);
    }

    /// The reader incremental updates use for this source, when it has one of
    /// its own.
    pub fn update_reader(&self) -> Option<&PostgisReader> {
        self.pool.as_ref().map(|p| &p.reader)
    }

    /// Whether `layer` (or a layer derived from it) is one of this source's.
    pub fn has_layer(&self, layer: &str) -> bool {
        self.config
            .layers
            .iter()
            .any(|l| l.name == layer || l.derived_layers().iter().any(|(n, _)| n == layer))
    }
}

/// State of the LISTEN connection, for the admin API's health.
#[derive(Default)]
pub struct ListenerState {
    connected: AtomicBool,
    channels: StdMutex<BTreeSet<String>>,
}

impl ListenerState {
    pub fn set_connected(&self, connected: bool) {
        self.connected.store(connected, Ordering::Release);
        if !connected {
            self.channels
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    pub fn set_channels(&self, channels: &BTreeSet<String>) {
        *self.channels.lock().unwrap_or_else(|e| e.into_inner()) = channels.clone();
        crate::metrics::metrics()
            .listen_channels
            .get()
            .set(channels.len() as i64);
    }

    pub fn channels(&self) -> BTreeSet<String> {
        self.channels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

pub struct Registry {
    sources: RwLock<HashMap<String, Arc<LiveSource>>>,
    /// Bumped on every change, so the listener can LISTEN to new channels.
    changes: watch::Sender<u64>,
    pub listener: ListenerState,
}

impl Default for Registry {
    fn default() -> Self {
        Self::new()
    }
}

impl Registry {
    pub fn new() -> Self {
        Self {
            sources: RwLock::new(HashMap::new()),
            changes: watch::channel(0).0,
            listener: ListenerState::default(),
        }
    }

    pub fn get(&self, name: &str) -> Option<Arc<LiveSource>> {
        self.read().get(name).cloned()
    }

    /// Every source, by name.
    pub fn list(&self) -> Vec<Arc<LiveSource>> {
        let mut all: Vec<Arc<LiveSource>> = self.read().values().cloned().collect();
        all.sort_by(|a, b| a.name().cmp(b.name()));
        all
    }

    pub fn names(&self) -> Vec<String> {
        self.list().iter().map(|s| s.name().to_string()).collect()
    }

    pub fn len(&self) -> usize {
        self.read().len()
    }

    /// Add `source`, or replace the source of that name (retiring it).
    /// Returns the one replaced.
    pub fn insert(&self, source: Arc<LiveSource>) -> Option<Arc<LiveSource>> {
        let old = self
            .write()
            .insert(source.name().to_string(), source.clone());
        if let Some(old) = &old {
            old.retire();
        }
        self.changed();
        old
    }

    /// Remove (and retire) the source `name`.
    pub fn remove(&self, name: &str) -> Option<Arc<LiveSource>> {
        let old = self.write().remove(name);
        if let Some(old) = &old {
            old.retire();
            self.changed();
        }
        old
    }

    /// Wakes up after every insert or remove.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    /// The NOTIFY channels of every source.
    pub fn channels(&self) -> BTreeSet<String> {
        self.read().values().map(|s| s.channel.clone()).collect()
    }

    /// The sources on `channel`: those a sync notification on it is for.
    pub fn on_channel(&self, channel: &str) -> Vec<Arc<LiveSource>> {
        let mut found: Vec<Arc<LiveSource>> = self
            .read()
            .values()
            .filter(|s| s.channel == channel)
            .cloned()
            .collect();
        found.sort_by(|a, b| a.name().cmp(b.name()));
        found
    }

    /// The sources a notification on `channel` naming `layer` is for.
    pub fn route(&self, channel: &str, layer: &str) -> Vec<Arc<LiveSource>> {
        let mut found: Vec<Arc<LiveSource>> = self
            .read()
            .values()
            .filter(|s| s.channel == channel && s.has_layer(layer))
            .cloned()
            .collect();
        found.sort_by(|a, b| a.name().cmp(b.name()));
        found
    }

    fn changed(&self) {
        self.changes.send_modify(|v| *v += 1);
        let m = crate::metrics::metrics();
        let sources = self.read();
        for origin in [Origin::Config, Origin::Admin] {
            let n = sources.values().filter(|s| s.origin == origin).count();
            m.sources.with(&[origin.as_str()]).set(n as i64);
        }
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, HashMap<String, Arc<LiveSource>>> {
        self.sources.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, HashMap<String, Arc<LiveSource>>> {
        self.sources.write().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A source over a fresh MBTiles in the temp dir, on a database that
    /// refuses connections.
    pub fn test_source(name: &str, channel: &str, layers: &[&str]) -> LiveSource {
        test_source_with(name, channel, layers, "")
    }

    /// [`test_source`], rendering on demand.
    pub fn on_demand_test_source(name: &str, channel: &str, layers: &[&str]) -> LiveSource {
        test_source_with(
            name,
            channel,
            layers,
            "generation_backend = \"on_demand\"\n",
        )
    }

    /// [`test_source`], with `extra` source keys.
    fn test_source_with(name: &str, channel: &str, layers: &[&str], extra: &str) -> LiveSource {
        let toml = format!(
            "name = {name:?}\nmbtiles_path = \"\"\nmin_zoom = 0\nmax_zoom = 4\n{extra}{}",
            layers
                .iter()
                .map(|l| format!("[[layers]]\nname = {l:?}\ntable = {l:?}\n"))
                .collect::<String>()
        );
        let mut config: SourceConfig = toml_from_str(&toml);
        static NEXT_FILE: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "tilefeed_registry_{}_{}_{}.mbtiles",
            std::process::id(),
            name,
            NEXT_FILE.fetch_add(1, Ordering::Relaxed)
        ));
        remove_mbtiles_files(&path);
        config.mbtiles_path = path.to_string_lossy().to_string();
        let store = MbtilesStore::create(&config.mbtiles_path).unwrap();
        let db = crate::config::DatabaseConfig {
            host: "127.0.0.1".into(),
            port: 1,
            user: "u".into(),
            password: String::new(),
            password_env: None,
            dbname: "d".into(),
            pool_size: Some(2),
            sslmode: crate::config::SslMode::Disable,
            sslrootcert: None,
            statement_timeout_ms: None,
            application_name: None,
            jit: false,
        };
        LiveSource::new(SourceParts {
            config,
            store: Arc::new(Mutex::new(store)),
            reader: PostgisReader::lazy(&db).unwrap(),
            pool: None,
            origin: Origin::Admin,
            channel: channel.to_string(),
            render_timeout: None,
        })
        .delete_files_when_dropped()
    }

    /// The config's sources that have a store, served from it as `serve`
    /// would: on `[database]`, from the config file.
    pub fn registry_for(
        config: &crate::config::AppConfig,
        stores: HashMap<String, Arc<Mutex<MbtilesStore>>>,
    ) -> Arc<Registry> {
        let registry = Arc::new(Registry::new());
        let reader = PostgisReader::lazy(&config.database).unwrap();
        for source in &config.sources {
            // `serve` opens every source's MBTiles; a test that gave none
            // gets an empty one.
            let store = stores.get(&source.name).cloned().unwrap_or_else(|| {
                let path = std::env::temp_dir().join(format!(
                    "tilefeed_registry_empty_{}_{}.mbtiles",
                    std::process::id(),
                    NEXT_VERSION.fetch_add(1, Ordering::Relaxed)
                ));
                let store = MbtilesStore::create(&path.to_string_lossy()).unwrap();
                Arc::new(Mutex::new(store))
            });
            registry.insert(Arc::new(LiveSource::new(SourceParts {
                config: source.clone(),
                store,
                reader: reader.clone(),
                pool: None,
                origin: Origin::Config,
                channel: source
                    .channel
                    .clone()
                    .unwrap_or_else(|| config.updates.channel().to_string()),
                render_timeout: None,
            })));
        }
        registry
    }

    fn toml_from_str<T: serde::de::DeserializeOwned>(s: &str) -> T {
        config::Config::builder()
            .add_source(config::File::from_str(s, config::FileFormat::Toml))
            .build()
            .unwrap()
            .try_deserialize()
            .unwrap()
    }

    #[test]
    fn replacing_retires_the_old_source_and_keeps_others() {
        let registry = Registry::new();
        registry.insert(Arc::new(test_source("a", "tile_update", &["parks"])));
        registry.insert(Arc::new(test_source("b", "tile_update", &["roads"])));
        let old_a = registry.get("a").unwrap();
        let old_b = registry.get("b").unwrap();

        let new_a = Arc::new(test_source("a", "tile_update", &["parks", "lakes"]));
        let replaced = registry.insert(new_a.clone()).unwrap();
        assert!(Arc::ptr_eq(&replaced, &old_a));
        // A request holding the old one still has it, retired
        assert!(old_a.is_retired());
        assert!(!new_a.is_retired());
        assert!(Arc::ptr_eq(&registry.get("a").unwrap(), &new_a));
        assert!(new_a.version > old_a.version);
        // b untouched
        assert!(Arc::ptr_eq(&registry.get("b").unwrap(), &old_b));
        assert!(!old_b.is_retired());
    }

    #[test]
    fn removing_retires_and_forgets() {
        let registry = Registry::new();
        registry.insert(Arc::new(test_source("a", "tile_update", &["parks"])));
        let a = registry.get("a").unwrap();
        assert!(Arc::ptr_eq(&registry.remove("a").unwrap(), &a));
        assert!(a.is_retired());
        assert!(registry.get("a").is_none());
        assert!(registry.remove("a").is_none());
    }

    #[test]
    fn routes_by_channel_and_layer() {
        let registry = Registry::new();
        registry.insert(Arc::new(test_source("a", "tenant_a", &["parks"])));
        registry.insert(Arc::new(test_source("b", "tenant_b", &["parks"])));
        registry.insert(Arc::new(test_source("c", "tenant_a", &["roads"])));
        let names =
            |v: Vec<Arc<LiveSource>>| v.iter().map(|s| s.name().to_string()).collect::<Vec<_>>();
        assert_eq!(names(registry.route("tenant_a", "parks")), ["a"]);
        assert_eq!(names(registry.route("tenant_b", "parks")), ["b"]);
        assert_eq!(names(registry.route("tenant_a", "roads")), ["c"]);
        assert!(registry.route("tenant_b", "roads").is_empty());
        assert_eq!(
            registry.channels().into_iter().collect::<Vec<_>>(),
            ["tenant_a", "tenant_b"]
        );
    }

    #[test]
    fn changes_wake_subscribers() {
        let registry = Registry::new();
        let mut rx = registry.subscribe();
        assert!(!rx.has_changed().unwrap());
        registry.insert(Arc::new(test_source("a", "tile_update", &["parks"])));
        assert!(rx.has_changed().unwrap());
        rx.mark_unchanged();
        registry.remove("a");
        assert!(rx.has_changed().unwrap());
    }

    #[test]
    fn discarded_files_go_with_the_last_reference() {
        let source = Arc::new(test_source("gone", "tile_update", &["parks"]));
        let path = PathBuf::from(&source.config.mbtiles_path);
        assert!(path.exists());
        let held = source.clone();
        source.discard_files();
        drop(source);
        assert!(path.exists(), "still in use");
        drop(held);
        assert!(!path.exists());
    }
}
