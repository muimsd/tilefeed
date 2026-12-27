use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize)]
pub struct AppConfig {
    pub database: DatabaseConfig,
    /// Optional when `[admin]` is set: sources can then all be added at runtime.
    #[serde(default)]
    pub sources: Vec<SourceConfig>,
    #[serde(default)]
    pub updates: UpdateConfig,
    #[serde(default)]
    pub publish: PublishConfig,
    /// Path to the Tippecanoe binary (default: "tippecanoe", resolved via PATH)
    pub tippecanoe_bin: Option<String>,
    /// Path to the ogr2ogr binary (default: "ogr2ogr", resolved via PATH)
    pub ogr2ogr_bin: Option<String>,
    #[serde(default)]
    pub serve: ServeConfig,
    #[serde(default)]
    pub webhook: WebhookConfig,
    #[serde(default)]
    pub metrics: MetricsConfig,
    /// The admin API (`[admin]`): sources added, replaced and removed at
    /// runtime. Off unless the section is present.
    #[serde(default)]
    pub admin: Option<AdminConfig>,
    /// Connection pools of sources with their own `database` (and of admin
    /// sources), `[source_pools]`.
    #[serde(default)]
    pub source_pools: SourcePoolsConfig,
    /// Limits shared by every in-memory build of the process (`[memory]`).
    #[serde(default)]
    pub memory: MemoryConfig,
}

/// `[memory]`: what in-memory builds (`generation_backend = "memory"`, and
/// pre-builds of on-demand sources) may use between them.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct MemoryConfig {
    /// Builds running at once (default 1). Others wait for a slot.
    pub max_concurrent_builds: Option<usize>,
    /// Memory all running builds may hold between them, in MB (default 4096).
    /// Each build also has its own `[sources.memory] memory_limit_mb`.
    pub memory_limit_mb: Option<u64>,
    /// Threads cutting tiles in one build (default: every CPU core).
    pub threads: Option<usize>,
    /// Seconds to wait before a build that follows a crash, doubling with
    /// each crash in a row up to ten minutes (default 5; 0: no wait).
    pub crash_backoff_secs: Option<u64>,
}

/// Default `[memory] max_concurrent_builds`.
pub const DEFAULT_MAX_CONCURRENT_BUILDS: usize = 1;
/// Default `[memory] crash_backoff_secs`.
pub const DEFAULT_CRASH_BACKOFF_SECS: u64 = 5;
/// Default `[memory] memory_limit_mb`.
pub const DEFAULT_PROCESS_BUILD_MEMORY_MB: u64 = 4096;

impl MemoryConfig {
    pub fn max_concurrent_builds(&self) -> usize {
        self.max_concurrent_builds
            .unwrap_or(DEFAULT_MAX_CONCURRENT_BUILDS)
            .max(1)
    }

    pub fn memory_limit_bytes(&self) -> u64 {
        self.memory_limit_mb
            .unwrap_or(DEFAULT_PROCESS_BUILD_MEMORY_MB)
            .saturating_mul(1024 * 1024)
    }

    pub fn crash_backoff_secs(&self) -> u64 {
        self.crash_backoff_secs
            .unwrap_or(DEFAULT_CRASH_BACKOFF_SECS)
    }

    pub fn threads(&self) -> usize {
        self.threads
            .unwrap_or_else(|| {
                std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(4)
            })
            .max(1)
    }
}

#[derive(Clone, Deserialize)]
pub struct DatabaseConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    /// The password. Optional: none (trust, peer or certificate
    /// authentication), or read from `password_env`. Once loaded it holds the
    /// password whichever way it was given.
    #[serde(default)]
    pub password: String,
    /// Name of an environment variable holding the password, so the password
    /// needn't be in the file. `load_config` reads it into `password` and
    /// unsets this. Not with a non-empty `password`.
    #[serde(default)]
    pub password_env: Option<String>,
    pub dbname: String,
    pub pool_size: Option<usize>,
    /// TLS mode for PostgreSQL connections, with libpq semantics:
    /// "disable" | "prefer" (default) | "require" | "verify-ca" | "verify-full".
    #[serde(default)]
    pub sslmode: SslMode,
    /// PEM file with the CA certificate(s) used to verify the server in
    /// "verify-ca"/"verify-full" mode (and, as in libpq, in "require" mode
    /// when set). Required for "verify-ca"; for "verify-full" the bundled
    /// Mozilla (webpki) roots are used when unset.
    #[serde(default)]
    pub sslrootcert: Option<String>,
    /// `statement_timeout` of every connection, in milliseconds (0: none),
    /// sent as a startup option. Unset: the server's (or role's) default,
    /// except in `[source_pools]` pools, which use `query_timeout_secs`.
    #[serde(default)]
    pub statement_timeout_ms: Option<u64>,
    /// `application_name` of every connection, as `pg_stat_activity` shows
    /// it.
    #[serde(default)]
    pub application_name: Option<String>,
    /// Keep the server's JIT setting. Unset or false: every connection runs
    /// `SET jit = off` once it is made ([`session_setup`](Self::session_setup)),
    /// as tile queries are short and JIT compiling them took most of a
    /// zoom-0 tile's time. Not a startup option: poolers that reject unknown
    /// startup parameters, and PostgreSQL 10 and older (no `jit`, and an
    /// unknown `-c` setting fails the connection), would refuse every
    /// connection.
    #[serde(default)]
    pub jit: bool,
}

/// Written by hand so the password never reaches a log line or error message.
impl std::fmt::Debug for DatabaseConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DatabaseConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("password", &REDACTED)
            .field("password_env", &self.password_env)
            .field("dbname", &self.dbname)
            .field("pool_size", &self.pool_size)
            .field("sslmode", &self.sslmode)
            .field("sslrootcert", &self.sslrootcert)
            .field("statement_timeout_ms", &self.statement_timeout_ms)
            .field("application_name", &self.application_name)
            .field("jit", &self.jit)
            .finish()
    }
}

/// What a password is shown as, wherever a config is printed or returned.
pub const REDACTED: &str = "[redacted]";

fn serialize_redacted<S: serde::Serializer>(
    value: &Option<String>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match value {
        Some(_) => serializer.serialize_some(REDACTED),
        None => serializer.serialize_none(),
    }
}

/// A source's own database connection (`[sources.database]`, or `database`
/// in an admin API definition). Every key falls back to `[database]`'s.
///
/// The password is the exception: `password` or `password_env` when set;
/// otherwise `[database]`'s only when host, port and user are all the same as
/// there (so it is never sent to another server or for another role), else
/// none (trust, peer or certificate authentication).
#[derive(Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct SourceDatabaseConfig {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub user: Option<String>,
    #[serde(serialize_with = "serialize_redacted")]
    pub password: Option<String>,
    /// Name of an environment variable holding the password, read when the
    /// source is loaded (or PUT).
    pub password_env: Option<String>,
    pub dbname: Option<String>,
    pub sslmode: Option<SslMode>,
    pub sslrootcert: Option<String>,
    pub statement_timeout_ms: Option<u64>,
    pub application_name: Option<String>,
    /// `[database] jit` of this source's connections; unset: `[database]`'s.
    pub jit: Option<bool>,
}

impl std::fmt::Debug for SourceDatabaseConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SourceDatabaseConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("password", &self.password.as_ref().map(|_| REDACTED))
            .field("password_env", &self.password_env)
            .field("dbname", &self.dbname)
            .field("sslmode", &self.sslmode)
            .field("sslrootcert", &self.sslrootcert)
            .field("statement_timeout_ms", &self.statement_timeout_ms)
            .field("application_name", &self.application_name)
            .field("jit", &self.jit)
            .finish()
    }
}

/// Longest `application_name` PostgreSQL keeps (it truncates longer ones).
const MAX_APPLICATION_NAME: usize = 63;

/// Checks of `statement_timeout_ms` and `application_name`, wherever a
/// database is configured: values the server would reject at connect time
/// (or silently change) are refused when the config is loaded instead.
pub fn check_session_settings(
    statement_timeout_ms: Option<u64>,
    application_name: Option<&str>,
    what: &str,
) -> anyhow::Result<()> {
    if statement_timeout_ms.is_some_and(|ms| ms > i32::MAX as u64) {
        anyhow::bail!("{what}: statement_timeout_ms must be at most {}", i32::MAX);
    }
    if let Some(name) = application_name {
        // The server replaces anything but printable ASCII with `?`.
        let ok = !name.is_empty()
            && name.len() <= MAX_APPLICATION_NAME
            && name.chars().all(|c| c.is_ascii() && !c.is_ascii_control());
        if !ok {
            anyhow::bail!(
                "{what}: application_name must be 1-{MAX_APPLICATION_NAME} printable ASCII characters"
            );
        }
    }
    Ok(())
}

/// `password_env` must be a variable's name (letters, digits and `_`).
fn check_password_env(var: &str, what: &str) -> anyhow::Result<()> {
    let ok = !var.is_empty() && var.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !ok {
        anyhow::bail!(
            "{what}: password_env must name an environment variable (letters, digits and _)"
        );
    }
    Ok(())
}

impl SourceDatabaseConfig {
    /// Static checks, run with the rest of the config's validation.
    pub fn validate(&self, what: &str) -> anyhow::Result<()> {
        if self.password.is_some() && self.password_env.is_some() {
            anyhow::bail!("{what}: set password or password_env, not both");
        }
        if let Some(var) = &self.password_env {
            check_password_env(var, what)?;
        }
        if self.host.as_deref().is_some_and(|h| h.trim().is_empty()) {
            anyhow::bail!("{what}: host is empty");
        }
        if self.dbname.as_deref().is_some_and(|d| d.is_empty()) {
            anyhow::bail!("{what}: dbname is empty");
        }
        if self.user.as_deref().is_some_and(|u| u.is_empty()) {
            anyhow::bail!("{what}: user is empty");
        }
        check_session_settings(
            self.statement_timeout_ms,
            self.application_name.as_deref(),
            what,
        )
    }

    /// The full connection settings: these, with `default`'s filling the gaps.
    /// Reads `password_env` from the environment, so this is where a missing
    /// variable is reported. The error never contains the password.
    pub fn resolve(&self, default: &DatabaseConfig) -> anyhow::Result<DatabaseConfig> {
        let host = self.host.clone().unwrap_or_else(|| default.host.clone());
        let port = self.port.unwrap_or(default.port);
        let user = self.user.clone().unwrap_or_else(|| default.user.clone());
        let sslmode = self.sslmode.unwrap_or(default.sslmode);
        let sslrootcert = self
            .sslrootcert
            .clone()
            .or_else(|| default.sslrootcert.clone());
        // `[database]`'s password only goes where `[database]` sends it: the
        // same server and role, over the same TLS settings.
        let same_as_default = host == default.host
            && port == default.port
            && user == default.user
            && sslmode == default.sslmode
            && sslrootcert == default.sslrootcert;
        let password = match (&self.password, &self.password_env) {
            (Some(_), Some(_)) => anyhow::bail!("set password or password_env, not both"),
            (Some(password), None) => password.clone(),
            (None, Some(var)) => {
                crate::child_env::hide(var);
                std::env::var(var).map_err(|_| {
                    anyhow::anyhow!("password_env: environment variable {var} is not set")
                })?
            }
            (None, None) if same_as_default => default.password.clone(),
            (None, None) => String::new(),
        };
        Ok(DatabaseConfig {
            host,
            port,
            user,
            password,
            password_env: None,
            dbname: self
                .dbname
                .clone()
                .unwrap_or_else(|| default.dbname.clone()),
            pool_size: None,
            sslmode,
            sslrootcert,
            statement_timeout_ms: self.statement_timeout_ms.or(default.statement_timeout_ms),
            application_name: self
                .application_name
                .clone()
                .or_else(|| default.application_name.clone()),
            jit: self.jit.unwrap_or(default.jit),
        })
    }

    /// [`resolve`](Self::resolve), for a `[source_pools]` pool: the same, but
    /// `statement_timeout_ms` only when this source sets it. `[database]`'s
    /// (often raised for long generations) doesn't reach source pools, whose
    /// statement timeout is `query_timeout_secs` unless the source sets its
    /// own: a render abandoned after `query_timeout_secs` must not leave its
    /// statement holding one of the pool's few connections.
    pub fn resolve_for_pool(&self, default: &DatabaseConfig) -> anyhow::Result<DatabaseConfig> {
        let mut db = self.resolve(default)?;
        db.statement_timeout_ms = self.statement_timeout_ms;
        Ok(db)
    }

    /// Whether `other` reads the same data: the same server, database and
    /// role (with row-level security or per-role grants another role sees
    /// other rows). A change of password or TLS settings alone leaves
    /// rendered tiles valid.
    pub fn same_data(this: Option<&Self>, other: Option<&Self>) -> bool {
        let target = |d: Option<&Self>| {
            d.map(|d| (d.host.clone(), d.port, d.dbname.clone(), d.user.clone()))
                .unwrap_or_default()
        };
        target(this) == target(other)
    }
}

/// `[admin]`: the admin API, which adds, replaces and removes sources while
/// `serve` runs. Nothing is persisted: the sources it adds are gone after a
/// restart, and whatever manages them PUTs them again.
#[derive(Debug, Clone, Deserialize)]
pub struct AdminConfig {
    /// Where the admin API listens: `host:port` (keep it on a private
    /// address, e.g. `127.0.0.1:3001`), or a Unix socket path (`/run/…` or
    /// `unix:/run/…`).
    pub bind: String,
    /// Environment variable holding the bearer token every request must send
    /// (default `TILEFEED_ADMIN_TOKEN`). The admin API refuses to start
    /// without it.
    pub token_env: Option<String>,
    /// Directory holding admin sources' MBTiles files (render caches,
    /// pre-build work files). Without `files_dir`, a source serving a file
    /// has its `mbtiles_path` relative to it too.
    pub cache_dir: String,
    /// Directory of the MBTiles files that admin sources serving a file
    /// (any backend but `on_demand`) name in `mbtiles_path`, which is then
    /// relative to it and can't leave it. Must exist. tilefeed never deletes
    /// or empties anything in it, so unlike `cache_dir` it may outlive the
    /// process and be shared with one serving the same files.
    #[serde(default)]
    pub files_dir: Option<String>,
    /// Prefix an admin source's `database.password_env` must start with
    /// (default `TILEFEED_PG_`), so a definition can't read any variable of
    /// the process environment.
    pub password_env_prefix: Option<String>,
}

/// The default `[admin] token_env`.
pub const DEFAULT_ADMIN_TOKEN_ENV: &str = "TILEFEED_ADMIN_TOKEN";
/// The default `[admin] password_env_prefix`.
pub const DEFAULT_PASSWORD_ENV_PREFIX: &str = "TILEFEED_PG_";

impl AdminConfig {
    pub fn token_env(&self) -> &str {
        self.token_env.as_deref().unwrap_or(DEFAULT_ADMIN_TOKEN_ENV)
    }

    pub fn password_env_prefix(&self) -> &str {
        self.password_env_prefix
            .as_deref()
            .unwrap_or(DEFAULT_PASSWORD_ENV_PREFIX)
    }

    /// The Unix socket path `bind` names, if it names one.
    pub fn unix_socket(&self) -> Option<&str> {
        let bind = self.bind.trim();
        bind.strip_prefix("unix:")
            .or_else(|| bind.starts_with('/').then_some(bind))
    }
}

/// `[source_pools]`: the connection pools of sources with their own
/// `database` and of admin sources. Sources with identical connection
/// settings share one pool.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct SourcePoolsConfig {
    /// Connections per pool (default 2).
    pub max_size: Option<usize>,
    /// Close a pooled connection unused for this long, in seconds (default 300).
    pub idle_timeout_secs: Option<u64>,
    /// Give up connecting after this long, in seconds (default 5).
    pub connect_timeout_secs: Option<u64>,
    /// Statement timeout of every query, and the deadline of an on-demand
    /// render, in seconds (default 30).
    pub query_timeout_secs: Option<u64>,
}

impl SourcePoolsConfig {
    pub fn max_size(&self) -> usize {
        self.max_size.unwrap_or(2)
    }

    pub fn idle_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.idle_timeout_secs.unwrap_or(300))
    }

    pub fn connect_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.connect_timeout_secs.unwrap_or(5))
    }

    pub fn query_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.query_timeout_secs.unwrap_or(30))
    }
}

/// PostgreSQL TLS mode. Mirrors libpq's `sslmode` values (except "allow").
#[derive(Debug, Clone, Copy, Deserialize, Serialize, Default, PartialEq, Eq, Hash)]
#[serde(rename_all = "kebab-case")]
pub enum SslMode {
    /// Never use TLS.
    Disable,
    /// Use TLS if the server supports it, otherwise fall back to plaintext.
    /// The certificate is not verified. This is libpq's default and keeps
    /// configs written before `sslmode` existed working against non-TLS servers.
    /// Unlike libpq, a failed TLS handshake is an error, not a plaintext retry.
    #[default]
    Prefer,
    /// Always use TLS; fail if the server refuses it. The certificate is not
    /// verified unless `sslrootcert` is set (then behaves like "verify-ca").
    Require,
    /// Always use TLS and verify the certificate chain, but not the hostname.
    VerifyCa,
    /// Always use TLS, verify the certificate chain and that the hostname matches.
    VerifyFull,
}

impl SslMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            SslMode::Disable => "disable",
            SslMode::Prefer => "prefer",
            SslMode::Require => "require",
            SslMode::VerifyCa => "verify-ca",
            SslMode::VerifyFull => "verify-full",
        }
    }

    /// The handshake mode tokio-postgres should use. Verification is handled
    /// separately by the rustls connector.
    pub fn to_postgres(self) -> tokio_postgres::config::SslMode {
        match self {
            SslMode::Disable => tokio_postgres::config::SslMode::Disable,
            SslMode::Prefer => tokio_postgres::config::SslMode::Prefer,
            SslMode::Require | SslMode::VerifyCa | SslMode::VerifyFull => {
                tokio_postgres::config::SslMode::Require
            }
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GenerationBackend {
    /// Use Tippecanoe (default, requires tippecanoe binary)
    #[default]
    Tippecanoe,
    /// Use GDAL ogr2ogr (requires ogr2ogr binary)
    Gdal,
    /// Use the built-in native Rust MVT encoder (no external dependencies)
    Native,
    /// Generate nothing up front: `serve` renders each tile from PostGIS the
    /// first time it is requested (with the native encoder) and stores it
    OnDemand,
    /// Read each layer once into memory and cut every tile from there
    /// (`[sources.memory]`), with the native MVT encoder's rules
    Memory,
    /// Estimate the data's size first, then build in memory, in memory by
    /// chunks, or tile by tile from PostGIS: whichever fits the budget
    Auto,
}

/// What an in-memory build does when its data would not fit in
/// `memory_limit_mb`.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MemoryFallback {
    /// Stop the build with an error (default).
    #[default]
    Fail,
    /// Build the same tiles one PostGIS query per tile, as `native` does.
    Native,
    /// Run Tippecanoe instead (not for pre-builds of on-demand sources).
    Tippecanoe,
}

/// What happens to lines and polygons under one tile unit at zooms that
/// reduce them (`reduce_low_zooms`).
#[derive(Debug, Clone, Copy, Deserialize, Serialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TinyPolygons {
    /// Leave them out, as the native encoder does (default).
    #[default]
    Drop,
    /// Add up the area of the tiny polygons in a tile and draw a one-unit
    /// square each time it reaches one unit, as Tippecanoe does, so a dense
    /// field of small polygons stays visible.
    Accumulate,
}

/// `[sources.memory]`: settings of the in-memory backend, and of the
/// pre-build of an on-demand source.
#[derive(Debug, Clone, Deserialize, Serialize, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SourceMemoryConfig {
    /// The most memory this source's build may hold, in MB (default 1024).
    pub memory_limit_mb: Option<u64>,
    /// What to do when the data would not fit (default `fail`).
    pub fallback: Option<MemoryFallback>,
    /// Only read features intersecting `[west, south, east, north]` (EPSG:4326),
    /// and only cut tiles there. Default: the data's extent.
    pub bounds: Option<[f64; 4]>,
    /// Pixels (of a 256-pixel tile) kept around each tile when clipping
    /// (default: `[sources.tippecanoe] buffer`, else 5).
    pub buffer: Option<u32>,
    /// Below the source's max zoom, a tile over this many bytes (gzipped)
    /// loses features until it fits (default 500000).
    pub max_tile_bytes: Option<u64>,
    /// Below the source's max zoom, a tile with more features than this loses
    /// features until it fits (default 200000).
    pub max_tile_features: Option<u64>,
    /// Lines and polygons under one tile unit at reduced zooms (default `drop`).
    pub tiny_polygons: Option<TinyPolygons>,
    /// On-demand sources: build zooms `min_zoom` through this one in memory,
    /// in the background, and keep rendering deeper zooms on demand.
    pub prebuild_max_zoom: Option<u8>,
}

impl SourceMemoryConfig {
    /// Whether tiles drawn by the memory encoder with `other` would look
    /// different. The budget and fallback change how a build runs, not what
    /// it draws; `prebuild_max_zoom` changes which tiles are built ahead.
    fn draws_differently(&self, other: &Self) -> bool {
        self.bounds != other.bounds
            || self.buffer != other.buffer
            || self.max_tile_bytes != other.max_tile_bytes
            || self.max_tile_features != other.max_tile_features
            || self.tiny_polygons != other.tiny_polygons
    }
}

/// Default `[sources.memory] memory_limit_mb`.
pub const DEFAULT_BUILD_MEMORY_MB: u64 = 1024;
/// Default `[sources.memory] max_tile_bytes`, Tippecanoe's.
pub const DEFAULT_MAX_TILE_BYTES: u64 = 500_000;
/// Default `[sources.memory] max_tile_features`, Tippecanoe's.
pub const DEFAULT_MAX_TILE_FEATURES: u64 = 200_000;
/// Default clip buffer, in pixels of a 256-pixel tile (Tippecanoe's).
pub const DEFAULT_BUFFER_PX: u32 = 5;

/// How a polygon's label point is derived.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LabelPointMethod {
    /// ST_PointOnSurface: always inside the polygon, the right choice for labels (default).
    #[default]
    PointOnSurface,
    /// ST_Centroid: the true center of mass. Can fall outside concave or multi-part polygons.
    Centroid,
}

/// One derived point layer in `label_points`: how its points are computed and the suffix of its name.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LabelPointSpec {
    #[serde(default)]
    pub method: LabelPointMethod,
    /// Appended to the layer's name: `{name}{suffix}`, e.g. `_centroids`.
    pub suffix: String,
}

impl LayerConfig {
    /// The layer's derived point layers: `label_points` when set, else the single `{name}_labels` layer of
    /// `generate_label_points`, else none.
    pub fn label_point_layers(&self) -> Vec<(String, LabelPointMethod)> {
        if !self.label_points.is_empty() {
            self.label_points
                .iter()
                .map(|p| (format!("{}{}", self.name, p.suffix), p.method))
                .collect()
        } else if self.generate_label_points {
            vec![(format!("{}_labels", self.name), self.label_point_method)]
        } else {
            Vec::new()
        }
    }

    /// Every layer derived from this one, in encoding order: label points, then the boundary.
    pub fn derived_layers(&self) -> Vec<(String, DerivedGeomType)> {
        let mut out: Vec<(String, DerivedGeomType)> = self
            .label_point_layers()
            .into_iter()
            .map(|(name, m)| (name, DerivedGeomType::LabelPoint(m)))
            .collect();
        if self.generate_boundary_lines {
            out.push((
                format!("{}_boundary", self.name),
                DerivedGeomType::BoundaryLine,
            ));
        }
        out
    }

    /// SQL expression for this layer's label point, in EPSG:4326.
    /// The column a derived layer's rows are drawn from: `label_point_column`
    /// for label points when set, the geometry column otherwise. Derived
    /// queries filter on this column (non-null, intersecting the tile), so a
    /// hand-placed label point lands in the tile that contains it.
    pub fn derived_source_column<'a>(
        &'a self,
        derived_type: DerivedGeomType,
        geom_col: &'a str,
    ) -> &'a str {
        match (derived_type, &self.label_point_column) {
            (DerivedGeomType::LabelPoint(_), Some(col)) if self.generate_label_points => col,
            _ => geom_col,
        }
    }

    /// The label point column, when label points are generated from one.
    pub fn active_label_column(&self) -> Option<&str> {
        if self.generate_label_points {
            self.label_point_column.as_deref()
        } else {
            None
        }
    }

    pub fn label_point_sql(&self, geom_col: &str, method: LabelPointMethod) -> String {
        if let Some(col) = &self.label_point_column {
            return self.col_4326(col);
        }
        let geom = self.col_4326(geom_col);
        match method {
            LabelPointMethod::PointOnSurface => format!("ST_PointOnSurface({geom})"),
            LabelPointMethod::Centroid => format!("ST_Centroid({geom})"),
        }
    }

    /// The geometry expression `expr` in EPSG:4326. Geometries stored with
    /// an SRID are transformed from it; ones stored without (SRID 0, as
    /// OGR_FDW and `shp2pgsql` without `-s` leave them) are read as `srid`
    /// when the layer sets one. Without `srid` PostGIS rejects those
    /// ("unknown (0) SRID"). `srid` never overrides a stored SRID, so a
    /// copied `srid = 4326` can't misread a table in another projection.
    pub fn to_4326(&self, expr: &str) -> String {
        match self.srid {
            Some(srid) => format!(
                "ST_Transform(CASE WHEN ST_SRID({expr}) = 0 THEN ST_SetSRID({expr}, {srid}) ELSE {expr} END, 4326)"
            ),
            None => format!("ST_Transform({expr}, 4326)"),
        }
    }

    /// `to_4326` of the column `col`.
    pub fn col_4326(&self, col: &str) -> String {
        self.to_4326(&format!("\"{col}\""))
    }
}

/// Tippecanoe's default `-r`: each zoom below the base zoom keeps 1/2.5 of
/// the points of the zoom above.
pub const DEFAULT_DROP_RATE: f64 = 2.5;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SourceConfig {
    pub name: String,
    pub mbtiles_path: String,
    pub min_zoom: u8,
    pub max_zoom: u8,
    /// Tile generation backend: "tippecanoe" (default), "gdal", "native" or "on_demand"
    #[serde(default)]
    pub generation_backend: GenerationBackend,
    /// Files or directories the source's data is read from (say a GeoPackage
    /// behind an OGR_FDW foreign table). `watch`, `run` and `serve` regenerate
    /// the source when one changes, since such edits never notify.
    #[serde(default)]
    pub watch_files: Vec<String>,
    pub layers: Vec<LayerConfig>,
    #[serde(default)]
    pub tippecanoe: TippecanoeConfig,
    /// This source's own database connection; every key it leaves out is
    /// `[database]`'s. Sources with identical settings share a pool.
    #[serde(default)]
    pub database: Option<SourceDatabaseConfig>,
    /// The NOTIFY channel this source's tables announce changes on (default:
    /// `[updates] channel`).
    #[serde(default)]
    pub channel: Option<String>,
    /// At most this many of the source's tiles are rendered on demand at once
    /// (default: the size of its connection pool). Further requests wait.
    #[serde(default)]
    pub max_concurrent_renders: Option<usize>,
    /// The in-memory backend's settings, and an on-demand source's pre-build.
    #[serde(default)]
    pub memory: SourceMemoryConfig,
    /// Where the source's builds keep their work file and journal: set by
    /// the admin API (under `cache_dir/builds`); config sources keep them
    /// next to their MBTiles.
    #[serde(skip)]
    pub build_dir: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default, PartialEq)]
pub struct TippecanoeConfig {
    // Feature dropping strategies (mutually exclusive in practice)
    /// Drop the densest features to keep tiles under size limit
    pub drop_densest_as_needed: Option<bool>,
    /// Drop a fraction of features to keep tiles under size limit
    pub drop_fraction_as_needed: Option<bool>,
    /// Drop the smallest features to keep tiles under size limit
    pub drop_smallest_as_needed: Option<bool>,
    /// Coalesce the densest features to keep tiles under size limit
    pub coalesce_densest_as_needed: Option<bool>,

    /// Continue tiling to higher zooms if features are still being dropped
    pub extend_zooms_if_still_dropping: Option<bool>,

    // Drop rate control
    /// Rate at which features are dropped at lower zooms (default: 2.5)
    pub drop_rate: Option<f64>,
    /// Base zoom level for the drop rate calculation
    pub base_zoom: Option<u8>,

    // Detail and simplification
    /// Simplification factor (in tile units, e.g. 10)
    pub simplification: Option<f64>,
    /// Detect shared borders between polygons and simplify them identically
    pub detect_shared_borders: Option<bool>,
    /// Don't combine very small polygons into pixels
    pub no_tiny_polygon_reduction: Option<bool>,

    // Tile limits
    /// Don't limit the number of features per tile (default: 200,000)
    pub no_feature_limit: Option<bool>,
    /// Don't limit tile size (currently hardcoded on; set false to use default 500KB limit)
    pub no_tile_size_limit: Option<bool>,
    /// Don't compress tile data (PBF) with gzip
    pub no_tile_compression: Option<bool>,

    // Geometry tuning
    /// Buffer size in pixels around each tile (default: 5)
    pub buffer: Option<u32>,
    /// Detail level at max zoom (default: 12, i.e. 4096 units)
    pub full_detail: Option<u32>,
    /// Detail level at lower zooms (default: 12)
    pub low_detail: Option<u32>,
    /// Detail level below which to drop features (default: equal to low_detail)
    pub minimum_detail: Option<u32>,

    /// Additional raw arguments passed directly to Tippecanoe
    pub extra_args: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct LayerConfig {
    pub name: String,
    pub schema: Option<String>,
    pub table: String,
    pub geometry_column: Option<String>,
    pub id_column: Option<String>,
    pub srid: Option<i32>,
    pub properties: Option<Vec<String>>,
    pub filter: Option<String>,
    pub geometry_columns: Option<Vec<String>>,
    /// Douglas-Peucker simplification tolerance in degrees (applied per zoom)
    /// Higher values = more simplification. Tolerance is scaled by 2^(max_zoom - current_zoom).
    pub simplify_tolerance: Option<f64>,
    /// Properties to exclude at zoom levels below this threshold
    /// e.g. `{ below_zoom = 10, exclude = ["description", "metadata"] }`
    pub property_rules: Option<Vec<PropertyRule>>,
    /// Automatically generate a point layer for labels.
    /// Creates a companion layer named `{name}_labels` with one Point per feature,
    /// computed with `label_point_method` or read from `label_point_column`.
    #[serde(default)]
    pub generate_label_points: bool,
    /// How label points are computed (default `point_on_surface`).
    #[serde(default)]
    pub label_point_method: LabelPointMethod,
    /// Use this existing point column of the table as the label point instead of computing one
    /// (e.g. a hand-placed `label_geom`). Overrides `label_point_method`.
    #[serde(default)]
    pub label_point_column: Option<String>,
    /// Several derived point layers at once, each with its own method and name suffix, e.g.
    /// `[{ method = "centroid", suffix = "_centroids" }, { method = "point_on_surface", suffix = "_labels" }]`.
    /// Replaces `generate_label_points`/`label_point_method`; can't be combined with them or `label_point_column`.
    #[serde(default)]
    pub label_points: Vec<LabelPointSpec>,
    /// Automatically generate a boundary polyline layer.
    /// Creates a companion layer named `{name}_boundary` with LineString geometry
    /// derived from ST_Boundary of the polygon.
    #[serde(default)]
    pub generate_boundary_lines: bool,
    /// Lowest zoom this layer (and its derived layers) appears at. Must lie within
    /// the source's zoom range; defaults to the source's `min_zoom`.
    pub min_zoom: Option<u8>,
    /// Highest zoom this layer (and its derived layers) appears at. Must lie within
    /// the source's zoom range; defaults to the source's `max_zoom`.
    pub max_zoom: Option<u8>,
    /// Native encoding: how fast points thin out below the base zoom, as in
    /// Tippecanoe's `-r`. At zoom `z` a fraction `drop_rate^-(base - z)` of the
    /// layer's points is kept, chosen by feature id. Defaults to
    /// `[sources.tippecanoe] drop_rate`, else 2.5; 1 (or 0) keeps every point.
    pub drop_rate: Option<f64>,
    /// Native encoding: below the base zoom, drop lines and polygons that
    /// are under one tile unit both ways and simplify the rest to the tile's
    /// resolution (when `simplify_tolerance` isn't set). Default true.
    pub reduce_low_zooms: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct PropertyRule {
    /// Zoom level below which properties are excluded
    pub below_zoom: u8,
    /// Properties to exclude below the threshold
    pub exclude: Vec<String>,
}

impl LayerConfig {
    /// Get all geometry columns (supports both single and multiple)
    pub fn geometry_columns(&self) -> Vec<String> {
        if let Some(cols) = &self.geometry_columns {
            cols.clone()
        } else {
            vec![self
                .geometry_column
                .as_deref()
                .unwrap_or("geom")
                .to_string()]
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct UpdateConfig {
    pub debounce_ms: Option<u64>,
    pub worker_concurrency: Option<usize>,
    /// `false`: don't LISTEN for notifications. `serve` then only serves
    /// what's in the MBTiles; something else rebuilds it on a schedule.
    pub listen: Option<bool>,
    /// How often `watch_files` are checked for changes, in seconds (default 5).
    pub file_poll_secs: Option<u64>,
    /// The PostgreSQL NOTIFY channel to LISTEN on (default `tile_update`). Give each tilefeed instance that shares
    /// a database its own channel, and pass the same name to `notify_tile_update` as its third argument, so one
    /// instance's writes don't clear another's tiles.
    pub channel: Option<String>,
    /// The database the LISTEN connection goes to (default `[database]`);
    /// every key it leaves out is `[database]`'s, as in a source's `database`.
    /// NOTIFY doesn't cross databases: only sources whose tables live in this
    /// database are updated by notifications.
    pub listen_database: Option<SourceDatabaseConfig>,
    /// `memory` sources redraw zooms up to this one (default 4) at most once
    /// per `low_zoom_debounce_ms`: there one edit touches tiles that cover
    /// everything.
    pub low_zoom_max: Option<u8>,
    /// How long low-zoom redraws are collected before they run, in
    /// milliseconds (default 2000; 0 redraws them with each batch).
    pub low_zoom_debounce_ms: Option<u64>,
}

/// The default NOTIFY channel.
pub const DEFAULT_CHANNEL: &str = "tile_update";

impl UpdateConfig {
    /// The channel to LISTEN on.
    pub fn channel(&self) -> &str {
        self.channel.as_deref().unwrap_or(DEFAULT_CHANNEL)
    }
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            debounce_ms: Some(200),
            worker_concurrency: Some(8),
            listen: None,
            file_poll_secs: None,
            channel: None,
            listen_database: None,
            low_zoom_max: None,
            low_zoom_debounce_ms: None,
        }
    }
}

impl UpdateConfig {
    pub fn listen_enabled(&self) -> bool {
        self.listen.unwrap_or(true)
    }

    pub fn file_poll_interval(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.file_poll_secs.unwrap_or(5))
    }

    /// Deepest zoom whose redraws are coalesced (see `low_zoom_max`).
    pub fn low_zoom_max(&self) -> u8 {
        self.low_zoom_max.unwrap_or(4)
    }

    /// How long low-zoom redraws wait; zero redraws them at once.
    pub fn low_zoom_debounce(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.low_zoom_debounce_ms.unwrap_or(2000))
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PublishBackend {
    #[default]
    None,
    Local,
    S3,
    Mapbox,
    Command,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PublishConfig {
    #[serde(default)]
    pub backend: PublishBackend,
    pub destination: Option<String>,
    pub command: Option<String>,
    pub args: Option<Vec<String>>,
    pub mapbox_tileset_id: Option<String>,
    pub mapbox_token: Option<String>,
    pub publish_on_generate: Option<bool>,
    pub publish_on_update: Option<bool>,
}

impl Default for PublishConfig {
    fn default() -> Self {
        Self {
            backend: PublishBackend::None,
            destination: None,
            command: None,
            args: None,
            mapbox_tileset_id: None,
            mapbox_token: None,
            publish_on_generate: Some(true),
            publish_on_update: Some(true),
        }
    }
}

impl PublishConfig {
    pub fn publish_on_generate_enabled(&self) -> bool {
        self.publish_on_generate.unwrap_or(true)
    }

    pub fn publish_on_update_enabled(&self) -> bool {
        self.publish_on_update.unwrap_or(true)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServeConfig {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub cors_origins: Option<Vec<String>>,
    /// `Cache-Control: max-age` sent with tiles, in seconds (default: 300).
    /// `0` sends `no-cache`: browsers revalidate every tile with its ETag, so
    /// updated tiles show up immediately and unchanged ones cost a 304.
    pub max_age_secs: Option<u64>,
    /// In-memory tile cache (`[serve.cache]`).
    #[serde(default)]
    pub cache: TileCacheConfig,
    /// Serve a map of every source at `/` (default: true).
    pub preview: Option<bool>,
    /// Serve the config file's sources' update status at `/status`
    /// (default: as `preview`, which lists the same source names).
    pub status: Option<bool>,
    /// The address clients reach the server at, e.g. `https://tiles.example.com`
    /// behind a proxy. Used for the tile URLs in TileJSON; without it they are
    /// built from the request's `Host` (and `X-Forwarded-Proto`).
    pub public_url: Option<String>,
    /// At most this many tiles are rendered on demand at once, over every
    /// source (default 64). Each source has its own, smaller cap too.
    pub max_concurrent_renders: Option<usize>,
}

impl Default for ServeConfig {
    fn default() -> Self {
        Self {
            host: Some("127.0.0.1".to_string()),
            port: Some(3000),
            cors_origins: None,
            max_age_secs: None,
            cache: TileCacheConfig::default(),
            preview: None,
            status: None,
            public_url: None,
            max_concurrent_renders: None,
        }
    }
}

/// In-memory tile cache for the HTTP server. Tiles changed by incremental
/// updates or a full generation are cleared from it as they are written.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct TileCacheConfig {
    /// Cache tiles in memory (default: true)
    pub enabled: Option<bool>,
    /// Size budget in megabytes; least recently used tiles are evicted beyond it
    /// (default: 64)
    pub max_size_mb: Option<u64>,
    /// Expire cached tiles after this many seconds even if unchanged, for MBTiles
    /// written by another process (default: unset, entries live until changed
    /// or evicted)
    pub ttl_secs: Option<u64>,
}

impl TileCacheConfig {
    pub fn enabled(&self) -> bool {
        self.enabled.unwrap_or(true) && self.max_bytes() > 0
    }

    pub fn max_bytes(&self) -> usize {
        (self.max_size_mb.unwrap_or(64) as usize).saturating_mul(1024 * 1024)
    }

    pub fn ttl(&self) -> Option<std::time::Duration> {
        match self.ttl_secs {
            Some(0) | None => None,
            Some(s) => Some(std::time::Duration::from_secs(s)),
        }
    }
}

impl ServeConfig {
    pub fn host(&self) -> &str {
        self.host.as_deref().unwrap_or("127.0.0.1")
    }

    pub fn port(&self) -> u16 {
        self.port.unwrap_or(3000)
    }

    pub fn preview_enabled(&self) -> bool {
        self.preview.unwrap_or(true)
    }

    /// `status`, else `preview`'s setting: `/status` names the sources the
    /// preview lists, so a server that hides them stays hidden.
    pub fn status_enabled(&self) -> bool {
        self.status.unwrap_or_else(|| self.preview_enabled())
    }

    pub fn max_concurrent_renders(&self) -> usize {
        self.max_concurrent_renders.unwrap_or(64)
    }

    pub fn cache_control(&self) -> String {
        match self.max_age_secs.unwrap_or(300) {
            0 => "no-cache".to_string(),
            secs => format!("public, max-age={}", secs),
        }
    }
}

/// Paths the tile server already owns; mounting metrics on one of them would
/// panic axum at startup, so the config is rejected instead.
pub const RESERVED_SERVER_PATHS: &[&str] = &["/health", "/events", "/status"];

#[derive(Debug, Clone, Deserialize, Default)]
pub struct MetricsConfig {
    /// Expose Prometheus metrics (default: true)
    pub enabled: Option<bool>,
    /// Path the metrics are served under (default: "/metrics")
    pub path: Option<String>,
    /// Host for the dedicated metrics listener (default: the `[serve]` host)
    pub host: Option<String>,
    /// Port for a dedicated metrics listener. Metrics move off the tile server
    /// onto it, and it is the only way to expose metrics from `watch` and `run`,
    /// which have no tile server of their own.
    pub port: Option<u16>,
}

impl MetricsConfig {
    pub fn enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    /// Metrics path, normalized to always start with `/`.
    pub fn path(&self) -> String {
        match self
            .path
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            Some(p) if p.starts_with('/') => p.to_string(),
            Some(p) => format!("/{}", p),
            None => "/metrics".to_string(),
        }
    }
}

impl AppConfig {
    /// Whether any source has `watch_files` to poll.
    pub fn watches_files(&self) -> bool {
        self.sources.iter().any(|s| !s.watch_files.is_empty())
    }

    /// Address of the dedicated metrics listener, when `[metrics] port` names one.
    /// The host falls back to the `[serve]` host.
    pub fn metrics_addr(&self) -> Option<(String, u16)> {
        if !self.metrics.enabled() {
            return None;
        }
        let port = self.metrics.port?;
        let host = self
            .metrics
            .host
            .as_deref()
            .unwrap_or_else(|| self.serve.host())
            .to_string();
        Some((host, port))
    }

    /// Whether that dedicated address is the socket the tile server already binds,
    /// in which case the two would collide and the tile server serves metrics.
    pub fn metrics_addr_is_serve_addr(&self) -> bool {
        self.metrics_addr().is_some_and(|(host, port)| {
            (host.as_str(), port) == (self.serve.host(), self.serve.port())
        })
    }

    /// Whether the tile server itself should serve the metrics path. Metrics live
    /// in exactly one place: on a separate listener when one is configured, on the
    /// tile server otherwise — so setting `[metrics] port` really does take the
    /// scrape endpoint off the tile port.
    pub fn metrics_on_tile_server(&self) -> bool {
        self.metrics.enabled()
            && (self.metrics_addr().is_none() || self.metrics_addr_is_serve_addr())
    }
}

/// The `--buffer` (`-b`) Tippecanoe's `extra_args` give, which win over
/// `[sources.tippecanoe] buffer` (they come after it on the command line):
/// `--buffer=N`, `--buffer N`, `-bN` or `-b N`, the last one given.
fn tippecanoe_buffer_arg(args: &[String]) -> Option<u32> {
    let mut buffer = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let value = if arg == "--buffer" || arg == "-b" {
            args.next().map(String::as_str)
        } else if let Some(v) = arg.strip_prefix("--buffer=") {
            Some(v)
        } else if let Some(v) = arg.strip_prefix("-b").filter(|v| !v.is_empty()) {
            Some(v.strip_prefix('=').unwrap_or(v))
        } else {
            None
        };
        if let Some(px) = value.and_then(|v| v.trim().parse().ok()) {
            buffer = Some(px);
        }
    }
    buffer
}

/// The startup `options` setting `statement_timeout` to `ms` milliseconds.
pub fn statement_timeout_option(ms: u64) -> String {
    format!("-c statement_timeout={ms}")
}

/// The statement turning JIT off on a new connection (see
/// [`DatabaseConfig::jit`]).
pub const JIT_OFF_SQL: &str = "SET jit = off";

impl DatabaseConfig {
    /// Read `password_env` into `password`, leaving `password_env` unset so
    /// that the loaded config passes `validate` again (run by `load_config`,
    /// after `validate`). The error names the variable, never its value.
    pub fn read_password_env(&mut self) -> anyhow::Result<()> {
        if let Some(var) = self.password_env.take() {
            crate::child_env::hide(&var);
            self.password = std::env::var(&var).map_err(|_| {
                anyhow::anyhow!("[database] password_env: environment variable {var} is not set")
            })?;
        }
        Ok(())
    }

    /// Build a tokio-postgres config. Values are set field by field, so
    /// passwords containing spaces or quotes need no escaping.
    pub fn pg_config(&self) -> tokio_postgres::Config {
        let mut cfg = tokio_postgres::Config::new();
        cfg.host(&self.host)
            .port(self.port)
            .user(&self.user)
            .password(&self.password)
            .dbname(&self.dbname)
            .ssl_mode(self.effective_ssl_mode());
        if let Some(name) = &self.application_name {
            cfg.application_name(name);
        }
        if let Some(ms) = self.statement_timeout_ms {
            cfg.options(statement_timeout_option(ms));
        }
        cfg
    }

    /// What every new connection runs before its first query: `SET jit =
    /// off` unless [`jit`](Self::jit) keeps the server's
    /// ([`crate::postgis::set_up_session`]: the pools' `post_create` hook
    /// and the LISTEN connection).
    pub fn session_setup(&self) -> Option<&'static str> {
        (!self.jit).then_some(JIT_OFF_SQL)
    }

    /// A host starting with `/` is a Unix-socket directory. PostgreSQL does
    /// not offer TLS over Unix sockets and libpq ignores `sslmode` for them,
    /// so TLS is disabled there whatever `sslmode` says.
    pub fn is_unix_socket(&self) -> bool {
        self.host.starts_with('/')
    }

    fn effective_ssl_mode(&self) -> tokio_postgres::config::SslMode {
        if self.is_unix_socket() {
            tokio_postgres::config::SslMode::Disable
        } else {
            self.sslmode.to_postgres()
        }
    }
}

impl AppConfig {
    /// Find which source owns a given layer name (including derived layers like _labels, _boundary)
    #[cfg(test)]
    pub fn find_source_for_layer(&self, layer_name: &str) -> Option<&SourceConfig> {
        self.sources.iter().find(|s| {
            s.layers.iter().any(|l| {
                l.name == layer_name || l.derived_layers().iter().any(|(n, _)| n == layer_name)
            })
        })
    }
}

impl SourceConfig {
    /// Whether `serve` renders this source's tiles from PostGIS when they are
    /// requested, rather than serving only what generation stored.
    pub fn renders_on_demand(&self) -> bool {
        matches!(self.generation_backend, GenerationBackend::OnDemand)
    }

    /// The deepest zoom an on-demand source pre-builds in memory, when it
    /// does (`[sources.memory] prebuild_max_zoom`), capped at `max_zoom`.
    pub fn prebuild_max_zoom(&self) -> Option<u8> {
        self.memory
            .prebuild_max_zoom
            .filter(|_| self.renders_on_demand())
            .map(|z| z.min(self.max_zoom))
    }

    /// Whether this source's tiles are drawn by the in-memory encoder
    /// (clipped to a buffer, size-limited), whoever draws them: a full
    /// memory build, a pre-build, an on-demand render or an update. A tile
    /// then looks the same however it was produced.
    pub fn uses_memory_encoder(&self) -> bool {
        matches!(
            self.generation_backend,
            GenerationBackend::Memory | GenerationBackend::Auto
        ) || self.prebuild_max_zoom().is_some()
    }

    /// The share of a tile that a generator drawing the source's file also
    /// draws around it, copying features near an edge into the neighbouring
    /// tile: Tippecanoe's `--buffer` (pixels of 256) and GDAL's `BUFFER` (80
    /// units of 4096). tilefeed draws no such copies of points, but an update
    /// must redraw the tiles whose buffer a change reaches, or a deleted or
    /// moved feature stays drawn in them. `None` for the other backends.
    pub fn generator_buffer(&self) -> Option<f64> {
        match self.generation_backend {
            GenerationBackend::Tippecanoe => {
                let px = self
                    .tippecanoe
                    .extra_args
                    .as_deref()
                    .and_then(tippecanoe_buffer_arg)
                    .or(self.tippecanoe.buffer)
                    .unwrap_or(DEFAULT_BUFFER_PX);
                Some(f64::from(px) / 256.0)
            }
            GenerationBackend::Gdal => Some(80.0 / 4096.0),
            _ => None,
        }
    }

    /// Whether the [`generator_buffer`](Self::generator_buffer) goes on past
    /// ±180° from the other side of the map: Tippecanoe's does (a point at
    /// 179.999° is drawn in the buffer of the tiles at x = 0), GDAL's ends
    /// at the edge.
    pub fn generator_buffer_wraps(&self) -> bool {
        matches!(self.generation_backend, GenerationBackend::Tippecanoe)
    }

    /// The clip buffer in tile units (of 4096): `buffer` pixels of 256.
    pub fn memory_buffer_units(&self) -> f64 {
        let px = self
            .memory
            .buffer
            .or(self.tippecanoe.buffer)
            .unwrap_or(DEFAULT_BUFFER_PX);
        f64::from(px) * 16.0
    }

    pub fn memory_limit_bytes(&self) -> u64 {
        self.memory
            .memory_limit_mb
            .unwrap_or(DEFAULT_BUILD_MEMORY_MB)
            .saturating_mul(1024 * 1024)
    }

    pub fn memory_fallback(&self) -> MemoryFallback {
        self.memory.fallback.unwrap_or_default()
    }

    /// Effective zoom range of a layer: its own `min_zoom`/`max_zoom`, falling back
    /// to the source's. Derived layers (`_labels`, `_boundary`) share their
    /// parent's range.
    pub fn layer_zoom_range(&self, layer: &LayerConfig) -> (u8, u8) {
        (
            layer.min_zoom.unwrap_or(self.min_zoom),
            layer.max_zoom.unwrap_or(self.max_zoom),
        )
    }

    /// The layer's zoom range when it is narrower than the source's, i.e. when a
    /// generator has to restrict it explicitly. `None` means "every source zoom".
    pub fn layer_zoom_override(&self, layer: &LayerConfig) -> Option<(u8, u8)> {
        let range = self.layer_zoom_range(layer);
        (range != (self.min_zoom, self.max_zoom)).then_some(range)
    }

    /// Whether a layer (and its derived layers) is encoded into tiles at zoom `z`.
    pub fn layer_applies_at_zoom(&self, layer: &LayerConfig, z: u8) -> bool {
        let (min, max) = self.layer_zoom_range(layer);
        (min..=max).contains(&z)
    }

    /// Layers to encode into tiles at zoom `z`.
    pub fn layers_at_zoom(&self, z: u8) -> impl Iterator<Item = &LayerConfig> {
        self.layers
            .iter()
            .filter(move |l| self.layer_applies_at_zoom(l, z))
    }

    /// Every tile layer (original and derived) to query and encode for a tile at
    /// zoom `z`, in encoding order. Derived layers follow their parent's range.
    pub fn tile_layers_at_zoom(&self, z: u8) -> Vec<TileLayer<'_>> {
        let mut out = Vec::new();
        for layer in self.layers_at_zoom(z) {
            let point_keep = self.point_keep_fraction(layer, z);
            let reduce = self.reduces_at_zoom(layer, z);
            let tile_layer = |name: String, derived| TileLayer {
                name,
                layer,
                derived,
                point_keep,
                reduce,
            };
            out.push(tile_layer(layer.name.clone(), None));
            for (name, derived) in layer.derived_layers() {
                out.push(tile_layer(name, Some(derived)));
            }
        }
        out
    }

    /// The zoom thinning counts down from: `[sources.tippecanoe] base_zoom`,
    /// else the layer's own `max_zoom`, and never above that: a layer always
    /// draws every feature at its deepest zoom. At and above it nothing is
    /// thinned.
    pub fn base_zoom(&self, layer: &LayerConfig) -> u8 {
        let max = self.layer_zoom_range(layer).1;
        self.tippecanoe.base_zoom.map_or(max, |b| b.min(max))
    }

    /// Fraction of a layer's points kept at zoom `z`, `None` for all of them:
    /// `drop_rate^-(base_zoom - z)` below the base zoom, as Tippecanoe's `-r`.
    /// GDAL keeps every point at every zoom, so the tiles an update redraws
    /// in a GDAL source's file do too.
    pub fn point_keep_fraction(&self, layer: &LayerConfig, z: u8) -> Option<f64> {
        if matches!(self.generation_backend, GenerationBackend::Gdal) {
            return None;
        }
        let rate = layer
            .drop_rate
            .or(self.tippecanoe.drop_rate)
            .unwrap_or(DEFAULT_DROP_RATE);
        let base = self.base_zoom(layer);
        if rate <= 1.0 || z >= base {
            return None;
        }
        Some(rate.powi(-i32::from(base - z)))
    }

    /// Whether lines and polygons under a tile unit are dropped (and the rest
    /// simplified) at zoom `z`: below the base zoom unless the layer opts out.
    pub fn reduces_at_zoom(&self, layer: &LayerConfig, z: u8) -> bool {
        layer.reduce_low_zooms.unwrap_or(true) && z < self.base_zoom(layer)
    }

    /// Check the per-layer zoom ranges against each other and the source's range.
    pub fn validate_layer_zooms(&self) -> anyhow::Result<()> {
        for layer in &self.layers {
            let (min, max) = self.layer_zoom_range(layer);
            if let Some(z) = layer.min_zoom {
                if z < self.min_zoom || z > self.max_zoom {
                    anyhow::bail!(
                        "layer '{}' in source '{}': min_zoom {} is outside the source's zoom range {}..={}",
                        layer.name, self.name, z, self.min_zoom, self.max_zoom
                    );
                }
            }
            if let Some(z) = layer.max_zoom {
                if z < self.min_zoom || z > self.max_zoom {
                    anyhow::bail!(
                        "layer '{}' in source '{}': max_zoom {} is outside the source's zoom range {}..={}",
                        layer.name, self.name, z, self.min_zoom, self.max_zoom
                    );
                }
            }
            if min > max {
                anyhow::bail!(
                    "layer '{}' in source '{}': min_zoom {} is greater than max_zoom {}",
                    layer.name,
                    self.name,
                    min,
                    max
                );
            }
        }
        Ok(())
    }

    /// Find a layer by name within this source
    pub fn find_layer(&self, name: &str) -> Option<&LayerConfig> {
        self.layers.iter().find(|l| l.name == name)
    }

    /// Find the parent layer that owns a derived layer (e.g. "parks" for "parks_labels")
    #[cfg(test)]
    pub fn find_parent_layer_for_derived(&self, derived_name: &str) -> Option<&LayerConfig> {
        self.layers
            .iter()
            .find(|l| l.derived_layers().iter().any(|(n, _)| n == derived_name))
    }

    /// Get all effective layer names including derived layers
    pub fn all_layer_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        for layer in &self.layers {
            names.push(layer.name.clone());
            names.extend(layer.derived_layers().into_iter().map(|(n, _)| n));
        }
        names
    }
}

/// One layer of a tile: an original layer, or a layer derived from one.
#[derive(Debug, Clone)]
pub struct TileLayer<'a> {
    /// Name of the layer inside the tile (`parks`, `parks_labels`, ...)
    pub name: String,
    /// The configured layer the features come from
    pub layer: &'a LayerConfig,
    /// `None` for the layer itself, otherwise the derived geometry
    pub derived: Option<DerivedGeomType>,
    /// Fraction of the layer's points kept at this zoom (`None`: all of them).
    pub point_keep: Option<f64>,
    /// Drop sub-unit lines and polygons and simplify to tile resolution.
    pub reduce: bool,
}

/// Type of derived geometry to generate from a polygon layer
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DerivedGeomType {
    /// One point per polygon, computed with the method (or read from `label_point_column`)
    LabelPoint(LabelPointMethod),
    /// ST_Boundary — polygon boundary as linestring
    BoundaryLine,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WebhookConfig {
    /// URLs to send POST notifications to
    #[serde(default)]
    pub urls: Vec<String>,
    /// HTTP timeout in milliseconds (default: 5000)
    pub timeout_ms: Option<u64>,
    /// Number of retries on failure (default: 2)
    pub retry_count: Option<u32>,
    /// Send webhook on full tile generation completion
    pub on_generate: Option<bool>,
    /// Send webhook on incremental tile update completion
    pub on_update: Option<bool>,
    /// HMAC-SHA256 secret for signing payloads
    pub secret: Option<String>,
    /// Minimum seconds between notifications per source (default: 0 = no cooldown).
    /// During rapid updates, events are accumulated and a single aggregated
    /// notification is sent after the cooldown expires.
    pub cooldown_secs: Option<u64>,
}

impl Default for WebhookConfig {
    fn default() -> Self {
        Self {
            urls: Vec::new(),
            timeout_ms: Some(5000),
            retry_count: Some(2),
            on_generate: Some(true),
            on_update: Some(true),
            secret: None,
            cooldown_secs: None,
        }
    }
}

impl WebhookConfig {
    pub fn on_generate_enabled(&self) -> bool {
        self.on_generate.unwrap_or(true)
    }

    pub fn on_update_enabled(&self) -> bool {
        self.on_update.unwrap_or(true)
    }

    pub fn is_configured(&self) -> bool {
        !self.urls.is_empty()
    }
}

pub fn load_config(path: &str) -> anyhow::Result<AppConfig> {
    load_config_with(path, environment())
}

/// [`load_config`], with `env` as the environment layer.
fn load_config_with(path: &str, env: EnvLayer) -> anyhow::Result<AppConfig> {
    let settings = config::Config::builder()
        .add_source(config::File::with_name(path))
        .add_source(env)
        .build()?;

    let mut cfg: AppConfig = settings.try_deserialize()?;
    cfg.validate()?;
    cfg.database.read_password_env()?;
    Ok(cfg)
}

/// The environment layer over the config file: `TILES_` then the key, with
/// `__` between nested keys (`TILES_DATABASE__PASSWORD` is `[database]
/// password`, `TILES_TIPPECANOE_BIN` is `tippecanoe_bin`). Values are
/// strings, never parsed (a password `0123` stays `0123`), except the
/// [`ENV_LIST_KEYS`], which are split at commas.
fn environment() -> EnvLayer {
    EnvLayer(
        config::Environment::with_prefix("TILES")
            .prefix_separator("_")
            .separator("__"),
    )
}

/// The list-typed keys outside `[[sources]]`, which the environment can
/// reach: comma-separated there (`TILES_SERVE__CORS_ORIGINS=https://a,https://b`),
/// so an item can't contain a comma. Keys inside `[[sources]]` can't be set
/// from the environment at all.
const ENV_LIST_KEYS: &[&str] = &["serve.cors_origins", "webhook.urls", "publish.args"];

/// [`config::Environment`], with the [`ENV_LIST_KEYS`] split into lists.
/// (`Environment::list_separator` only works with `try_parsing`, which would
/// turn every value that looks like a number or a boolean into one.)
#[derive(Clone, Debug)]
struct EnvLayer(config::Environment);

impl EnvLayer {
    #[cfg(test)]
    fn source(self, vars: Option<config::Map<String, String>>) -> Self {
        Self(self.0.source(vars))
    }
}

impl config::Source for EnvLayer {
    fn clone_into_box(&self) -> Box<dyn config::Source + Send + Sync> {
        Box::new(self.clone())
    }

    fn collect(&self) -> Result<config::Map<String, config::Value>, config::ConfigError> {
        let mut vars = self.0.collect()?;
        for key in ENV_LIST_KEYS {
            if let Some(value) = vars.get_mut(*key) {
                let origin = value.origin().map(str::to_owned);
                let items: Vec<config::Value> = value
                    .clone()
                    .into_string()?
                    .split(',')
                    .map(str::trim)
                    .filter(|item| !item.is_empty())
                    .map(|item| config::Value::new(origin.as_ref(), item))
                    .collect();
                *value = config::Value::new(origin.as_ref(), items);
            }
        }
        Ok(vars)
    }
}

impl AppConfig {
    /// Semantic checks serde cannot express. Run by `load_config`.
    pub fn validate(&self) -> anyhow::Result<()> {
        if self.sources.is_empty() && self.admin.is_none() {
            anyhow::bail!(
                "no [[sources]]: add one, or an [admin] section to add sources while serve runs"
            );
        }
        if let Some(url) = &self.serve.public_url {
            let rest = url
                .strip_prefix("https://")
                .or_else(|| url.strip_prefix("http://"));
            let valid = match rest {
                Some(r) => !r.trim_end_matches('/').is_empty() && !r.contains(char::is_whitespace),
                None => false,
            };
            if !valid {
                anyhow::bail!("[serve] public_url must be an http:// or https:// URL, got {url:?}");
            }
        }
        for source in &self.sources {
            source.validate()?;
        }
        if self.updates.file_poll_secs == Some(0) {
            anyhow::bail!("[updates] file_poll_secs must be at least 1");
        }
        if let Some(ch) = &self.updates.channel {
            check_channel(ch, "[updates] channel")?;
        }
        check_session_settings(
            self.database.statement_timeout_ms,
            self.database.application_name.as_deref(),
            "[database]",
        )?;
        if let Some(var) = &self.database.password_env {
            check_password_env(var, "[database]")?;
            if !self.database.password.is_empty() {
                anyhow::bail!("[database]: set password or password_env, not both");
            }
        }
        if let Some(db) = &self.updates.listen_database {
            db.validate("[updates] listen_database")?;
        }
        if self.serve.max_concurrent_renders == Some(0) {
            anyhow::bail!("[serve] max_concurrent_renders must be at least 1");
        }
        if self.memory.max_concurrent_builds == Some(0) {
            anyhow::bail!("[memory] max_concurrent_builds must be at least 1");
        }
        if self.memory.memory_limit_mb == Some(0) {
            anyhow::bail!("[memory] memory_limit_mb must be at least 1");
        }
        if self.memory.threads == Some(0) {
            anyhow::bail!("[memory] threads must be at least 1");
        }
        let pools = &self.source_pools;
        if pools.max_size == Some(0) {
            anyhow::bail!("[source_pools] max_size must be at least 1");
        }
        for (key, value) in [
            ("idle_timeout_secs", pools.idle_timeout_secs),
            ("connect_timeout_secs", pools.connect_timeout_secs),
            ("query_timeout_secs", pools.query_timeout_secs),
        ] {
            if value == Some(0) {
                anyhow::bail!("[source_pools] {key} must be at least 1");
            }
        }
        if let Some(admin) = &self.admin {
            if admin.bind.trim().is_empty() || admin.unix_socket() == Some("") {
                anyhow::bail!("[admin] bind must be host:port or a Unix socket path");
            }
            if admin.cache_dir.trim().is_empty() {
                anyhow::bail!("[admin] cache_dir must name a directory");
            }
            if admin
                .files_dir
                .as_deref()
                .is_some_and(|d| d.trim().is_empty())
            {
                anyhow::bail!("[admin] files_dir must name a directory");
            }
            if admin.token_env().is_empty() {
                anyhow::bail!("[admin] token_env must name an environment variable");
            }
        }
        Ok(())
    }
}

/// A NOTIFY channel name. LISTEN takes an identifier, not a parameter: only
/// plain lowercase names, at most 63 bytes, so quoting it is enough.
pub fn check_channel(ch: &str, what: &str) -> anyhow::Result<()> {
    let ok = !ch.is_empty()
        && ch.len() <= 63
        && ch.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
        && ch
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if !ok {
        anyhow::bail!(
            "{what} \"{ch}\" must be lowercase letters, digits and _ (at most 63, not starting with a digit)"
        );
    }
    Ok(())
}

impl SourceConfig {
    /// The checks `load_config` runs on each `[[sources]]` entry; the admin API
    /// runs the same ones on every PUT.
    pub fn validate(&self) -> anyhow::Result<()> {
        let source = self;
        source.validate_layer_zooms()?;
        if source.watch_files.iter().any(|f| f.trim().is_empty()) {
            anyhow::bail!("source \"{}\": watch_files has an empty path", source.name);
        }
        let bad_rate = |rate: Option<f64>| rate.is_some_and(|r| !r.is_finite() || r < 0.0);
        if bad_rate(source.tippecanoe.drop_rate) {
            anyhow::bail!(
                "source \"{}\": [sources.tippecanoe] drop_rate must be a number of at least 0",
                source.name
            );
        }
        for layer in &source.layers {
            if bad_rate(layer.drop_rate) {
                anyhow::bail!(
                    "layer \"{}\": drop_rate must be a number of at least 0 (1 or 0 keeps every point)",
                    layer.name
                );
            }
        }
        if let Some(ch) = &source.channel {
            check_channel(ch, &format!("source \"{}\": channel", source.name))?;
        }
        if source.max_concurrent_renders == Some(0) {
            anyhow::bail!(
                "source \"{}\": max_concurrent_renders must be at least 1",
                source.name
            );
        }
        if let Some(db) = &source.database {
            db.validate(&format!("source \"{}\": database", source.name))?;
        }
        source.validate_memory()?;
        check_identifiers(source)?;
        check_source_label_point_columns(source)?;
        check_source_label_point_lists(source)?;
        check_source_unique_layer_names(source)?;
        Ok(())
    }

    /// The checks on `[sources.memory]`.
    fn validate_memory(&self) -> anyhow::Result<()> {
        let m = &self.memory;
        let name = &self.name;
        if m.memory_limit_mb == Some(0) {
            anyhow::bail!("source \"{name}\": [sources.memory] memory_limit_mb must be at least 1");
        }
        if m.max_tile_bytes.is_some_and(|b| b < 1024) {
            anyhow::bail!(
                "source \"{name}\": [sources.memory] max_tile_bytes must be at least 1024"
            );
        }
        if m.max_tile_features == Some(0) {
            anyhow::bail!(
                "source \"{name}\": [sources.memory] max_tile_features must be at least 1"
            );
        }
        if m.buffer.is_some_and(|b| b > 128) {
            anyhow::bail!(
                "source \"{name}\": [sources.memory] buffer is in pixels of a 256-pixel tile: at most 128"
            );
        }
        if let Some([w, s, e, n]) = m.bounds {
            let finite = [w, s, e, n].iter().all(|v| v.is_finite());
            if !finite || w >= e || s >= n || w < -180.0 || e > 180.0 || s < -90.0 || n > 90.0 {
                anyhow::bail!(
                    "source \"{name}\": [sources.memory] bounds must be [west, south, east, north] in degrees, west < east and south < north"
                );
            }
        }
        if let Some(z) = m.prebuild_max_zoom {
            if !self.renders_on_demand() {
                anyhow::bail!(
                    "source \"{name}\": [sources.memory] prebuild_max_zoom is for generation_backend = \"on_demand\" (a \"memory\" or \"auto\" source builds every zoom)"
                );
            }
            if z < self.min_zoom || z > self.max_zoom {
                anyhow::bail!(
                    "source \"{name}\": [sources.memory] prebuild_max_zoom {z} is outside the source's zoom range {}..={}",
                    self.min_zoom,
                    self.max_zoom
                );
            }
        }
        if m.fallback.is_some() && self.generation_backend != GenerationBackend::Memory {
            anyhow::bail!(
                "source \"{name}\": [sources.memory] fallback is for generation_backend = \"memory\"; \"auto\" and pre-builds pick in memory, by chunks or tile by tile on their own"
            );
        }
        Ok(())
    }

    /// Whether `other` draws different tiles, so tiles rendered or cached for
    /// this definition must not be served for it. Pool, channel and render
    /// limits don't change a tile; the layers, zooms and the data they read do.
    pub fn draws_differently(&self, other: &SourceConfig) -> bool {
        self.min_zoom != other.min_zoom
            || self.max_zoom != other.max_zoom
            || self.generation_backend != other.generation_backend
            || self.layers != other.layers
            || self.tippecanoe != other.tippecanoe
            || self.uses_memory_encoder() != other.uses_memory_encoder()
            || (self.uses_memory_encoder() && self.memory.draws_differently(&other.memory))
            || !SourceDatabaseConfig::same_data(self.database.as_ref(), other.database.as_ref())
    }
}

/// Table, schema and column names are spliced into SQL as quoted identifiers
/// (`"name"`), so they must not contain a double quote (or NUL), which would
/// end the identifier early. Such a name never worked; now it is reported.
fn check_identifiers(source: &SourceConfig) -> anyhow::Result<()> {
    for layer in &source.layers {
        let mut names: Vec<(&str, &str)> = vec![("table", layer.table.as_str())];
        if let Some(schema) = &layer.schema {
            names.push(("schema", schema));
        }
        if let Some(col) = &layer.geometry_column {
            names.push(("geometry_column", col));
        }
        if let Some(col) = &layer.id_column {
            names.push(("id_column", col));
        }
        for col in layer.geometry_columns.iter().flatten() {
            names.push(("geometry_columns", col));
        }
        for col in layer.properties.iter().flatten() {
            names.push(("properties", col));
        }
        for (key, name) in names {
            if name.is_empty() || name.contains(['"', '\0']) {
                anyhow::bail!(
                    "layer \"{}\": {key} {name:?} must be a non-empty name without double quotes",
                    layer.name
                );
            }
        }
    }
    Ok(())
}

/// `label_points`: suffixes are plain, unique per layer, and don't clash with `_boundary`; the list replaces the
/// single-layer keys rather than mixing with them.
fn check_source_label_point_lists(source: &SourceConfig) -> anyhow::Result<()> {
    for layer in &source.layers {
        if layer.label_points.is_empty() {
            continue;
        }
        if layer.generate_label_points || layer.label_point_column.is_some() {
            anyhow::bail!(
                "layer \"{}\": use either label_points or generate_label_points/label_point_column, not both",
                layer.name
            );
        }
        let mut seen: Vec<&str> = Vec::new();
        for p in &layer.label_points {
            let s = p.suffix.as_str();
            let plain = s.len() >= 2
                && s.starts_with('_')
                && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            if !plain {
                anyhow::bail!(
                    "layer \"{}\": label_points suffix \"{}\" must start with _ and use only letters, digits and _",
                    layer.name,
                    s
                );
            }
            if seen.contains(&s) || (layer.generate_boundary_lines && s == "_boundary") {
                anyhow::bail!(
                    "layer \"{}\": label_points suffix \"{}\" is used twice",
                    layer.name,
                    s
                );
            }
            seen.push(s);
        }
    }
    Ok(())
}

/// Within a source, every tile layer name (layers and the layers derived from them) is unique: a tile keeps one set of
/// features per name, and the Tippecanoe export writes one file per name, so a clash silently drops a layer.
fn check_source_unique_layer_names(source: &SourceConfig) -> anyhow::Result<()> {
    let mut seen = std::collections::HashSet::new();
    for name in source.all_layer_names() {
        if !seen.insert(name.clone()) {
            anyhow::bail!(
                "source \"{}\": layer name \"{}\" is used twice (derived layers are named {{layer}}_labels, {{layer}}_boundary or {{layer}}{{suffix}})",
                source.name,
                name
            );
        }
    }
    Ok(())
}

/// `label_point_column` is spliced into SQL as a quoted identifier, so only plain identifiers are allowed.
fn check_source_label_point_columns(source: &SourceConfig) -> anyhow::Result<()> {
    for layer in &source.layers {
        if let Some(col) = &layer.label_point_column {
            let ok = !col.is_empty() && col.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            if !ok {
                anyhow::bail!(
                    "layer \"{}\": label_point_column \"{}\" must be a plain column name (letters, digits, underscore)",
                    layer.name,
                    col
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
fn check_label_point_columns(cfg: &AppConfig) -> anyhow::Result<()> {
    cfg.sources
        .iter()
        .try_for_each(check_source_label_point_columns)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_source_database_inherits_the_default_password_only_on_the_same_terms() {
        let default = DatabaseConfig {
            host: "db".into(),
            port: 5432,
            user: "tiles".into(),
            password: "default-pw".into(),
            password_env: None,
            dbname: "geo".into(),
            pool_size: Some(4),
            sslmode: SslMode::VerifyFull,
            sslrootcert: Some("/ca.pem".into()),
            statement_timeout_ms: None,
            application_name: None,
            jit: false,
        };
        let with = |json: &str| -> String {
            let db: SourceDatabaseConfig = serde_json::from_str(json).unwrap();
            db.resolve(&default).unwrap().password
        };
        assert_eq!(with(r#"{"dbname": "other"}"#), "default-pw");
        assert_eq!(with(r#"{"password": "own"}"#), "own");
        assert_eq!(with(r#"{"user": "tenant"}"#), "");
        assert_eq!(with(r#"{"host": "elsewhere"}"#), "");
        assert_eq!(with(r#"{"port": 5433}"#), "");
        assert_eq!(with(r#"{"sslmode": "disable"}"#), "", "not in clear text");
        assert_eq!(with(r#"{"sslrootcert": "/other.pem"}"#), "");
        let resolved = serde_json::from_str::<SourceDatabaseConfig>(r#"{"user": "t"}"#)
            .unwrap()
            .resolve(&default)
            .unwrap();
        assert_eq!(resolved.sslmode, SslMode::VerifyFull);
        assert_eq!(resolved.sslrootcert.as_deref(), Some("/ca.pem"));
        assert_eq!(resolved.dbname, "geo");
    }

    use super::*;

    fn sample_layer(name: &str) -> LayerConfig {
        LayerConfig {
            name: name.to_string(),
            schema: None,
            table: format!("{}_table", name),
            geometry_column: None,
            id_column: None,
            srid: None,
            properties: None,
            filter: None,
            geometry_columns: None,
            simplify_tolerance: None,
            drop_rate: None,
            reduce_low_zooms: None,
            property_rules: None,
            generate_label_points: false,
            generate_boundary_lines: false,
            min_zoom: None,
            max_zoom: None,
            label_point_method: Default::default(),
            label_point_column: None,
            label_points: Vec::new(),
        }
    }

    fn sample_source(name: &str, layer_names: &[&str]) -> SourceConfig {
        SourceConfig {
            name: name.to_string(),
            mbtiles_path: format!("/tmp/{}.mbtiles", name),
            min_zoom: 0,
            max_zoom: 14,
            generation_backend: GenerationBackend::default(),
            watch_files: vec![],
            layers: layer_names.iter().map(|l| sample_layer(l)).collect(),
            tippecanoe: TippecanoeConfig::default(),
            database: None,
            channel: None,
            max_concurrent_renders: None,
            memory: Default::default(),
            build_dir: None,
        }
    }

    fn sample_config(sources: Vec<SourceConfig>) -> AppConfig {
        AppConfig {
            database: DatabaseConfig {
                host: "localhost".to_string(),
                port: 5432,
                user: "postgres".to_string(),
                password: "secret".to_string(),
                password_env: None,
                dbname: "testdb".to_string(),
                pool_size: None,
                sslmode: SslMode::default(),
                sslrootcert: None,
                statement_timeout_ms: None,
                application_name: None,
                jit: false,
            },
            sources,
            updates: UpdateConfig::default(),
            publish: PublishConfig::default(),
            tippecanoe_bin: None,
            ogr2ogr_bin: None,
            serve: ServeConfig::default(),
            webhook: WebhookConfig::default(),
            metrics: MetricsConfig::default(),
            admin: None,
            source_pools: SourcePoolsConfig::default(),
            memory: MemoryConfig::default(),
        }
    }

    // --- find_source_for_layer tests ---

    #[test]
    fn test_find_source_for_layer_found() {
        let config = sample_config(vec![
            sample_source("source_a", &["buildings", "roads"]),
            sample_source("source_b", &["water", "land"]),
        ]);

        let result = config.find_source_for_layer("water");
        assert!(result.is_some());
        assert_eq!(result.unwrap().name, "source_b");
    }

    #[test]
    fn test_find_source_for_layer_first_source() {
        let config = sample_config(vec![
            sample_source("source_a", &["buildings", "roads"]),
            sample_source("source_b", &["water"]),
        ]);

        let result = config.find_source_for_layer("buildings");
        assert!(result.is_some());
        assert_eq!(result.unwrap().name, "source_a");
    }

    #[test]
    fn test_find_source_for_layer_not_found() {
        let config = sample_config(vec![sample_source("source_a", &["buildings"])]);

        let result = config.find_source_for_layer("nonexistent");
        assert!(result.is_none());
    }

    #[test]
    fn test_find_source_for_layer_empty_sources() {
        let config = sample_config(vec![]);

        let result = config.find_source_for_layer("anything");
        assert!(result.is_none());
    }

    // --- SourceConfig::find_layer tests ---

    #[test]
    fn test_find_layer_found() {
        let source = sample_source("src", &["buildings", "roads", "water"]);

        let result = source.find_layer("roads");
        assert!(result.is_some());
        assert_eq!(result.unwrap().name, "roads");
    }

    #[test]
    fn test_find_layer_not_found() {
        let source = sample_source("src", &["buildings"]);

        let result = source.find_layer("missing");
        assert!(result.is_none());
    }

    #[test]
    fn test_find_layer_empty_layers() {
        let source = sample_source("src", &[]);

        let result = source.find_layer("anything");
        assert!(result.is_none());
    }

    // --- PublishConfig defaults ---

    #[test]
    fn test_publish_config_defaults() {
        let config = PublishConfig::default();

        assert!(matches!(config.backend, PublishBackend::None));
        assert_eq!(config.destination, None);
        assert_eq!(config.command, None);
        assert_eq!(config.args, None);
        assert_eq!(config.publish_on_generate, Some(true));
        assert_eq!(config.publish_on_update, Some(true));
    }

    #[test]
    fn test_publish_on_generate_enabled_default() {
        let config = PublishConfig::default();
        assert!(config.publish_on_generate_enabled());
    }

    #[test]
    fn test_publish_on_generate_enabled_explicit_false() {
        let config = PublishConfig {
            publish_on_generate: Some(false),
            ..PublishConfig::default()
        };
        assert!(!config.publish_on_generate_enabled());
    }

    #[test]
    fn test_publish_on_update_enabled_default() {
        let config = PublishConfig::default();
        assert!(config.publish_on_update_enabled());
    }

    #[test]
    fn test_publish_on_update_enabled_none() {
        let config = PublishConfig {
            publish_on_update: None,
            ..PublishConfig::default()
        };
        // None defaults to true
        assert!(config.publish_on_update_enabled());
    }

    // --- UpdateConfig defaults ---

    #[test]
    fn test_update_config_defaults() {
        let config = UpdateConfig::default();
        assert_eq!(config.debounce_ms, Some(200));
        assert_eq!(config.worker_concurrency, Some(8));
    }

    // --- [serve.cache] ---

    #[test]
    fn test_tile_cache_config_defaults_and_parse() {
        let defaults = TileCacheConfig::default();
        assert!(defaults.enabled());
        assert_eq!(defaults.max_bytes(), 64 * 1024 * 1024);
        assert_eq!(defaults.ttl(), None);

        let serve: ServeConfig =
            toml_value("max_age_secs = 0\n[cache]\nmax_size_mb = 8\nttl_secs = 30");
        assert_eq!(serve.cache_control(), "no-cache");
        assert_eq!(serve.cache.max_bytes(), 8 * 1024 * 1024);
        assert_eq!(serve.cache.ttl(), Some(std::time::Duration::from_secs(30)));

        let off: ServeConfig = toml_value("[cache]\nenabled = false");
        assert!(!off.cache.enabled());
        let zero: ServeConfig = toml_value("[cache]\nmax_size_mb = 0");
        assert!(!zero.cache.enabled());
    }

    fn toml_value<T: serde::de::DeserializeOwned>(toml: &str) -> T {
        config::Config::builder()
            .add_source(config::File::from_str(toml, config::FileFormat::Toml))
            .build()
            .unwrap()
            .try_deserialize()
            .unwrap()
    }

    // --- DatabaseConfig::pg_config ---

    #[test]
    fn test_unix_socket_host_disables_tls() {
        let mut db = parse_database("sslmode = \"require\"").unwrap();
        db.host = "/var/run/postgresql".to_string();
        assert!(db.is_unix_socket());
        assert_eq!(
            db.pg_config().get_ssl_mode(),
            tokio_postgres::config::SslMode::Disable
        );
        db.host = "db.example.com".to_string();
        assert!(!db.is_unix_socket());
        assert_eq!(
            db.pg_config().get_ssl_mode(),
            tokio_postgres::config::SslMode::Require
        );
    }

    // --- label point method / column ---

    fn parse_layer(extra: &str) -> LayerConfig {
        let toml = format!(
            "name = \"parcels\"\ntable = \"parcels\"\ngenerate_label_points = true\n{}",
            extra
        );
        config::Config::builder()
            .add_source(config::File::from_str(&toml, config::FileFormat::Toml))
            .build()
            .unwrap()
            .try_deserialize()
            .unwrap()
    }

    #[test]
    fn test_public_url_must_be_http_or_https() {
        let mut cfg = sample_config(vec![sample_source("s", &["l"])]);
        for ok in [
            "https://tiles.example.com",
            "http://10.0.0.5:3000/",
            "https://x.org/tiles",
        ] {
            cfg.serve.public_url = Some(ok.to_string());
            assert!(cfg.validate().is_ok(), "{ok}");
        }
        for bad in ["tiles.example.com", "ftp://x", "https://", "https://a b"] {
            cfg.serve.public_url = Some(bad.to_string());
            assert!(cfg.validate().is_err(), "{bad}");
        }
    }

    #[test]
    fn test_watch_files_validation() {
        let mut cfg = sample_config(vec![sample_source("s", &["l"])]);
        assert!(!cfg.watches_files());
        cfg.sources[0].watch_files = vec!["/data/a.gpkg".to_string()];
        assert!(cfg.validate().is_ok());
        assert!(cfg.watches_files());
        assert_eq!(cfg.updates.file_poll_interval().as_secs(), 5);

        cfg.updates.file_poll_secs = Some(0);
        assert!(cfg.validate().is_err(), "a zero poll interval would spin");
        cfg.updates.file_poll_secs = Some(30);
        assert_eq!(cfg.updates.file_poll_interval().as_secs(), 30);

        cfg.sources[0].watch_files.push(" ".to_string());
        assert!(cfg.validate().is_err(), "empty path");
    }

    #[test]
    fn test_label_point_method_defaults_to_point_on_surface() {
        let l = parse_layer("");
        assert_eq!(l.label_point_method, LabelPointMethod::PointOnSurface);
        assert_eq!(
            l.label_point_sql("geom", l.label_point_method),
            "ST_PointOnSurface(ST_Transform(\"geom\", 4326))"
        );
    }

    #[test]
    fn test_to_4326_without_srid_transforms_the_stored_srid() {
        let layer = parse_layer("");
        assert_eq!(layer.col_4326("geom"), r#"ST_Transform("geom", 4326)"#);
    }

    #[test]
    fn test_to_4326_with_srid_only_assigns_it_to_srid_zero() {
        let layer = parse_layer("srid = 3857");
        assert_eq!(
            layer.col_4326("geom"),
            r#"ST_Transform(CASE WHEN ST_SRID("geom") = 0 THEN ST_SetSRID("geom", 3857) ELSE "geom" END, 4326)"#
        );
        // Label points go through the same conversion
        assert!(layer
            .label_point_sql("geom", layer.label_point_method)
            .contains("ST_SetSRID(\"geom\", 3857)"));
    }

    #[test]
    fn test_label_point_method_centroid() {
        let l = parse_layer("label_point_method = \"centroid\"");
        assert_eq!(
            l.label_point_sql("geom", l.label_point_method),
            "ST_Centroid(ST_Transform(\"geom\", 4326))"
        );
    }

    #[test]
    fn test_label_point_column_overrides_method() {
        let l =
            parse_layer("label_point_method = \"centroid\"\nlabel_point_column = \"label_geom\"");
        assert_eq!(
            l.label_point_sql("geom", l.label_point_method),
            "ST_Transform(\"label_geom\", 4326)"
        );
    }

    #[test]
    fn test_label_point_method_rejects_unknown_values() {
        let toml = "name = \"p\"\ntable = \"p\"\nlabel_point_method = \"middle\"";
        let r: Result<LayerConfig, _> = config::Config::builder()
            .add_source(config::File::from_str(toml, config::FileFormat::Toml))
            .build()
            .unwrap()
            .try_deserialize();
        assert!(r.is_err());
    }

    #[test]
    fn test_label_point_column_must_be_a_plain_identifier() {
        let mut source = sample_source("s", &["parcels"]);
        source.layers[0].label_point_column = Some("geom\"; DROP TABLE x; --".to_string());
        let cfg = sample_config(vec![source]);
        assert!(check_label_point_columns(&cfg).is_err());
        let mut ok = sample_source("s", &["parcels"]);
        ok.layers[0].label_point_column = Some("label_geom".to_string());
        assert!(check_label_point_columns(&sample_config(vec![ok])).is_ok());
    }

    // --- [database] sslmode / sslrootcert parsing ---

    fn parse_database(extra: &str) -> anyhow::Result<DatabaseConfig> {
        let toml = format!(
            "host = \"db\"\nport = 5432\nuser = \"u\"\npassword = \"p\"\ndbname = \"d\"\n{}",
            extra
        );
        let settings = config::Config::builder()
            .add_source(config::File::from_str(&toml, config::FileFormat::Toml))
            .build()?;
        Ok(settings.try_deserialize()?)
    }

    #[test]
    fn test_sslmode_defaults_to_prefer_for_existing_configs() {
        let db = parse_database("").unwrap();
        assert_eq!(db.sslmode, SslMode::Prefer);
        assert_eq!(db.sslrootcert, None);
    }

    #[test]
    fn test_sslmode_parses_all_libpq_values() {
        for (raw, expected) in [
            ("disable", SslMode::Disable),
            ("prefer", SslMode::Prefer),
            ("require", SslMode::Require),
            ("verify-ca", SslMode::VerifyCa),
            ("verify-full", SslMode::VerifyFull),
        ] {
            let db = parse_database(&format!("sslmode = \"{}\"", raw)).unwrap();
            assert_eq!(db.sslmode, expected, "sslmode = {}", raw);
            assert_eq!(db.sslmode.as_str(), raw);
        }
    }

    #[test]
    fn test_sslmode_rejects_unknown_value() {
        assert!(parse_database("sslmode = \"verify_full\"").is_err());
        assert!(parse_database("sslmode = \"on\"").is_err());
    }

    #[test]
    fn test_sslrootcert_parses() {
        let db = parse_database("sslmode = \"verify-full\"\nsslrootcert = \"/etc/ssl/pg-ca.pem\"")
            .unwrap();
        assert_eq!(db.sslmode, SslMode::VerifyFull);
        assert_eq!(db.sslrootcert.as_deref(), Some("/etc/ssl/pg-ca.pem"));
    }

    #[test]
    fn test_sslmode_maps_to_tokio_postgres_handshake_mode() {
        use tokio_postgres::config::SslMode as Pg;
        assert_eq!(SslMode::Disable.to_postgres(), Pg::Disable);
        assert_eq!(SslMode::Prefer.to_postgres(), Pg::Prefer);
        assert_eq!(SslMode::Require.to_postgres(), Pg::Require);
        assert_eq!(SslMode::VerifyCa.to_postgres(), Pg::Require);
        assert_eq!(SslMode::VerifyFull.to_postgres(), Pg::Require);
    }

    #[test]
    fn test_pg_config_carries_sslmode_and_unescaped_password() {
        let db = DatabaseConfig {
            host: "db".to_string(),
            port: 6543,
            user: "u".to_string(),
            password: "has space'quote".to_string(),
            password_env: None,
            dbname: "d".to_string(),
            pool_size: None,
            sslmode: SslMode::Require,
            sslrootcert: None,
            statement_timeout_ms: None,
            application_name: None,
            jit: false,
        };
        let cfg = db.pg_config();
        assert_eq!(cfg.get_ssl_mode(), tokio_postgres::config::SslMode::Require);
        assert_eq!(cfg.get_password(), Some(&b"has space'quote"[..]));
        assert_eq!(cfg.get_ports(), &[6543]);
        assert_eq!(cfg.get_dbname(), Some("d"));
    }

    #[test]
    fn session_settings_reach_the_connection_config() {
        let db = parse_database("").unwrap();
        let cfg = db.pg_config();
        assert_eq!(cfg.get_application_name(), None, "unset: as before");
        assert_eq!(cfg.get_options(), None, "no startup options: as before");
        assert_eq!(
            db.session_setup(),
            Some("SET jit = off"),
            "JIT off by default"
        );

        let db =
            parse_database("statement_timeout_ms = 600000\napplication_name = \"tile-build-7\"")
                .unwrap();
        assert_eq!(db.statement_timeout_ms, Some(600_000));
        let cfg = db.pg_config();
        assert_eq!(cfg.get_application_name(), Some("tile-build-7"));
        assert_eq!(cfg.get_options(), Some("-c statement_timeout=600000"));
        let shown = format!("{db:?}");
        assert!(
            shown.contains("tile-build-7") && !shown.contains("\"p\""),
            "{shown}"
        );
    }

    #[test]
    fn jit_true_keeps_the_servers_jit() {
        let db = parse_database("jit = true").unwrap();
        assert!(db.jit);
        assert_eq!(db.session_setup(), None);
        assert_eq!(db.pg_config().get_options(), None);
        let db = parse_database("jit = true\nstatement_timeout_ms = 5").unwrap();
        assert_eq!(db.pg_config().get_options(), Some("-c statement_timeout=5"));
        let db = parse_database("jit = false\nstatement_timeout_ms = 7").unwrap();
        assert_eq!(db.session_setup(), Some("SET jit = off"));
        assert_eq!(db.pg_config().get_options(), Some("-c statement_timeout=7"));
        // From the environment too, where every value is a string.
        let toml = format!(
            "[database]\nhost = \"db\"\nport = 5432\nuser = \"u\"\ndbname = \"d\"\n\n{ONE_SOURCE}"
        );
        let cfg = load_with_env(&toml, &[("TILES_DATABASE__JIT", "true")]).unwrap();
        assert!(cfg.database.jit);
        let cfg = load_with_env(&toml, &[]).unwrap();
        assert!(!cfg.database.jit);
    }

    #[test]
    fn a_source_database_inherits_jit_unless_it_sets_its_own() {
        let resolve = |default: &str, json: &str| {
            serde_json::from_str::<SourceDatabaseConfig>(json)
                .unwrap()
                .resolve_for_pool(&parse_database(default).unwrap())
                .unwrap()
                .jit
        };
        assert!(!resolve("", "{}"));
        assert!(resolve("jit = true", "{}"));
        assert!(!resolve("jit = true", r#"{"jit": false}"#));
        assert!(resolve("", r#"{"jit": true}"#));
    }

    #[test]
    fn a_source_database_inherits_session_settings_it_leaves_out() {
        let default =
            parse_database("statement_timeout_ms = 1000\napplication_name = \"base\"").unwrap();
        let resolve = |json: &str| {
            serde_json::from_str::<SourceDatabaseConfig>(json)
                .unwrap()
                .resolve(&default)
                .unwrap()
        };
        let inherited = resolve("{}");
        assert_eq!(inherited.statement_timeout_ms, Some(1000));
        assert_eq!(inherited.application_name.as_deref(), Some("base"));
        let own = resolve(r#"{"statement_timeout_ms": 0, "application_name": "own"}"#);
        assert_eq!(own.statement_timeout_ms, Some(0), "0 turns it off");
        assert_eq!(own.application_name.as_deref(), Some("own"));
    }

    #[test]
    fn a_source_pool_takes_only_the_sources_own_statement_timeout() {
        let default =
            parse_database("statement_timeout_ms = 600000\napplication_name = \"base\"").unwrap();
        let pooled = |json: &str| {
            serde_json::from_str::<SourceDatabaseConfig>(json)
                .unwrap()
                .resolve_for_pool(&default)
                .unwrap()
        };
        let inherited = pooled("{}");
        assert_eq!(
            inherited.statement_timeout_ms, None,
            "query_timeout_secs applies"
        );
        assert_eq!(inherited.application_name.as_deref(), Some("base"));
        assert_eq!(
            pooled(r#"{"statement_timeout_ms": 5000}"#).statement_timeout_ms,
            Some(5000)
        );
    }

    #[test]
    fn session_settings_the_server_would_refuse_or_change_are_refused() {
        let check = |json: &str| {
            serde_json::from_str::<SourceDatabaseConfig>(json)
                .unwrap()
                .validate("source \"s\": database")
        };
        assert!(check(
            r#"{"statement_timeout_ms": 2147483647, "application_name": "tile-build-1"}"#
        )
        .is_ok());
        for bad in [
            r#"{"statement_timeout_ms": 2147483648}"#,
            r#"{"application_name": ""}"#,
            r#"{"application_name": "caf\u00e9"}"#,
            r#"{"application_name": "a\nb"}"#,
        ] {
            assert!(check(bad).is_err(), "{bad}");
        }
        let long = format!(r#"{{"application_name": "{}"}}"#, "a".repeat(64));
        let err = check(&long).unwrap_err().to_string();
        assert!(err.contains("1-63 printable ASCII"), "{err}");
        // [database] too
        let mut config = sample_config(vec![]);
        config.admin = Some(AdminConfig {
            bind: "127.0.0.1:0".into(),
            token_env: None,
            cache_dir: "/tmp/x".into(),
            files_dir: None,
            password_env_prefix: None,
        });
        config.validate().unwrap();
        config.database.application_name = Some("x".repeat(64));
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("[database]"), "{err}");
    }

    #[test]
    fn an_empty_files_dir_is_refused() {
        let mut config = sample_config(vec![]);
        config.admin = Some(AdminConfig {
            bind: "127.0.0.1:0".into(),
            token_env: None,
            cache_dir: "/tmp/x".into(),
            files_dir: Some(" ".into()),
            password_env_prefix: None,
        });
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("files_dir"), "{err}");
    }

    // --- ServeConfig defaults ---

    #[test]
    fn test_serve_config_defaults() {
        let config = ServeConfig::default();
        assert_eq!(config.host, Some("127.0.0.1".to_string()));
        assert_eq!(config.port, Some(3000));
        assert_eq!(config.cors_origins, None);
    }

    // --- GenerationBackend defaults ---

    #[test]
    fn test_generation_backend_default_is_tippecanoe() {
        let backend = GenerationBackend::default();
        assert!(matches!(backend, GenerationBackend::Tippecanoe));
    }

    // --- find_source_for_layer with derived layers ---

    #[test]
    fn test_find_source_for_label_layer() {
        let mut source = sample_source("src", &["parks"]);
        source.layers[0].generate_label_points = true;
        let config = sample_config(vec![source]);

        let result = config.find_source_for_layer("parks_labels");
        assert!(result.is_some());
        assert_eq!(result.unwrap().name, "src");
    }

    #[test]
    fn test_find_source_for_boundary_layer() {
        let mut source = sample_source("src", &["parks"]);
        source.layers[0].generate_boundary_lines = true;
        let config = sample_config(vec![source]);

        let result = config.find_source_for_layer("parks_boundary");
        assert!(result.is_some());
        assert_eq!(result.unwrap().name, "src");
    }

    #[test]
    fn test_find_source_for_derived_layer_not_enabled() {
        let source = sample_source("src", &["parks"]);
        let config = sample_config(vec![source]);

        assert!(config.find_source_for_layer("parks_labels").is_none());
        assert!(config.find_source_for_layer("parks_boundary").is_none());
    }

    // --- SourceConfig::find_parent_layer_for_derived ---

    #[test]
    fn test_find_parent_layer_for_labels() {
        let mut source = sample_source("src", &["parks", "water"]);
        source.layers[0].generate_label_points = true;

        let parent = source.find_parent_layer_for_derived("parks_labels");
        assert!(parent.is_some());
        assert_eq!(parent.unwrap().name, "parks");
    }

    #[test]
    fn test_find_parent_layer_for_boundary() {
        let mut source = sample_source("src", &["parks"]);
        source.layers[0].generate_boundary_lines = true;

        let parent = source.find_parent_layer_for_derived("parks_boundary");
        assert!(parent.is_some());
        assert_eq!(parent.unwrap().name, "parks");
    }

    #[test]
    fn test_find_parent_layer_for_derived_not_found() {
        let source = sample_source("src", &["parks"]);
        assert!(source
            .find_parent_layer_for_derived("parks_labels")
            .is_none());
        assert!(source
            .find_parent_layer_for_derived("nonexistent_labels")
            .is_none());
    }

    // --- SourceConfig::all_layer_names ---

    #[test]
    fn test_all_layer_names_no_derived() {
        let source = sample_source("src", &["buildings", "roads"]);
        let names = source.all_layer_names();
        assert_eq!(names, vec!["buildings", "roads"]);
    }

    #[test]
    fn test_all_layer_names_with_derived() {
        let mut source = sample_source("src", &["parks", "water"]);
        source.layers[0].generate_label_points = true;
        source.layers[0].generate_boundary_lines = true;
        source.layers[1].generate_label_points = true;

        let names = source.all_layer_names();
        assert_eq!(
            names,
            vec![
                "parks",
                "parks_labels",
                "parks_boundary",
                "water",
                "water_labels"
            ]
        );
    }

    #[test]
    fn test_all_layer_names_empty() {
        let source = sample_source("src", &[]);
        let names = source.all_layer_names();
        assert!(names.is_empty());
    }

    // --- LayerConfig::geometry_columns ---

    #[test]
    fn test_geometry_columns_default() {
        let layer = sample_layer("test");
        let cols = layer.geometry_columns();
        assert_eq!(cols, vec!["geom".to_string()]);
    }

    #[test]
    fn test_geometry_columns_single_override() {
        let mut layer = sample_layer("test");
        layer.geometry_column = Some("the_geom".to_string());
        let cols = layer.geometry_columns();
        assert_eq!(cols, vec!["the_geom".to_string()]);
    }

    #[test]
    fn test_geometry_columns_multiple() {
        let mut layer = sample_layer("test");
        layer.geometry_columns = Some(vec!["geom".to_string(), "geom_simplified".to_string()]);
        let cols = layer.geometry_columns();
        assert_eq!(
            cols,
            vec!["geom".to_string(), "geom_simplified".to_string()]
        );
    }

    // --- PublishBackend ---

    #[test]
    fn test_publish_backend_default_is_none() {
        let backend = PublishBackend::default();
        assert!(matches!(backend, PublishBackend::None));
    }

    // --- SourceConfig::find_layer edge cases ---

    #[test]
    fn test_find_layer_does_not_match_derived_names() {
        let mut source = sample_source("src", &["parks"]);
        source.layers[0].generate_label_points = true;

        // find_layer only matches actual layer names, not derived
        assert!(source.find_layer("parks_labels").is_none());
        assert!(source.find_layer("parks").is_some());
    }

    // --- per-layer zoom range ---

    fn parse_config(toml: &str) -> anyhow::Result<AppConfig> {
        let dir = std::env::temp_dir().join(format!(
            "tilefeed-cfg-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, toml).unwrap();
        // Same parse and validation as load_config, without the TILES_*
        // environment layer, so the test can't pick up the runner's env.
        let result = config::Config::builder()
            .add_source(config::File::with_name(path.to_str().unwrap()))
            .build()
            .map_err(anyhow::Error::from)
            .and_then(|s| s.try_deserialize::<AppConfig>().map_err(Into::into))
            .and_then(|cfg| cfg.validate().map(|_| cfg));
        let _ = std::fs::remove_dir_all(&dir);
        result
    }

    // --- [database] password and the environment layer ---

    /// `load_config`, with `env` instead of the process's `TILES_*`.
    fn load_with_env(toml: &str, env: &[(&str, &str)]) -> anyhow::Result<AppConfig> {
        let dir = std::env::temp_dir().join(format!(
            "tilefeed-cfg-env-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, toml).unwrap();
        let map: config::Map<String, String> = env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let result = load_config_with(path.to_str().unwrap(), environment().source(Some(map)));
        let _ = std::fs::remove_dir_all(&dir);
        result
    }

    const ONE_SOURCE: &str = "[[sources]]\nname = \"s\"\nmbtiles_path = \"/tmp/s.mbtiles\"\n\
        min_zoom = 0\nmax_zoom = 4\n\n[[sources.layers]]\nname = \"l\"\ntable = \"t\"\n";

    #[test]
    fn nested_keys_are_overridden_by_double_underscore_variables() {
        let toml = format!(
            "tippecanoe_bin = \"tippecanoe\"\n\n[database]\nhost = \"db\"\nport = 5432\n\
             user = \"u\"\npassword = \"from-file\"\ndbname = \"d\"\n\n{ONE_SOURCE}"
        );
        let cfg = load_with_env(
            &toml,
            &[
                ("TILES_DATABASE__PASSWORD", "from-env"),
                ("TILES_DATABASE__PORT", "6543"),
                ("TILES_TIPPECANOE_BIN", "/opt/tippecanoe"),
                ("TILES_SERVE__CACHE__MAX_SIZE_MB", "64"),
                ("TILES_UPDATES__LISTEN", "false"),
            ],
        )
        .unwrap();
        assert_eq!(cfg.serve.cache.max_size_mb, Some(64));
        assert!(!cfg.updates.listen_enabled());
        assert_eq!(cfg.database.password, "from-env");
        assert_eq!(cfg.database.port, 6543);
        assert_eq!(cfg.database.host, "db");
        // A top-level key with `_` in its name is still one key.
        assert_eq!(cfg.tippecanoe_bin.as_deref(), Some("/opt/tippecanoe"));
    }

    #[test]
    fn list_keys_are_comma_separated_in_the_environment() {
        let toml = format!(
            "[database]\nhost = \"db\"\nport = 5432\nuser = \"u\"\ndbname = \"d\"\n\n\
             [publish]\nbackend = \"command\"\ncommand = \"true\"\n\n{ONE_SOURCE}"
        );
        let cfg = load_with_env(
            &toml,
            &[
                (
                    "TILES_SERVE__CORS_ORIGINS",
                    "https://a.example, https://b.example",
                ),
                ("TILES_WEBHOOK__URLS", "https://hooks.example/1"),
                ("TILES_PUBLISH__ARGS", "--flag,value"),
                // Strings stay strings, even when they look like numbers.
                ("TILES_DATABASE__PASSWORD", "0123"),
            ],
        )
        .unwrap();
        assert_eq!(
            cfg.serve.cors_origins,
            Some(vec![
                "https://a.example".to_string(),
                "https://b.example".to_string()
            ])
        );
        assert_eq!(
            cfg.webhook.urls,
            vec!["https://hooks.example/1".to_string()]
        );
        assert_eq!(
            cfg.publish.args,
            Some(vec!["--flag".to_string(), "value".to_string()])
        );
        assert_eq!(cfg.database.password, "0123");
        // In the file a list is still a list.
        let in_file = format!("{toml}\n[serve]\ncors_origins = \"https://a.example\"\n");
        assert!(load_with_env(&in_file, &[]).is_err());
    }

    /// Variables without `__` are top-level keys, as they always were; ones
    /// no key has are ignored (MapSocket's environment has these two).
    #[test]
    fn unknown_top_level_variables_are_ignored() {
        let toml = format!(
            "[database]\nhost = \"db\"\nport = 5432\nuser = \"u\"\npassword = \"p\"\n\
             dbname = \"d\"\n\n[serve]\npublic_url = \"https://tiles.example\"\n\n{ONE_SOURCE}"
        );
        let cfg = load_with_env(
            &toml,
            &[
                ("TILES_DOMAIN", "tiles.example.org"),
                ("TILES_PUBLIC_URL", "https://other.example"),
            ],
        )
        .unwrap();
        assert_eq!(cfg.database.password, "p");
        // `public_url` is `[serve]`'s: the top-level variable doesn't reach it.
        assert_eq!(
            cfg.serve.public_url.as_deref(),
            Some("https://tiles.example")
        );
    }

    #[test]
    fn database_password_is_optional_and_read_from_password_env() {
        let db = "[database]\nhost = \"db\"\nport = 5432\nuser = \"u\"\ndbname = \"d\"\n";
        // No password at all: none (trust, peer or certificate authentication).
        let cfg = load_with_env(&format!("{db}\n{ONE_SOURCE}"), &[]).unwrap();
        assert_eq!(cfg.database.password, "");

        // A variable no other test sets, so parallel tests can't race on it.
        let var = "TILEFEED_TEST_CONFIG_DATABASE_PASSWORD_ENV";
        std::env::set_var(var, "pw-from-env");
        let with_env = format!("{db}password_env = \"{var}\"\n\n{ONE_SOURCE}");
        let cfg = load_with_env(&with_env, &[]).unwrap();
        assert_eq!(cfg.database.password, "pw-from-env");
        assert_eq!(
            cfg.database.pg_config().get_password(),
            Some(&b"pw-from-env"[..])
        );
        let debug = format!("{:?}", cfg.database);
        assert!(!debug.contains("pw-from-env"), "{debug}");
        // Read once: the loaded config validates again.
        assert_eq!(cfg.database.password_env, None);
        cfg.validate().unwrap();
        // A source on the same server and role inherits it, as it would `password`.
        let source = SourceDatabaseConfig {
            dbname: Some("other".into()),
            ..Default::default()
        };
        assert_eq!(
            source.resolve(&cfg.database).unwrap().password,
            "pw-from-env"
        );
        assert_eq!(source.resolve(&cfg.database).unwrap().password_env, None);

        // `password = ""` counts as unset (configs had to write it before).
        let empty = format!("{db}password = \"\"\npassword_env = \"{var}\"\n\n{ONE_SOURCE}");
        assert_eq!(
            load_with_env(&empty, &[]).unwrap().database.password,
            "pw-from-env"
        );

        let both = format!("{db}password = \"x\"\npassword_env = \"{var}\"\n\n{ONE_SOURCE}");
        let err = load_with_env(&both, &[]).unwrap_err().to_string();
        assert!(err.contains("not both"), "{err}");

        let bad = format!("{db}password_env = \"NOT-A-NAME\"\n\n{ONE_SOURCE}");
        let err = load_with_env(&bad, &[]).unwrap_err().to_string();
        assert!(err.contains("must name an environment variable"), "{err}");

        let unset = "TILEFEED_TEST_CONFIG_DATABASE_PASSWORD_ENV_UNSET";
        let missing = format!("{db}password_env = \"{unset}\"\n\n{ONE_SOURCE}");
        let err = load_with_env(&missing, &[]).unwrap_err().to_string();
        assert!(err.contains(unset) && err.contains("not set"), "{err}");
    }

    // --- the memory backend ---

    fn memory_config(backend: &str, memory: &str, top: &str) -> anyhow::Result<AppConfig> {
        parse_config(&format!(
            r#"
{top}
[database]
host = "localhost"
port = 5432
user = "u"
password = ""
dbname = "d"

[[sources]]
name = "s"
mbtiles_path = "/tmp/s.mbtiles"
min_zoom = 2
max_zoom = 12
generation_backend = "{backend}"
[sources.memory]
{memory}

[[sources.layers]]
name = "l"
table = "t"
"#
        ))
    }

    #[test]
    fn memory_settings_parse_with_defaults() {
        let cfg = memory_config("memory", "", "").unwrap();
        let s = &cfg.sources[0];
        assert_eq!(s.generation_backend, GenerationBackend::Memory);
        assert!(s.uses_memory_encoder());
        assert_eq!(s.memory_limit_bytes(), 1024 * 1024 * 1024);
        assert_eq!(s.memory_fallback(), MemoryFallback::Fail);
        assert_eq!(s.memory_buffer_units(), 80.0);
        assert_eq!(s.prebuild_max_zoom(), None);
        assert_eq!(cfg.memory.max_concurrent_builds(), 1);
        assert_eq!(cfg.memory.memory_limit_bytes(), 4096 * 1024 * 1024);
        assert!(cfg.memory.threads() >= 1);
        assert_eq!(cfg.updates.low_zoom_max(), 4);
        assert_eq!(cfg.updates.low_zoom_debounce().as_millis(), 2000);

        let cfg = memory_config(
            "memory",
            "memory_limit_mb = 64\nfallback = \"native\"\nbuffer = 8\nbounds = [2.0, 48.0, 3.0, 49.0]\ntiny_polygons = \"accumulate\"",
            "[memory]\nmax_concurrent_builds = 2\nmemory_limit_mb = 256\nthreads = 3",
        )
        .unwrap();
        let s = &cfg.sources[0];
        assert_eq!(s.memory_limit_bytes(), 64 * 1024 * 1024);
        assert_eq!(s.memory_fallback(), MemoryFallback::Native);
        assert_eq!(s.memory_buffer_units(), 128.0);
        assert_eq!(s.memory.tiny_polygons, Some(TinyPolygons::Accumulate));
        assert_eq!(cfg.memory.max_concurrent_builds(), 2);
        assert_eq!(cfg.memory.threads(), 3);
    }

    #[test]
    fn memory_settings_are_checked() {
        let err = |backend: &str, memory: &str, top: &str| {
            format!("{:#}", memory_config(backend, memory, top).unwrap_err())
        };
        assert!(err("memory", "memory_limit_mb = 0", "").contains("memory_limit_mb"));
        assert!(err("memory", "max_tile_bytes = 10", "").contains("max_tile_bytes"));
        assert!(err("memory", "buffer = 300", "").contains("buffer"));
        assert!(err("memory", "bounds = [3.0, 48.0, 2.0, 49.0]", "").contains("bounds"));
        assert!(err("memory", "no_such = 1", "").contains("no_such"));
        assert!(err("memory", "prebuild_max_zoom = 6", "").contains("on_demand"));
        assert!(err("on_demand", "prebuild_max_zoom = 13", "").contains("outside"));
        assert!(err(
            "on_demand",
            "prebuild_max_zoom = 6\nfallback = \"native\"",
            ""
        )
        .contains("fallback is for"));
        assert!(err("auto", "fallback = \"fail\"", "").contains("fallback is for"));
        // auto draws with the memory encoder, takes [sources.memory]
        let cfg = memory_config("auto", "memory_limit_mb = 768", "").unwrap();
        assert!(cfg.sources[0].uses_memory_encoder());
        assert_eq!(cfg.sources[0].memory_limit_bytes(), 768 * 1024 * 1024);
        assert!(err("memory", "", "[memory]\nmax_concurrent_builds = 0")
            .contains("max_concurrent_builds"));
        // A pre-build draws with the memory encoder, on demand too
        let cfg = memory_config("on_demand", "prebuild_max_zoom = 6", "").unwrap();
        assert_eq!(cfg.sources[0].prebuild_max_zoom(), Some(6));
        assert!(cfg.sources[0].uses_memory_encoder());
        assert!(!memory_config("on_demand", "", "").unwrap().sources[0].uses_memory_encoder());
    }

    #[test]
    fn memory_settings_that_draw_differently() {
        let source =
            |memory: &str| memory_config("on_demand", memory, "").unwrap().sources[0].clone();
        let hybrid = source("prebuild_max_zoom = 6");
        // The budget changes how a build runs, not its tiles
        assert!(!hybrid.draws_differently(&source("prebuild_max_zoom = 6\nmemory_limit_mb = 10")));
        assert!(!hybrid.draws_differently(&source("prebuild_max_zoom = 8")));
        assert!(hybrid.draws_differently(&source("prebuild_max_zoom = 6\nbuffer = 1")));
        assert!(hybrid.draws_differently(&source("prebuild_max_zoom = 6\nmax_tile_features = 10")));
        // Clipped tiles against unclipped ones
        assert!(hybrid.draws_differently(&source("")));
        // Without the memory encoder its settings draw nothing
        assert!(!source("").draws_differently(&source("buffer = 1")));
    }

    #[test]
    fn updates_listen_defaults_on_and_can_be_turned_off() {
        let base = config_with_layer_zooms("");
        let cfg = parse_config(&base).unwrap();
        assert!(cfg.updates.listen_enabled());
        let off = format!("[updates]\nlisten = false\n{base}");
        let cfg = parse_config(&off).unwrap();
        assert!(!cfg.updates.listen_enabled());
    }

    fn config_with_layer_zooms(layer_zooms: &str) -> String {
        format!(
            r#"
[database]
host = "localhost"
port = 5432
user = "postgres"
password = ""
dbname = "tiles"

[[sources]]
name = "basemap"
mbtiles_path = "/tmp/basemap.mbtiles"
min_zoom = 2
max_zoom = 14

[[sources.layers]]
name = "roads"
table = "roads"
{layer_zooms}
"#
        )
    }

    #[test]
    fn label_points_list_makes_several_point_layers() {
        let cfg = parse_config(&config_with_layer_zooms(
            "generate_boundary_lines = true\nlabel_points = [{ method = \"centroid\", suffix = \"_centroids\" }, { suffix = \"_labels\" }]",
        ))
        .unwrap();
        let (source, layer) = (&cfg.sources[0], &cfg.sources[0].layers[0]);
        assert_eq!(
            layer.derived_layers(),
            vec![
                (
                    "roads_centroids".to_string(),
                    DerivedGeomType::LabelPoint(LabelPointMethod::Centroid)
                ),
                (
                    "roads_labels".to_string(),
                    DerivedGeomType::LabelPoint(LabelPointMethod::PointOnSurface)
                ),
                ("roads_boundary".to_string(), DerivedGeomType::BoundaryLine),
            ]
        );
        let names: Vec<String> = source
            .tile_layers_at_zoom(10)
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(
            names,
            vec!["roads", "roads_centroids", "roads_labels", "roads_boundary"]
        );
        assert_eq!(
            cfg.find_source_for_layer("roads_centroids")
                .map(|s| s.name.as_str()),
            Some("basemap")
        );
        let c = layer.label_point_sql("geom", LabelPointMethod::Centroid);
        assert!(c.starts_with("ST_Centroid("), "{c}");
    }

    #[test]
    fn label_points_list_is_validated() {
        let bad = |extra: &str| {
            parse_config(&config_with_layer_zooms(extra))
                .unwrap_err()
                .to_string()
        };
        assert!(bad("label_points = [{ suffix = \"centroids\" }]").contains("must start with _"));
        assert!(bad("label_points = [{ suffix = \"_a;drop\" }]").contains("must start with _"));
        assert!(bad(
            "label_points = [{ suffix = \"_x\" }, { method = \"centroid\", suffix = \"_x\" }]"
        )
        .contains("used twice"));
        assert!(
            bad("generate_boundary_lines = true\nlabel_points = [{ suffix = \"_boundary\" }]")
                .contains("used twice")
        );
        assert!(
            bad("generate_label_points = true\nlabel_points = [{ suffix = \"_x\" }]")
                .contains("not both")
        );
        assert!(
            bad("label_point_column = \"lg\"\nlabel_points = [{ suffix = \"_x\" }]")
                .contains("not both")
        );
        // A derived name that's another layer's name, or another layer's derived name.
        let with_second = |first: &str, second: &str| {
            parse_config(&format!(
                "{}\n[[sources.layers]]\nname = \"{second}\"\ntable = \"t2\"\n",
                config_with_layer_zooms(first)
            ))
        };
        let clash =
            |r: anyhow::Result<AppConfig>| r.unwrap_err().to_string().contains("is used twice");
        assert!(clash(with_second(
            "label_points = [{ suffix = \"_x\" }]",
            "roads_x"
        )));
        assert!(clash(with_second(
            "generate_label_points = true",
            "roads_labels"
        )));
        assert!(clash(with_second("", "roads")));
        assert!(with_second("label_points = [{ suffix = \"_x\" }]", "roads_y").is_ok());
        // The single-layer keys work as before.
        let cfg = parse_config(&config_with_layer_zooms(
            "generate_label_points = true\nlabel_point_method = \"centroid\"",
        ))
        .unwrap();
        assert_eq!(
            cfg.sources[0].layers[0].derived_layers(),
            vec![(
                "roads_labels".to_string(),
                DerivedGeomType::LabelPoint(LabelPointMethod::Centroid)
            )]
        );
    }

    #[test]
    fn updates_channel_defaults_and_is_validated() {
        let base = config_with_layer_zooms("");
        assert_eq!(
            parse_config(&base).unwrap().updates.channel(),
            "tile_update"
        );
        let own = format!("[updates]\nchannel = \"tile_update_3fa2b9\"\n{base}");
        assert_eq!(
            parse_config(&own).unwrap().updates.channel(),
            "tile_update_3fa2b9"
        );
        for bad in [
            "",
            "Tile",
            "9x",
            "a b",
            "x\\\"; NOTIFY y; --",
            &"a".repeat(64),
        ] {
            let t = format!("[updates]\nchannel = \"{bad}\"\n{base}");
            assert!(parse_config(&t).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn test_point_keep_fraction_follows_tippecanoes_drop_rate() {
        let cfg = parse_config(&config_with_layer_zooms("")).unwrap();
        let (source, layer) = (&cfg.sources[0], &cfg.sources[0].layers[0]);
        // Base zoom is the layer's max zoom (14): everything kept there.
        assert_eq!(source.point_keep_fraction(layer, 14), None);
        assert_eq!(source.point_keep_fraction(layer, 13), Some(0.4));
        let z10 = source.point_keep_fraction(layer, 10).unwrap();
        assert!((z10 - 2.5f64.powi(-4)).abs() < 1e-12, "{z10}");
        assert!(source.reduces_at_zoom(layer, 13));
        assert!(!source.reduces_at_zoom(layer, 14));

        // A layer's own max_zoom is its base zoom.
        let cfg = parse_config(&config_with_layer_zooms("max_zoom = 12")).unwrap();
        let (source, layer) = (&cfg.sources[0], &cfg.sources[0].layers[0]);
        assert_eq!(source.point_keep_fraction(layer, 12), None);
        assert_eq!(source.point_keep_fraction(layer, 11), Some(0.4));
    }

    #[test]
    fn test_drop_rate_and_reduction_opt_outs() {
        for keep_all in ["drop_rate = 1", "drop_rate = 0"] {
            let cfg = parse_config(&config_with_layer_zooms(keep_all)).unwrap();
            let (source, layer) = (&cfg.sources[0], &cfg.sources[0].layers[0]);
            assert_eq!(source.point_keep_fraction(layer, 3), None, "{keep_all}");
        }
        let cfg = parse_config(&config_with_layer_zooms("drop_rate = 4")).unwrap();
        let (source, layer) = (&cfg.sources[0], &cfg.sources[0].layers[0]);
        assert_eq!(source.point_keep_fraction(layer, 13), Some(0.25));

        let cfg = parse_config(&config_with_layer_zooms("reduce_low_zooms = false")).unwrap();
        let (source, layer) = (&cfg.sources[0], &cfg.sources[0].layers[0]);
        assert!(!source.reduces_at_zoom(layer, 3));
        assert!(source.point_keep_fraction(layer, 3).is_some());

        assert!(parse_config(&config_with_layer_zooms("drop_rate = -1")).is_err());
        assert!(parse_config(&config_with_layer_zooms("drop_rate = nan")).is_err());
        let source_rate = config_with_layer_zooms("").replace(
            "[[sources.layers]]",
            "[sources.tippecanoe]\ndrop_rate = inf\n\n[[sources.layers]]",
        );
        assert!(parse_config(&source_rate).is_err());
    }

    #[test]
    fn test_drop_rate_and_base_zoom_fall_back_to_tippecanoe_settings() {
        let mut source = sample_source("src", &["pts"]);
        source.tippecanoe.drop_rate = Some(2.0);
        source.tippecanoe.base_zoom = Some(10);
        let layer = source.layers[0].clone();
        assert_eq!(source.point_keep_fraction(&layer, 10), None);
        assert_eq!(source.point_keep_fraction(&layer, 12), None);
        assert_eq!(source.point_keep_fraction(&layer, 8), Some(0.25));
        // A base zoom past the layer's max_zoom stops at it: the layer still
        // draws every point at its deepest zoom.
        source.layers[0].max_zoom = Some(9);
        let layer = source.layers[0].clone();
        assert_eq!(source.base_zoom(&layer), 9);
        assert_eq!(source.point_keep_fraction(&layer, 9), None);
        source.layers[0].max_zoom = None;
        // The layer's own drop_rate wins.
        source.layers[0].drop_rate = Some(4.0);
        let layer = source.layers[0].clone();
        assert_eq!(source.point_keep_fraction(&layer, 9), Some(0.25));
    }

    #[test]
    fn test_gdal_sources_keep_every_point() {
        let mut source = sample_source("src", &["pts"]);
        source.layers[0].drop_rate = Some(4.0);
        let layer = source.layers[0].clone();
        assert!(source.point_keep_fraction(&layer, 2).is_some());
        source.generation_backend = GenerationBackend::Gdal;
        assert_eq!(source.point_keep_fraction(&layer, 2), None);
    }

    #[test]
    fn test_generator_buffers() {
        let mut source = sample_source("src", &["pts"]);
        source.generation_backend = GenerationBackend::Tippecanoe;
        assert_eq!(source.generator_buffer(), Some(5.0 / 256.0));
        source.tippecanoe.buffer = Some(64);
        assert_eq!(source.generator_buffer(), Some(0.25));
        assert!(source.generator_buffer_wraps());
        // Tippecanoe's --buffer in extra_args wins, the last one given.
        let args = |a: &[&str]| Some(a.iter().map(|s| s.to_string()).collect());
        for (extra, px) in [
            (&["--buffer=8"][..], 8.0),
            (&["--buffer", "9"][..], 9.0),
            (&["-b10"][..], 10.0),
            (&["-b", "11"][..], 11.0),
            (
                &["-b", "11", "--drop-densest-as-needed", "--buffer=12"][..],
                12.0,
            ),
            (&["--buffer=0"][..], 0.0),
            (&["--base-zoom=5", "-B6"][..], 64.0),
        ] {
            source.tippecanoe.extra_args = args(extra);
            assert_eq!(source.generator_buffer(), Some(px / 256.0), "{extra:?}");
        }
        source.tippecanoe.extra_args = None;
        source.generation_backend = GenerationBackend::Gdal;
        assert_eq!(source.generator_buffer(), Some(80.0 / 4096.0));
        assert!(!source.generator_buffer_wraps());
        for backend in [
            GenerationBackend::Native,
            GenerationBackend::Memory,
            GenerationBackend::Auto,
            GenerationBackend::OnDemand,
        ] {
            source.generation_backend = backend;
            assert_eq!(source.generator_buffer(), None);
        }
    }

    #[test]
    fn test_tile_layers_carry_the_thinning_of_their_layer() {
        let mut source = sample_source("src", &["parks"]);
        source.layers[0].generate_label_points = true;
        let at13 = source.tile_layers_at_zoom(13);
        assert_eq!(at13.len(), 2);
        assert!(at13
            .iter()
            .all(|tl| tl.point_keep == Some(0.4) && tl.reduce));
        let at14 = source.tile_layers_at_zoom(14);
        assert!(at14.iter().all(|tl| tl.point_keep.is_none() && !tl.reduce));
    }

    #[test]
    fn test_layer_zoom_range_parses() {
        let cfg = parse_config(&config_with_layer_zooms("min_zoom = 10\nmax_zoom = 12")).unwrap();
        let source = &cfg.sources[0];
        let layer = &source.layers[0];
        assert_eq!(layer.min_zoom, Some(10));
        assert_eq!(layer.max_zoom, Some(12));
        assert_eq!(source.layer_zoom_range(layer), (10, 12));
        assert_eq!(source.layer_zoom_override(layer), Some((10, 12)));
    }

    #[test]
    fn test_layer_zoom_range_defaults_to_source_range() {
        let cfg = parse_config(&config_with_layer_zooms("")).unwrap();
        let source = &cfg.sources[0];
        let layer = &source.layers[0];
        assert_eq!(layer.min_zoom, None);
        assert_eq!(layer.max_zoom, None);
        assert_eq!(source.layer_zoom_range(layer), (2, 14));
        assert_eq!(source.layer_zoom_override(layer), None);
        assert!(source.layer_applies_at_zoom(layer, 2));
        assert!(source.layer_applies_at_zoom(layer, 14));
    }

    #[test]
    fn test_layer_zoom_range_one_sided() {
        let cfg = parse_config(&config_with_layer_zooms("min_zoom = 10")).unwrap();
        let source = &cfg.sources[0];
        assert_eq!(source.layer_zoom_range(&source.layers[0]), (10, 14));

        let cfg = parse_config(&config_with_layer_zooms("max_zoom = 6")).unwrap();
        let source = &cfg.sources[0];
        assert_eq!(source.layer_zoom_range(&source.layers[0]), (2, 6));
    }

    #[test]
    fn test_layer_zoom_range_equal_to_source_range_is_no_override() {
        let cfg = parse_config(&config_with_layer_zooms("min_zoom = 2\nmax_zoom = 14")).unwrap();
        let source = &cfg.sources[0];
        assert_eq!(source.layer_zoom_override(&source.layers[0]), None);
    }

    #[test]
    fn test_layer_zoom_range_rejects_min_above_max() {
        let err = parse_config(&config_with_layer_zooms("min_zoom = 12\nmax_zoom = 10"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("'roads'"), "{err}");
        assert!(
            err.contains("min_zoom 12 is greater than max_zoom 10"),
            "{err}"
        );
    }

    #[test]
    fn test_layer_zoom_range_rejects_min_above_implied_max() {
        // min_zoom alone, above the source's max_zoom
        let err = parse_config(&config_with_layer_zooms("min_zoom = 15"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("'roads'"), "{err}");
        assert!(err.contains("min_zoom 15 is outside"), "{err}");
    }

    #[test]
    fn test_layer_zoom_range_rejects_below_source_min() {
        let err = parse_config(&config_with_layer_zooms("min_zoom = 0"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("layer 'roads' in source 'basemap'"), "{err}");
        assert!(
            err.contains("min_zoom 0 is outside the source's zoom range 2..=14"),
            "{err}"
        );
    }

    #[test]
    fn test_layer_zoom_range_rejects_above_source_max() {
        let err = parse_config(&config_with_layer_zooms("max_zoom = 16"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("max_zoom 16 is outside"), "{err}");
    }

    #[test]
    fn test_layer_zoom_range_rejects_max_below_source_min() {
        let err = parse_config(&config_with_layer_zooms("max_zoom = 1"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("max_zoom 1 is outside"), "{err}");
    }

    #[test]
    fn test_layers_at_zoom_filters_by_range() {
        let mut source = sample_source("src", &["base", "detail", "overview"]);
        source.layers[1].min_zoom = Some(10);
        source.layers[2].max_zoom = Some(5);
        source.validate_layer_zooms().unwrap();

        let names =
            |z: u8| -> Vec<&str> { source.layers_at_zoom(z).map(|l| l.name.as_str()).collect() };
        assert_eq!(names(0), vec!["base", "overview"]);
        assert_eq!(names(5), vec!["base", "overview"]);
        assert_eq!(names(6), vec!["base"]);
        assert_eq!(names(10), vec!["base", "detail"]);
        assert_eq!(names(14), vec!["base", "detail"]);
    }

    #[test]
    fn test_tile_layers_at_zoom_derived_layers_inherit_parent_range() {
        let mut source = sample_source("src", &["parks", "roads"]);
        source.layers[0].generate_label_points = true;
        source.layers[0].generate_boundary_lines = true;
        source.layers[0].min_zoom = Some(8);
        source.layers[0].max_zoom = Some(12);

        let names = |z: u8| -> Vec<String> {
            source
                .tile_layers_at_zoom(z)
                .into_iter()
                .map(|tl| tl.name)
                .collect()
        };
        assert_eq!(names(7), vec!["roads"]);
        assert_eq!(
            names(8),
            vec!["parks", "parks_labels", "parks_boundary", "roads"]
        );
        assert_eq!(
            names(12),
            vec!["parks", "parks_labels", "parks_boundary", "roads"]
        );
        assert_eq!(names(13), vec!["roads"]);

        let derived: Vec<Option<DerivedGeomType>> = source
            .tile_layers_at_zoom(8)
            .into_iter()
            .map(|tl| tl.derived)
            .collect();
        assert_eq!(
            derived,
            vec![
                None,
                Some(DerivedGeomType::LabelPoint(
                    LabelPointMethod::PointOnSurface
                )),
                Some(DerivedGeomType::BoundaryLine),
                None
            ]
        );
    }

    #[test]
    fn test_tile_layers_at_zoom_empty_when_no_layer_covers_zoom() {
        let mut source = sample_source("src", &["detail"]);
        source.layers[0].min_zoom = Some(10);
        assert!(source.tile_layers_at_zoom(9).is_empty());
        assert_eq!(source.tile_layers_at_zoom(10).len(), 1);
    }

    // --- Example config loading tests ---

    #[test]
    fn test_load_local_parks_config() {
        let cfg = load_config("examples/local-parks/config").unwrap();
        assert_eq!(cfg.sources.len(), 1);
        assert_eq!(cfg.sources[0].name, "parks");
        assert_eq!(cfg.sources[0].layers.len(), 2);
        assert_eq!(cfg.sources[0].layers[0].name, "parks");
        assert_eq!(cfg.sources[0].layers[1].name, "trails");
        assert!(matches!(
            cfg.sources[0].generation_backend,
            GenerationBackend::Tippecanoe
        ));
        assert!(matches!(cfg.publish.backend, PublishBackend::Local));
    }

    #[test]
    fn test_load_serve_simplification_config() {
        let cfg = load_config("examples/serve-with-simplification/config").unwrap();
        assert_eq!(cfg.sources[0].layers[0].name, "parks");
        assert_eq!(
            cfg.sources[0].layers[0].filter,
            Some("type != 'private'".to_string())
        );
        assert!(cfg.sources[0].layers[0].simplify_tolerance.is_some());
        assert!(cfg.sources[0].layers[0].property_rules.is_some());
        assert!(cfg.sources[0].layers[0].generate_label_points);
        assert!(cfg.sources[0].layers[0].generate_boundary_lines);
        assert_eq!(cfg.serve.port, Some(3000));
        assert_eq!(
            cfg.serve.cors_origins,
            Some(vec!["http://localhost:8080".to_string()])
        );
    }

    #[test]
    fn test_load_ogr_fdw_config() {
        let cfg = load_config("examples/ogr-fdw/config").unwrap();
        assert_eq!(cfg.sources[0].name, "buildings");
        assert_eq!(
            cfg.sources[0].layers[0].id_column,
            Some("ogc_fid".to_string())
        );
        assert!(cfg.sources[0].tippecanoe.drop_densest_as_needed == Some(true));
        assert!(cfg.sources[0].tippecanoe.no_tile_size_limit == Some(true));
    }

    #[test]
    fn test_load_native_generation_config() {
        let cfg = load_config("examples/native-generation/config").unwrap();
        assert_eq!(cfg.sources[0].name, "parks");
        assert!(matches!(
            cfg.sources[0].generation_backend,
            GenerationBackend::Native
        ));
        assert_eq!(cfg.sources[0].max_zoom, 8);
        assert!(cfg.sources[0].layers[0].generate_label_points);
    }

    #[test]
    fn test_load_gdal_generation_config() {
        let cfg = load_config("examples/gdal-generation/config").unwrap();
        assert_eq!(cfg.sources[0].name, "districts");
        assert!(matches!(
            cfg.sources[0].generation_backend,
            GenerationBackend::Gdal
        ));
        assert_eq!(cfg.sources[0].max_zoom, 12);
        assert!(cfg.sources[0].layers[0].generate_label_points);
        assert_eq!(
            cfg.sources[0].layers[0].properties,
            Some(vec![
                "name".to_string(),
                "population".to_string(),
                "area_sqkm".to_string()
            ])
        );
    }

    #[test]
    fn test_load_multi_source_config() {
        let cfg = load_config("examples/multi-source/config").unwrap();
        assert_eq!(cfg.sources.len(), 2);
        // Source 1: basemap with tippecanoe
        assert_eq!(cfg.sources[0].name, "basemap");
        assert!(matches!(
            cfg.sources[0].generation_backend,
            GenerationBackend::Tippecanoe
        ));
        assert_eq!(cfg.sources[0].layers.len(), 2);
        assert!(cfg.sources[0].layers[0].generate_label_points);
        assert!(cfg.sources[0].layers[0].generate_boundary_lines);
        assert!(cfg.sources[0].layers[0].simplify_tolerance.is_some());
        assert!(cfg.sources[0].layers[0].property_rules.is_some());
        assert!(cfg.sources[0].layers[1].property_rules.is_some());
        // Source 2: POI with native
        assert_eq!(cfg.sources[1].name, "poi");
        assert!(matches!(
            cfg.sources[1].generation_backend,
            GenerationBackend::Native
        ));
        assert_eq!(cfg.sources[1].min_zoom, 10);
        assert_eq!(cfg.sources[1].max_zoom, 16);
        // Serve config
        assert_eq!(cfg.serve.host, Some("0.0.0.0".to_string()));
        assert_eq!(cfg.serve.cors_origins.as_ref().unwrap().len(), 2);
    }

    #[test]
    fn test_load_s3_publish_config() {
        let cfg = load_config("examples/s3-publish/config").unwrap();
        assert!(matches!(cfg.publish.backend, PublishBackend::S3));
        assert!(cfg
            .publish
            .destination
            .as_ref()
            .unwrap()
            .starts_with("s3://"));
        assert!(cfg.publish.publish_on_generate_enabled());
        assert!(cfg.publish.publish_on_update_enabled());
    }

    #[test]
    fn test_load_mapbox_publish_config() {
        let cfg = load_config("examples/mapbox-publish/config").unwrap();
        assert!(matches!(cfg.publish.backend, PublishBackend::Mapbox));
        assert_eq!(
            cfg.publish.mapbox_tileset_id,
            Some("username.basemap".to_string())
        );
        assert!(cfg.publish.mapbox_token.is_some());
        assert!(cfg.publish.publish_on_generate_enabled());
        assert!(!cfg.publish.publish_on_update_enabled());
        assert!(cfg.sources[0].layers[0].generate_label_points);
    }

    #[test]
    fn test_load_webhook_sse_config() {
        let cfg = load_config("examples/webhook-sse/config").unwrap();
        assert!(cfg.webhook.is_configured());
        assert_eq!(cfg.webhook.urls.len(), 1);
        assert_eq!(
            cfg.webhook.urls[0],
            "http://localhost:9000/hooks/tile-update"
        );
        assert_eq!(cfg.webhook.timeout_ms, Some(5000));
        assert_eq!(cfg.webhook.retry_count, Some(2));
        assert!(cfg.webhook.on_generate_enabled());
        assert!(cfg.webhook.on_update_enabled());
        assert!(cfg.webhook.secret.is_none());
        assert_eq!(cfg.webhook.cooldown_secs, Some(300));
    }

    #[test]
    fn test_webhook_config_defaults() {
        let config = WebhookConfig::default();
        assert!(config.urls.is_empty());
        assert!(!config.is_configured());
        assert!(config.on_generate_enabled());
        assert!(config.on_update_enabled());
        assert_eq!(config.timeout_ms, Some(5000));
        assert_eq!(config.retry_count, Some(2));
        assert!(config.secret.is_none());
        assert!(config.cooldown_secs.is_none());
    }

    // --- metrics config ---

    #[test]
    fn test_metrics_config_defaults() {
        let config = MetricsConfig::default();
        assert!(config.enabled());
        assert_eq!(config.path(), "/metrics");
        assert!(config.port.is_none());
    }

    #[test]
    fn test_metrics_enabled_by_default_for_existing_configs() {
        // Configs written before [metrics] existed should still expose metrics
        let cfg = load_config("examples/local-parks/config").unwrap();
        assert!(cfg.metrics.enabled());
        assert_eq!(cfg.metrics.path(), "/metrics");
    }

    #[test]
    fn test_metrics_path_normalizes_leading_slash() {
        let config = MetricsConfig {
            enabled: Some(true),
            path: Some("internal/metrics".to_string()),
            host: None,
            port: None,
        };
        assert_eq!(config.path(), "/internal/metrics");
    }

    #[test]
    fn test_metrics_path_falls_back_when_blank() {
        let config = MetricsConfig {
            enabled: None,
            path: Some("   ".to_string()),
            host: None,
            port: None,
        };
        assert_eq!(config.path(), "/metrics");
        // enabled defaults to true when unset
        assert!(config.enabled());
    }

    #[test]
    fn test_metrics_can_be_disabled() {
        let config = MetricsConfig {
            enabled: Some(false),
            path: None,
            host: None,
            port: None,
        };
        assert!(!config.enabled());
    }

    #[test]
    fn test_metrics_addr_defaults_host_to_serve_host() {
        let mut cfg = sample_config(vec![sample_source("a", &["l"])]);
        cfg.serve.host = Some("0.0.0.0".to_string());
        cfg.metrics.port = Some(9090);

        assert_eq!(cfg.metrics_addr(), Some(("0.0.0.0".to_string(), 9090)));
    }

    #[test]
    fn test_separate_metrics_port_takes_endpoint_off_the_tile_server() {
        let mut cfg = sample_config(vec![sample_source("a", &["l"])]);
        cfg.serve.port = Some(3000);
        cfg.metrics.port = Some(9090);

        assert!(!cfg.metrics_addr_is_serve_addr());
        assert!(!cfg.metrics_on_tile_server());
    }

    #[test]
    fn test_metrics_port_matching_serve_port_stays_on_the_tile_server() {
        // Both would bind the same socket; the tile server wins and the
        // standalone listener is skipped rather than failing to bind.
        let mut cfg = sample_config(vec![sample_source("a", &["l"])]);
        cfg.serve.host = Some("127.0.0.1".to_string());
        cfg.serve.port = Some(3000);
        cfg.metrics.port = Some(3000);

        assert!(cfg.metrics_addr_is_serve_addr());
        assert!(cfg.metrics_on_tile_server());
    }

    #[test]
    fn test_metrics_on_tile_server_by_default() {
        let cfg = sample_config(vec![sample_source("a", &["l"])]);
        assert!(cfg.metrics_addr().is_none());
        assert!(cfg.metrics_on_tile_server());
    }

    #[test]
    fn test_disabled_metrics_have_no_address_and_no_route() {
        let mut cfg = sample_config(vec![sample_source("a", &["l"])]);
        cfg.metrics.enabled = Some(false);
        cfg.metrics.port = Some(9090);

        assert!(cfg.metrics_addr().is_none());
        assert!(!cfg.metrics_on_tile_server());
    }

    #[test]
    fn test_serve_config_accessor_defaults() {
        let cfg = ServeConfig {
            host: None,
            port: None,
            cors_origins: None,
            ..Default::default()
        };
        assert_eq!(cfg.host(), "127.0.0.1");
        assert_eq!(cfg.port(), 3000);
    }

    #[test]
    fn test_load_metrics_config() {
        let cfg = load_config("examples/metrics/config").unwrap();
        assert!(cfg.metrics.enabled());
        assert_eq!(cfg.metrics.port, Some(9090));
        assert_eq!(cfg.metrics.host, Some("0.0.0.0".to_string()));
        assert_eq!(cfg.metrics.path(), "/metrics");
    }

    #[test]
    fn test_webhook_not_configured_by_default() {
        // Existing configs without [webhook] should still load fine
        let cfg = load_config("examples/local-parks/config").unwrap();
        assert!(!cfg.webhook.is_configured());
    }

    #[test]
    fn test_load_custom_command_config() {
        let cfg = load_config("examples/custom-command/config").unwrap();
        assert!(matches!(cfg.publish.backend, PublishBackend::Command));
        assert_eq!(cfg.publish.command, Some("rsync".to_string()));
        assert_eq!(
            cfg.publish.args,
            Some(vec!["-avz".to_string(), "--progress".to_string()])
        );
        assert!(matches!(
            cfg.sources[0].generation_backend,
            GenerationBackend::Native
        ));
        assert_eq!(
            cfg.sources[0].layers[0].filter,
            Some("type IN ('national', 'state')".to_string())
        );
    }
}
