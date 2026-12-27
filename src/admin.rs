//! The admin API (`[admin]`): add, replace and remove sources while `serve`
//! runs. See `docs/admin-api.md` for the contract.
//!
//! It listens on an address of its own (a private TCP address or a Unix
//! socket), never on the tile port, and every request carries the bearer
//! token from `[admin] token_env`. Definitions are not persisted: whatever
//! manages the sources PUTs them again after a restart. Pre-builds keep
//! their work files and crash journals under `cache_dir/builds`, so a re-PUT
//! of the same definition after a restart resumes its build.
//!
//! A PUT is validated exactly as a `[[sources]]` entry of the config file is
//! (plus the rules below), and prepared (its pool built, its MBTiles opened
//! or created, an on-demand source's extent read) before anything changes, so
//! a bad PUT leaves the running source as it was. Then the new definition is
//! swapped in whole: requests that resolved the old one finish on it, new
//! ones get the new one, and no other source is touched.
//!
//! Rules for admin sources on top of the config file's:
//! - the id is `[a-z0-9][a-z0-9_-]{0,63}`, and `name` (when given) matches it;
//! - `mbtiles_path` is relative to `[admin] files_dir` when set, else to
//!   `[admin] cache_dir` (default `{id}.mbtiles`), and can't leave it;
//! - unknown keys are an error, so a typo doesn't fall back to a default;
//! - no `watch_files`, and `database.password_env` must start with
//!   `[admin] password_env_prefix`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use axum::{
    body::Bytes,
    extract::{Path as UrlPath, Request, State},
    http::{header, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, OwnedMutexGuard};
use tracing::{info, warn};

use crate::cache::TileCache;
use crate::config::{AdminConfig, AppConfig, SourceConfig};
use crate::mbtiles::MbtilesStore;
use crate::memory::status::Phase;
use crate::metrics::metrics;
use crate::pools::Pools;
use crate::registry::{remove_mbtiles_files, LiveSource, Origin, Registry, SourceParts};

/// Shortest token the admin API accepts.
const MIN_TOKEN_LEN: usize = 16;

/// Longest source id.
const MAX_ID_LEN: usize = 64;

/// Whether `id` may name an admin source: lowercase letters, digits, `_` and
/// `-`, starting with a letter or digit, at most 64. It appears in tile URLs
/// and in a file name under the cache directory, so nothing that could be a
/// path (`/`, `.`, `..`), differ only by case on a case-insensitive disk, or
/// need escaping in a URL.
pub fn valid_source_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID_LEN
        && id.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// `mbtiles_path` of an admin source, relative to `dir` (the files
/// directory, else the cache directory; `what` names it in the error):
/// segments of `[a-z0-9_.-]` not starting with `.` (so never `.` or `..`),
/// ending in `.mbtiles`. Returns the path under `dir`.
pub fn cache_path(dir: &Path, relative: &str, what: &str) -> Result<PathBuf, String> {
    let plain_segment = |s: &str| {
        !s.is_empty()
            && !s.starts_with('.')
            && s.chars().all(|c| {
                c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-' | '.')
            })
    };
    let ok = relative.len() <= 255
        && relative.ends_with(".mbtiles")
        && relative.split('/').all(plain_segment);
    if !ok {
        return Err(format!(
            "mbtiles_path {relative:?} must be a relative path inside {what}: \
             lowercase letters, digits, _, - and . (no segment starting with .), ending in .mbtiles"
        ));
    }
    Ok(dir.join(relative))
}

/// Constant-time comparison of a presented token with the expected one's
/// digest: both are hashed first, so neither length nor content leaks
/// through timing.
fn token_matches(presented: &str, expected: &[u8; 32]) -> bool {
    let presented: [u8; 32] = Sha256::digest(presented.as_bytes()).into();
    presented
        .iter()
        .zip(expected)
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

/// An admin API error: an HTTP status, a stable `code`, and a message.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl ApiError {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }

    fn bad_request(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code, message)
    }

    fn not_found(id: &str) -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("no source {id:?}"),
        )
    }

    /// An error preparing a source against its database: rejected by the
    /// server (a missing table, a failed login: the definition's fault) or
    /// not reached at all (down, too slow: try again).
    fn from_database(error: anyhow::Error) -> Self {
        let rejected = error.chain().any(|cause| {
            cause
                .downcast_ref::<tokio_postgres::Error>()
                .is_some_and(|e| e.code().is_some())
        });
        let message = format!("{error:#}");
        if rejected {
            Self::new(StatusCode::UNPROCESSABLE_ENTITY, "database_error", message)
        } else {
            Self::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "database_unavailable",
                message,
            )
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = json!({ "error": { "code": self.code, "message": self.message } });
        (self.status, axum::Json(body)).into_response()
    }
}

/// One lock per source id, so PUT and DELETE of one id run one at a time
/// while other ids (whose databases may be slow) go on in parallel.
#[derive(Default)]
struct KeyedLocks(std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>);

struct KeyGuard<'a> {
    locks: &'a KeyedLocks,
    key: String,
    mutex: Arc<Mutex<()>>,
    guard: Option<OwnedMutexGuard<()>>,
}

impl KeyedLocks {
    async fn lock(&self, key: &str) -> KeyGuard<'_> {
        let mutex = self
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key.to_string())
            .or_default()
            .clone();
        let guard = mutex.clone().lock_owned().await;
        KeyGuard {
            locks: self,
            key: key.to_string(),
            mutex,
            guard: Some(guard),
        }
    }
}

impl Drop for KeyGuard<'_> {
    fn drop(&mut self) {
        self.guard.take();
        let mut map = self.locks.0.lock().unwrap_or_else(|e| e.into_inner());
        // The map's and ours: nobody else holds or waits for it.
        if Arc::strong_count(&self.mutex) == 2 {
            map.remove(&self.key);
        }
    }
}

struct Admin {
    config: Arc<AppConfig>,
    admin: AdminConfig,
    registry: Arc<Registry>,
    pools: Arc<Pools>,
    cache: Option<Arc<TileCache>>,
    /// `[admin] cache_dir`, canonical.
    cache_dir: PathBuf,
    /// `[admin] files_dir`, canonical, when set.
    files_dir: Option<PathBuf>,
    token: [u8; 32],
    locks: KeyedLocks,
    /// MBTiles paths claimed by PUTs in progress, with the id claiming each.
    claims: std::sync::Mutex<HashMap<PathBuf, String>>,
    /// Numbers the render cache files of on-demand sources.
    next_file: std::sync::atomic::AtomicU64,
}

/// Where on-demand admin sources keep their render caches, under
/// `cache_dir`. tilefeed owns it: it is emptied at startup.
const ON_DEMAND_DIR: &str = "on_demand";

/// Where pre-builds of admin sources keep their work files and journals,
/// under `cache_dir`, by source id and definition fingerprint. Startup
/// removes the work files (the data may have changed while nothing
/// listened) and keeps the journals, so a definition that crashed the
/// process steps down when it is PUT again.
const BUILDS_DIR: &str = "builds";

/// A work file whose source isn't PUT again within this long after a
/// restart (or whose definition changed) is removed.
const BUILD_GRACE: std::time::Duration = std::time::Duration::from_secs(3600);

/// The admin API, built and ready to bind.
pub struct AdminServer {
    state: Arc<Admin>,
    router: Router,
    bind: String,
    unix_socket: Option<PathBuf>,
}

/// Build the admin API: read the token, create the cache directory.
/// Fails (and so stops startup) without a usable token.
pub fn build_admin(
    config: Arc<AppConfig>,
    registry: Arc<Registry>,
    pools: Arc<Pools>,
    cache: Option<Arc<TileCache>>,
) -> Result<AdminServer> {
    let admin = config.admin.clone().context("[admin] is not configured")?;
    let token_env = admin.token_env();
    crate::child_env::hide(token_env);
    let token = std::env::var(token_env).unwrap_or_default();
    if token.trim().len() < MIN_TOKEN_LEN {
        bail!(
            "[admin] needs a bearer token of at least {MIN_TOKEN_LEN} characters in the environment variable {token_env}; \
             the admin API does not start without one"
        );
    }
    build_admin_with_token(config, registry, pools, cache, &token)
}

/// `[admin] files_dir`, canonical: an existing directory, never created
/// (a typo would otherwise serve from an empty directory), and not one of
/// the directories tilefeed empties under `cache_dir`.
fn files_dir(dir: &str, cache_dir: &Path) -> Result<PathBuf> {
    let canonical = std::fs::canonicalize(dir)
        .with_context(|| format!("[admin] files_dir {dir} must be an existing directory"))?;
    if !canonical.is_dir() {
        bail!("[admin] files_dir {dir} is not a directory");
    }
    for owned in [ON_DEMAND_DIR, BUILDS_DIR] {
        if canonical.starts_with(cache_dir.join(owned)) {
            bail!(
                "[admin] files_dir {dir} can't be inside cache_dir/{owned}, which tilefeed empties"
            );
        }
    }
    Ok(canonical)
}

/// [`build_admin`] with the token given rather than read from the environment.
fn build_admin_with_token(
    config: Arc<AppConfig>,
    registry: Arc<Registry>,
    pools: Arc<Pools>,
    cache: Option<Arc<TileCache>>,
    token: &str,
) -> Result<AdminServer> {
    let admin = config.admin.clone().context("[admin] is not configured")?;
    if token.trim().len() < MIN_TOKEN_LEN {
        bail!("the admin token must be at least {MIN_TOKEN_LEN} characters");
    }
    std::fs::create_dir_all(&admin.cache_dir)
        .with_context(|| format!("[admin] cache_dir {} can't be created", admin.cache_dir))?;
    let cache_dir = std::fs::canonicalize(&admin.cache_dir)
        .with_context(|| format!("[admin] cache_dir {}", admin.cache_dir))?;
    let files_dir = admin
        .files_dir
        .as_deref()
        .map(|dir| files_dir(dir, &cache_dir))
        .transpose()?;
    // Render caches of a previous run: nothing is persisted, and their data
    // may have changed while nothing was listening.
    let renders = cache_dir.join(ON_DEMAND_DIR);
    std::fs::create_dir_all(&renders)
        .with_context(|| format!("Can't create {}", renders.display()))?;
    for entry in std::fs::read_dir(&renders)?.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let ours = [
            ".mbtiles",
            ".mbtiles-wal",
            ".mbtiles-shm",
            ".mbtiles-journal",
        ]
        .iter()
        .any(|ext| name.ends_with(ext));
        if ours && entry.file_type().is_ok_and(|t| t.is_file()) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    let builds = cache_dir.join(BUILDS_DIR);
    std::fs::create_dir_all(&builds)
        .with_context(|| format!("Can't create {}", builds.display()))?;
    // Work files (with their SQLite companions); not the journals, nor one
    // another tilefeed process sharing this cache_dir is building into.
    let mut stale = 0;
    for entry in std::fs::read_dir(&builds)?.flatten() {
        let path = entry.path();
        let name = path.to_string_lossy().to_string();
        if name.ends_with(".prebuild") {
            match crate::memory::crash::remove_unless_in_use(&path, false) {
                crate::memory::crash::Removal::Removed => stale += 1,
                crate::memory::crash::Removal::InUse => info!(
                    "Leaving {}, which another tilefeed process is building into",
                    path.display()
                ),
                crate::memory::crash::Removal::Absent => {}
            }
        } else if let Some(work) = ["-wal", "-shm", "-journal"]
            .iter()
            .find_map(|s| name.strip_suffix(s))
            .filter(|w| w.ends_with(".prebuild"))
        {
            // Companions of a work file that's gone.
            if !Path::new(work).exists() && std::fs::remove_file(&path).is_ok() {
                stale += 1;
            }
        }
    }
    if stale > 0 {
        info!(
            "Removed {stale} pre-build work file(s) an earlier run left in {}; \
             pre-builds start afresh",
            builds.display()
        );
    }

    let state = Arc::new(Admin {
        config: config.clone(),
        admin: admin.clone(),
        registry,
        pools,
        cache,
        cache_dir,
        files_dir,
        token: Sha256::digest(token.trim().as_bytes()).into(),
        locks: KeyedLocks::default(),
        claims: Default::default(),
        next_file: Default::default(),
    });
    Ok(AdminServer {
        router: router(state.clone()),
        state,
        bind: admin.bind.trim().to_string(),
        unix_socket: admin.unix_socket().map(PathBuf::from),
    })
}

fn router(state: Arc<Admin>) -> Router {
    Router::new()
        .route("/admin/health", get(health))
        .route("/admin/sources", get(list_sources))
        .route(
            "/admin/sources/{id}",
            get(get_source).put(put_source).delete(delete_source),
        )
        .route(
            "/admin/sources/{id}/build/reset",
            axum::routing::post(reset_build),
        )
        .fallback(|| async {
            ApiError::new(StatusCode::NOT_FOUND, "not_found", "no such endpoint")
        })
        // Last, so it wraps the fallback too: without the token every path
        // is a 401, whether it exists or not.
        .layer(middleware::from_fn_with_state(state.clone(), require_token))
        .with_state(state)
}

impl AdminServer {
    /// The routes, for tests that send requests without binding.
    #[cfg(test)]
    pub fn into_router(self) -> Router {
        self.router
    }

    pub async fn run(self) -> Result<()> {
        let _janitor = AbortOnDrop(tokio::spawn(clean_builds(self.state.clone())));
        match self.unix_socket {
            #[cfg(unix)]
            Some(path) => {
                // A socket left by a previous run would make bind fail.
                if std::fs::symlink_metadata(&path).is_ok_and(|m| {
                    use std::os::unix::fs::FileTypeExt;
                    m.file_type().is_socket()
                }) {
                    std::fs::remove_file(&path)?;
                }
                let listener = tokio::net::UnixListener::bind(&path)
                    .with_context(|| format!("Admin API can't bind {}", path.display()))?;
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
                }
                info!("Admin API listening on unix:{}", path.display());
                axum::serve(listener, self.router).await?;
            }
            #[cfg(not(unix))]
            Some(path) => bail!(
                "[admin] bind = {} is a Unix socket, which this platform lacks",
                path.display()
            ),
            None => {
                let listener = tokio::net::TcpListener::bind(&self.bind)
                    .await
                    .with_context(|| format!("Admin API can't bind {}", self.bind))?;
                let addr = listener.local_addr()?;
                if !addr.ip().is_loopback() {
                    warn!(
                        "Admin API listening on {addr}, which is not a loopback address: keep it off public networks"
                    );
                }
                info!("Admin API listening on http://{addr}");
                axum::serve(listener, self.router).await?;
            }
        }
        Ok(())
    }
}

async fn require_token(State(admin): State<Arc<Admin>>, request: Request, next: Next) -> Response {
    let presented = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            let (scheme, token) = v.trim().split_once(' ')?;
            scheme
                .eq_ignore_ascii_case("bearer")
                .then(|| token.trim().to_string())
        });
    if !presented.is_some_and(|t| token_matches(&t, &admin.token)) {
        metrics().admin_requests.with(&["any", "401"]).inc();
        let mut response = ApiError::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "missing or wrong bearer token",
        )
        .into_response();
        response.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            header::HeaderValue::from_static("Bearer"),
        );
        return response;
    }
    let endpoint = match (request.method().as_str(), request.uri().path()) {
        (_, "/admin/health") => "health",
        (_, "/admin/sources") => "list",
        ("PUT", _) => "put",
        ("DELETE", _) => "delete",
        ("POST", _) => "reset",
        ("GET", _) => "get",
        _ => "other",
    };
    let response = next.run(request).await;
    metrics()
        .admin_requests
        .with(&[endpoint, response.status().as_str()])
        .inc();
    response
}

fn unix_secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

impl Admin {
    /// A source as the admin API shows it. The definition is serialized with
    /// its password redacted; an admin source's `mbtiles_path` is shown
    /// relative to its directory (the files directory or the cache
    /// directory), as it was given.
    fn view(&self, source: &LiveSource) -> Value {
        let mut definition = serde_json::to_value(&source.config).unwrap_or(Value::Null);
        strip_nulls(&mut definition);
        if source.origin == Origin::Admin {
            let path = Path::new(&source.config.mbtiles_path);
            let dir = if source.config.renders_on_demand() {
                &self.cache_dir
            } else {
                self.files_base()
            };
            if let Ok(rel) = path.strip_prefix(dir) {
                // Joined with `/` as it was given (and as a PUT takes it), not
                // the platform's separator: `\` on Windows
                let rel: Vec<_> = rel.iter().map(|s| s.to_string_lossy()).collect();
                definition["mbtiles_path"] = Value::String(rel.join("/"));
            }
        }
        let pool = source.pool.as_ref().map(|p| {
            let (open, idle) = p.reader.connections();
            json!({
                "database": p.key.label(),
                "connections": open,
                "idle": idle,
                "max": p.reader.max_connections(),
            })
        });
        let last_error = source
            .stats
            .last_error()
            .map(|(message, at)| json!({ "message": message, "at": unix_secs(at) }));
        json!({
            "id": source.name(),
            "origin": source.origin.as_str(),
            "version": source.version,
            "updated_at": unix_secs(source.updated_at),
            "definition": definition,
            "state": {
                "channel": source.channel,
                "max_concurrent_renders": source.max_renders,
                "renders_in_flight": source.stats.renders_in_flight.load(Ordering::Relaxed),
                "render_failures": source.stats.render_failures.load(Ordering::Relaxed),
                "update_failures": source.stats.update_failures.load(Ordering::Relaxed),
                "last_error": last_error,
                "pool": pool,
                "build": source.build_status().map(|b| b.view()),
            },
            "status": source.status.view(),
        })
    }

    /// Where the files of sources serving a file are: `files_dir`, else
    /// `cache_dir`.
    fn files_base(&self) -> &Path {
        self.files_dir.as_deref().unwrap_or(&self.cache_dir)
    }

    /// Parse and check a PUT body: the definition the source would get. A
    /// source serving a file gets its `mbtiles_path` resolved under the files
    /// directory (else the cache directory); an on-demand source's is left
    /// empty, for `put` to pick.
    fn parse_definition(&self, id: &str, body: &[u8]) -> Result<SourceConfig, ApiError> {
        let invalid = |message: String| ApiError::bad_request("invalid_definition", message);
        let mut input: Value = serde_json::from_slice(body)
            .map_err(|e| ApiError::bad_request("invalid_json", format!("body is not JSON: {e}")))?;
        let object = input
            .as_object_mut()
            .ok_or_else(|| invalid("body must be a JSON object".into()))?;
        match object.get("name") {
            None => {
                object.insert("name".into(), Value::String(id.to_string()));
            }
            Some(Value::String(name)) if name == id => {}
            Some(other) => {
                return Err(invalid(format!(
                    "name {other} does not match the id in the URL, {id:?}"
                )))
            }
        }
        let relative = match object.remove("mbtiles_path") {
            None => None,
            Some(Value::String(p)) => Some(p),
            Some(_) => return Err(invalid("mbtiles_path must be a string".into())),
        };
        object.insert("mbtiles_path".into(), Value::String(String::new()));
        // serde's type errors quote the value: never a password's.
        if let Some(Value::Object(db)) = object.get("database") {
            if db.get("password").is_some_and(|p| !p.is_string()) {
                return Err(invalid("database.password must be a string".into()));
            }
        }

        let mut definition: SourceConfig =
            serde_json::from_value(input.clone()).map_err(|e| invalid(e.to_string()))?;
        let known = serde_json::to_value(&definition).unwrap_or(Value::Null);
        if let Some(key) = unknown_keys(&input, &known, "").into_iter().next() {
            return Err(invalid(format!("unknown key {key}")));
        }
        definition.name = id.to_string();

        definition
            .validate()
            .map_err(|e| invalid(format!("{e:#}")))?;
        if !definition.watch_files.is_empty() {
            return Err(invalid(
                "watch_files is not supported for admin sources".into(),
            ));
        }
        let prefix = self.admin.password_env_prefix();
        if let Some(var) = definition
            .database
            .as_ref()
            .and_then(|d| d.password_env.as_deref())
        {
            if !var.starts_with(prefix) {
                return Err(invalid(format!(
                    "database.password_env must start with {prefix}"
                )));
            }
        }

        if definition.renders_on_demand() {
            if relative.is_some() {
                return Err(invalid(
                    "mbtiles_path is for sources serving a file you built; an on-demand source's render cache is kept by tilefeed"
                        .into(),
                ));
            }
            return Ok(definition);
        }
        let relative = relative.unwrap_or_else(|| format!("{id}.mbtiles"));
        let base = self.files_base();
        let what = if self.files_dir.is_some() {
            "[admin] files_dir"
        } else {
            "the cache directory"
        };
        if base == self.cache_dir && Path::new(&relative).starts_with(ON_DEMAND_DIR) {
            return Err(invalid(format!(
                "mbtiles_path can't be in {ON_DEMAND_DIR}/, where tilefeed keeps render caches"
            )));
        }
        let path = cache_path(base, &relative, what).map_err(invalid)?;
        // A symlink inside the directory, the file's or a directory's, must
        // not lead out of it, nor into the render caches.
        let resolved = if std::fs::symlink_metadata(&path).is_ok() {
            std::fs::canonicalize(&path).ok()
        } else {
            path.parent().and_then(|p| std::fs::canonicalize(p).ok())
        };
        let inside = resolved.is_some_and(|p| {
            p.starts_with(base) && !p.starts_with(self.cache_dir.join(ON_DEMAND_DIR))
        });
        if !inside {
            return Err(invalid(format!(
                "mbtiles_path {relative:?} is not a file in an existing directory inside {what}"
            )));
        }
        definition.mbtiles_path = path.to_string_lossy().to_string();
        Ok(definition)
    }

    /// Claim `path` for `id` while its PUT runs. Another source (or another
    /// PUT in progress) using the file is a conflict: two stores on one file
    /// would overwrite each other's tiles.
    fn claim(&self, id: &str, path: &Path) -> Result<PathClaim<'_>, ApiError> {
        // By where the files really are: a config source's path may be
        // relative, and a symlink may give one file two names.
        let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let path = &real(path);
        let mut claims = self.claims.lock().unwrap_or_else(|e| e.into_inner());
        let taken_by = self
            .registry
            .list()
            .into_iter()
            .find(|s| s.name() != id && real(Path::new(&s.config.mbtiles_path)) == *path)
            .map(|s| s.name().to_string())
            .or_else(|| claims.get(path).filter(|owner| *owner != id).cloned());
        if let Some(owner) = taken_by {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "path_in_use",
                format!("source {owner:?} already uses this mbtiles_path"),
            ));
        }
        claims.insert(path.to_path_buf(), id.to_string());
        Ok(PathClaim {
            claims: &self.claims,
            path: path.to_path_buf(),
        })
    }
}

struct PathClaim<'a> {
    claims: &'a std::sync::Mutex<HashMap<PathBuf, String>>,
    path: PathBuf,
}

impl Drop for PathClaim<'_> {
    fn drop(&mut self) {
        self.claims
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.path);
    }
}

/// Drop the unset (`null`) keys of a definition, at any depth, so a source
/// reads back as it was written plus the defaults that apply.
fn strip_nulls(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.retain(|_, v| !v.is_null());
            map.values_mut().for_each(strip_nulls);
        }
        Value::Array(items) => items.iter_mut().for_each(strip_nulls),
        _ => {}
    }
}

/// Keys of `input` that deserializing dropped: those `known` (the parsed
/// definition, serialized back with every field) lacks. Objects nested in
/// objects and arrays are compared too.
fn unknown_keys(input: &Value, known: &Value, at: &str) -> Vec<String> {
    match (input, known) {
        (Value::Object(input), Value::Object(known)) => input
            .iter()
            .flat_map(|(key, value)| {
                let path = if at.is_empty() {
                    key.clone()
                } else {
                    format!("{at}.{key}")
                };
                match known.get(key) {
                    None => vec![path],
                    Some(k) => unknown_keys(value, k, &path),
                }
            })
            .collect(),
        (Value::Array(input), Value::Array(known)) => input
            .iter()
            .zip(known)
            .enumerate()
            .flat_map(|(i, (v, k))| unknown_keys(v, k, &format!("{at}[{i}]")))
            .collect(),
        _ => Vec::new(),
    }
}

async fn health(State(admin): State<Arc<Admin>>) -> Response {
    let sources = admin.registry.list();
    let count = |origin| sources.iter().filter(|s| s.origin == origin).count();
    let listen = admin.config.updates.listen_enabled();
    let connected = admin.registry.listener.is_connected();
    let pools: Vec<Value> = admin
        .pools
        .live()
        .iter()
        .map(|p| {
            let (open, idle) = p.reader.connections();
            json!({
                "database": p.key.label(),
                "connections": open,
                "idle": idle,
                "max": p.reader.max_connections(),
            })
        })
        .collect();
    let per_source: Vec<Value> = sources
        .iter()
        .map(|s| {
            json!({
                "id": s.name(),
                "origin": s.origin.as_str(),
                "version": s.version,
                "renders_in_flight": s.stats.renders_in_flight.load(Ordering::Relaxed),
                "render_failures": s.stats.render_failures.load(Ordering::Relaxed),
                "update_failures": s.stats.update_failures.load(Ordering::Relaxed),
                "last_error": s.stats.last_error().map(|(m, at)| json!({ "message": m, "at": unix_secs(at) })),
            })
        })
        .collect();
    axum::Json(json!({
        "status": if listen && !connected { "degraded" } else { "ok" },
        "sources": {
            "total": sources.len(),
            "config": count(Origin::Config),
            "admin": count(Origin::Admin),
        },
        "listener": {
            "enabled": listen,
            "connected": connected,
            "channels": admin.registry.listener.channels(),
        },
        "pools": pools,
        "per_source": per_source,
    }))
    .into_response()
}

async fn list_sources(State(admin): State<Arc<Admin>>) -> Response {
    let sources: Vec<Value> = admin
        .registry
        .list()
        .iter()
        .map(|s| admin.view(s))
        .collect();
    axum::Json(json!({ "sources": sources })).into_response()
}

async fn get_source(State(admin): State<Arc<Admin>>, UrlPath(id): UrlPath<String>) -> Response {
    match admin.registry.get(&id) {
        Some(source) => axum::Json(admin.view(&source)).into_response(),
        None => ApiError::not_found(&id).into_response(),
    }
}

async fn put_source(
    State(admin): State<Arc<Admin>>,
    UrlPath(id): UrlPath<String>,
    body: Bytes,
) -> Response {
    match put(&admin, &id, &body).await {
        Ok(response) => response,
        Err(e) => {
            warn!("Admin PUT of source '{}' refused: {}", id, e.message);
            e.into_response()
        }
    }
}

async fn put(admin: &Admin, id: &str, body: &[u8]) -> Result<Response, ApiError> {
    if !valid_source_id(id) {
        return Err(ApiError::bad_request(
            "invalid_id",
            format!("source id {id:?} must be 1-{MAX_ID_LEN} of a-z, 0-9, _ and -, starting with a letter or digit"),
        ));
    }
    let mut definition = admin.parse_definition(id, body)?;

    let _lock = admin.locks.lock(id).await;
    let existing = admin.registry.get(id);
    if existing
        .as_ref()
        .is_some_and(|s| s.origin == Origin::Config)
    {
        return Err(config_source(id));
    }
    let on_demand = definition.renders_on_demand();
    if on_demand {
        definition.build_dir = Some(
            admin
                .cache_dir
                .join(BUILDS_DIR)
                .to_string_lossy()
                .to_string(),
        );
    }
    let redraw = existing
        .as_ref()
        .map_or(true, |s| s.config.draws_differently(&definition));

    // Everything that can fail happens before anything changes.
    let db = definition
        .database
        .clone()
        .unwrap_or_default()
        .resolve_for_pool(&admin.config.database)
        .map_err(|e| ApiError::bad_request("invalid_definition", format!("database: {e:#}")))?;
    let pool = admin
        .pools
        .get(&db)
        .map_err(|e| ApiError::bad_request("invalid_definition", format!("database: {e:#}")))?;
    let limits = admin.pools.limits();

    let channel = definition
        .channel
        .clone()
        .unwrap_or_else(|| admin.config.updates.channel().to_string());
    // The store. An on-demand source keeps its render cache while the tiles
    // in it stay valid, and otherwise gets a new file, never one an older
    // definition may still have open. Not on another channel: the writes
    // announced on it until the listener LISTENs there reach nobody, so its
    // tiles, the old ones too, are drawn afresh, each listed until then
    // (`MbtilesStore::note_unheard`). A source serving a file keeps the open
    // store while the file is the same, so there is never a second
    // connection writing to it.
    let reuse = existing.as_ref().filter(|old| {
        old.config.renders_on_demand() == on_demand
            && if on_demand {
                !redraw && old.channel == channel
            } else {
                old.config.mbtiles_path == definition.mbtiles_path
            }
    });
    let _claim;
    let store = match reuse {
        Some(old) => {
            definition.mbtiles_path = old.config.mbtiles_path.clone();
            old.store.clone()
        }
        None if on_demand => {
            let extent = read_extent(&definition, &pool.reader, limits).await?;
            let file = admin.next_file.fetch_add(1, Ordering::Relaxed);
            definition.mbtiles_path = admin
                .cache_dir
                .join(ON_DEMAND_DIR)
                .join(format!("{id}-{file}.mbtiles"))
                .to_string_lossy()
                .to_string();
            let store = create_on_demand_store(&definition, extent.as_ref()).map_err(|e| {
                remove_mbtiles_files(Path::new(&definition.mbtiles_path));
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "mbtiles_error",
                    format!("{e:#}"),
                )
            })?;
            Arc::new(Mutex::new(store))
        }
        None => {
            _claim = admin.claim(id, Path::new(&definition.mbtiles_path))?;
            let store = MbtilesStore::open(&definition.mbtiles_path).map_err(|e| {
                ApiError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "mbtiles_error",
                    format!(
                        "{e:#} (admin sources are never generated: use generation_backend = \"on_demand\", or build the file first)"
                    ),
                )
            })?;
            Arc::new(Mutex::new(store))
        }
    };

    let mut live = LiveSource::new(SourceParts {
        config: definition,
        store,
        reader: pool.reader.clone(),
        pool: Some(pool),
        origin: Origin::Admin,
        channel,
        render_timeout: Some(limits.query_timeout),
    });
    if on_demand {
        live = live.delete_files_when_dropped();
    }
    // The worker applies what waited for the old definition to the new one,
    // so the count and the last change carry over; the update and
    // generation times only with the tiles they made.
    if let Some(old) = &existing {
        live = live.with_status(match reuse {
            Some(_) => old.status.clone(),
            None => Arc::new(old.status.successor()),
        });
    }
    let live = Arc::new(live);

    // The swap. Retire the old definition first, so nothing it reads from
    // here on is stored or cached; then clear what it cached; then hand new
    // requests the new one.
    let cache_cleared = existing.is_some() && (redraw || reuse.is_none());
    // A pre-build of the same tiles into the same store carries on under the
    // new definition; any other is cancelled with the old one.
    let carried = reuse
        .filter(|old| old.config.memory == live.config.memory)
        .and_then(|old| old.take_build())
        .filter(|b| !matches!(b.phase(), Phase::Failed | Phase::Cancelled));
    if let Some(old) = &existing {
        old.retire();
        // A render cache no definition uses any more goes with the old one.
        if reuse.is_none() && old.config.renders_on_demand() {
            old.discard_files();
        }
    }
    if cache_cleared {
        if let Some(cache) = &admin.cache {
            cache.clear_source(id);
        }
    }
    admin.registry.insert(live.clone());
    match carried {
        Some(build) => live.set_build(build),
        None => {
            crate::memory::spawn_prebuild(&live);
        }
    }
    // The old definition's pre-build work file, if this one doesn't resume it.
    if let Some(old) = existing
        .as_ref()
        .and_then(|old| crate::memory::prebuild_work(&old.config))
    {
        if crate::memory::prebuild_work(&live.config).as_ref() != Some(&old) {
            tokio::spawn(crate::memory::discard_work(old));
        }
    }

    let created = existing.is_none();
    info!(
        "Admin API {} source '{}' (version {}{})",
        if created { "added" } else { "replaced" },
        id,
        live.version,
        if cache_cleared {
            ", cached tiles dropped"
        } else {
            ""
        }
    );
    let body = json!({
        "result": if created { "created" } else { "replaced" },
        "cache_cleared": cache_cleared,
        "source": admin.view(&live),
    });
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, axum::Json(body)).into_response())
}

/// The extent of an on-demand source's data, which its renders keep to.
async fn read_extent(
    definition: &SourceConfig,
    reader: &crate::postgis::PostgisReader,
    limits: crate::postgis::PoolLimits,
) -> Result<Option<crate::postgis::Bounds>, ApiError> {
    let deadline = limits.connect_timeout + limits.query_timeout;
    match tokio::time::timeout(deadline, crate::generator::data_extent(definition, reader)).await {
        Ok(Ok(extent)) => Ok(extent),
        Ok(Err(e)) => Err(ApiError::from_database(e)),
        Err(_) => Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "database_unavailable",
            format!(
                "reading the source's extent took longer than {}s",
                deadline.as_secs()
            ),
        )),
    }
}

fn config_source(id: &str) -> ApiError {
    ApiError::new(
        StatusCode::CONFLICT,
        "config_source",
        format!("source {id:?} comes from the config file; change it there"),
    )
}

/// A fresh, empty MBTiles for an on-demand source, with its metadata and the
/// extent its renders keep to.
fn create_on_demand_store(
    source: &SourceConfig,
    extent: Option<&crate::postgis::Bounds>,
) -> Result<MbtilesStore> {
    let store = MbtilesStore::create(&source.mbtiles_path)?;
    store.write_default_metadata(
        &source.name,
        &format!("Rendered on demand by tilefeed for {}", source.name),
    )?;
    if let Some(extent) = extent {
        crate::generator::write_bounds(&store, extent)?;
    }
    Ok(store)
}

async fn delete_source(State(admin): State<Arc<Admin>>, UrlPath(id): UrlPath<String>) -> Response {
    let _lock = admin.locks.lock(&id).await;
    let Some(source) = admin.registry.get(&id) else {
        return ApiError::not_found(&id).into_response();
    };
    if source.origin == Origin::Config {
        return config_source(&id).into_response();
    }
    source.retire();
    if source.config.renders_on_demand() {
        source.discard_files();
    }
    if let Some(work) = crate::memory::prebuild_work(&source.config) {
        tokio::spawn(crate::memory::discard_work(work));
    }
    if let Some(cache) = &admin.cache {
        cache.clear_source(&id);
    }
    admin.registry.remove(&id);
    metrics().forget_source(&id);
    info!("Admin API removed source '{}'", id);
    StatusCode::NO_CONTENT.into_response()
}

/// `POST /admin/sources/{id}/build/reset`: start a source's pre-build over
/// after crashes disabled it (or stepped it down): its crash count back to
/// zero, a new build in the background. Config sources too.
async fn reset_build(State(admin): State<Arc<Admin>>, UrlPath(id): UrlPath<String>) -> Response {
    let _lock = admin.locks.lock(&id).await;
    let Some(source) = admin.registry.get(&id) else {
        return ApiError::not_found(&id).into_response();
    };
    if crate::memory::reset_prebuild(&source).is_none() {
        return ApiError::new(
            StatusCode::CONFLICT,
            "no_prebuild",
            format!("source {id:?} has no pre-build ([sources.memory] prebuild_max_zoom)"),
        )
        .into_response();
    }
    info!("Admin API reset the pre-build of source '{}'", id);
    (
        StatusCode::OK,
        axum::Json(json!({ "result": "reset", "source": admin.view(&source) })),
    )
        .into_response()
}

/// Remove, every [`BUILD_GRACE`], pre-build work files no admin source uses
/// (their source wasn't PUT again after a restart, or was replaced).
async fn clean_builds(admin: Arc<Admin>) {
    let dir = admin.cache_dir.join(BUILDS_DIR);
    loop {
        tokio::time::sleep(BUILD_GRACE).await;
        let used: Vec<PathBuf> = admin
            .registry
            .list()
            .iter()
            .filter_map(|s| crate::memory::prebuild_work(&s.config))
            .collect();
        let removed =
            crate::memory::work::clean_dir(&dir, BUILD_GRACE, |p| used.iter().any(|u| u == p))
                .await;
        if removed > 0 {
            info!("Admin API removed {removed} unused pre-build work file(s)");
        }
    }
}

/// Aborts its task when dropped.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
pub(crate) mod tests;
