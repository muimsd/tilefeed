//! Connection pools of sources with a database of their own, and of every
//! source added through the admin API.
//!
//! Sources whose connection settings are identical share one pool, so a
//! tenant with ten sources on one role holds one pool, not ten. A pool is
//! small (`[source_pools] max_size`, default 2), opens no connection until
//! the first query, closes connections left idle for
//! `[source_pools] idle_timeout_secs`, and goes away with the last source
//! that uses it. Connecting, waiting for a free connection and every
//! statement are bounded by timeouts, so one slow database fails its own
//! sources' requests rather than holding anyone else's.
//!
//! Pools are keyed by a digest of the password, never the password itself,
//! and nothing here prints it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use anyhow::Result;
use sha2::{Digest, Sha256};
use tracing::debug;

use crate::config::{DatabaseConfig, SourcePoolsConfig, SslMode};
use crate::postgis::{PoolLimits, PostgisReader};

/// What tells two pools apart: everything that reaches the server.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct PoolKey {
    host: String,
    port: u16,
    user: String,
    dbname: String,
    sslmode: SslMode,
    sslrootcert: Option<String>,
    statement_timeout_ms: Option<u64>,
    application_name: Option<String>,
    jit: bool,
    /// SHA-256 of the password: a changed password is a new pool, and the
    /// key holds no copy of it.
    password: [u8; 32],
}

impl PoolKey {
    pub fn new(db: &DatabaseConfig) -> Self {
        Self {
            host: db.host.clone(),
            port: db.port,
            user: db.user.clone(),
            dbname: db.dbname.clone(),
            sslmode: db.sslmode,
            sslrootcert: db.sslrootcert.clone(),
            statement_timeout_ms: db.statement_timeout_ms,
            application_name: db.application_name.clone(),
            jit: db.jit,
            password: Sha256::digest(db.password.as_bytes()).into(),
        }
    }

    /// `user@host:port/dbname`, for logs and the admin API. No password.
    pub fn label(&self) -> String {
        format!("{}@{}:{}/{}", self.user, self.host, self.port, self.dbname)
    }
}

impl std::fmt::Debug for PoolKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PoolKey({})", self.label())
    }
}

/// One pool and the settings it was built for.
pub struct SharedPool {
    pub key: PoolKey,
    pub reader: PostgisReader,
}

pub struct Pools {
    limits: PoolLimits,
    idle_timeout: Duration,
    pools: Mutex<HashMap<PoolKey, Weak<SharedPool>>>,
}

impl Pools {
    pub fn new(config: &SourcePoolsConfig) -> Self {
        Self {
            limits: PoolLimits {
                max_size: config.max_size(),
                connect_timeout: config.connect_timeout(),
                query_timeout: config.query_timeout(),
            },
            idle_timeout: config.idle_timeout(),
            pools: Mutex::new(HashMap::new()),
        }
    }

    pub fn limits(&self) -> PoolLimits {
        self.limits
    }

    /// The pool for these settings: the one sources with the same settings
    /// already use, or a new one. Connects to nothing. A source's settings
    /// come from `SourceDatabaseConfig::resolve_for_pool`, so that only its
    /// own `statement_timeout_ms` replaces `query_timeout_secs`.
    pub fn get(&self, db: &DatabaseConfig) -> Result<Arc<SharedPool>> {
        let key = PoolKey::new(db);
        let mut pools = self.pools.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pool) = pools.get(&key).and_then(Weak::upgrade) {
            return Ok(pool);
        }
        let reader = PostgisReader::lazy_with_limits(db, self.limits)?;
        let pool = Arc::new(SharedPool {
            key: key.clone(),
            reader,
        });
        debug!("New connection pool for {}", key.label());
        pools.insert(key, Arc::downgrade(&pool));
        pools.retain(|_, p| p.strong_count() > 0);
        Ok(pool)
    }

    /// Every pool some source still uses.
    pub fn live(&self) -> Vec<Arc<SharedPool>> {
        let mut pools = self.pools.lock().unwrap_or_else(|e| e.into_inner());
        pools.retain(|_, p| p.strong_count() > 0);
        let mut live: Vec<Arc<SharedPool>> = pools.values().filter_map(Weak::upgrade).collect();
        live.sort_by_key(|p| p.key.label());
        live
    }

    /// Close connections idle for the idle timeout. Returns how many closed.
    pub fn close_idle(&self) -> usize {
        self.live()
            .iter()
            .map(|p| p.reader.close_idle(self.idle_timeout))
            .sum()
    }

    /// Close idle connections in the background, every half idle timeout
    /// (at most every 30 seconds).
    pub fn spawn_reaper(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let pools = Arc::downgrade(self);
        let every = (self.idle_timeout / 2).clamp(Duration::from_secs(1), Duration::from_secs(30));
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(every);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                let Some(pools) = pools.upgrade() else {
                    return;
                };
                let closed = pools.close_idle();
                if closed > 0 {
                    debug!("Closed {} idle source connection(s)", closed);
                }
                crate::metrics::metrics()
                    .source_pools
                    .get()
                    .set(pools.live().len() as i64);
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db(user: &str, password: &str) -> DatabaseConfig {
        DatabaseConfig {
            host: "127.0.0.1".to_string(),
            port: 1,
            user: user.to_string(),
            password: password.to_string(),
            password_env: None,
            dbname: "tenant".to_string(),
            pool_size: None,
            sslmode: SslMode::Disable,
            sslrootcert: None,
            statement_timeout_ms: None,
            application_name: None,
            jit: false,
        }
    }

    #[test]
    fn identical_settings_share_a_pool() {
        let pools = Pools::new(&SourcePoolsConfig::default());
        let a = pools.get(&db("alice", "pw")).unwrap();
        let b = pools.get(&db("alice", "pw")).unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        assert_eq!(pools.live().len(), 1);
        assert_eq!(a.reader.max_connections(), 2, "small by default");
    }

    #[test]
    fn another_role_or_password_is_another_pool() {
        let pools = Pools::new(&SourcePoolsConfig::default());
        let alice = pools.get(&db("alice", "pw")).unwrap();
        let bob = pools.get(&db("bob", "pw")).unwrap();
        let rotated = pools.get(&db("alice", "new-pw")).unwrap();
        assert!(!Arc::ptr_eq(&alice, &bob));
        assert!(!Arc::ptr_eq(&alice, &rotated));
        assert_eq!(pools.live().len(), 3);
    }

    #[test]
    fn other_session_settings_are_another_pool() {
        let pools = Pools::new(&SourcePoolsConfig::default());
        let plain = pools.get(&db("alice", "pw")).unwrap();
        let named = pools
            .get(&DatabaseConfig {
                application_name: Some("tile-build-1".into()),
                ..db("alice", "pw")
            })
            .unwrap();
        let timed = pools
            .get(&DatabaseConfig {
                statement_timeout_ms: Some(600_000),
                ..db("alice", "pw")
            })
            .unwrap();
        assert!(!Arc::ptr_eq(&plain, &named));
        assert!(!Arc::ptr_eq(&plain, &timed));
        assert!(!Arc::ptr_eq(&named, &timed));
        // Without a password (trust authentication), as JIT is the point.
        let trusted = || -> DatabaseConfig {
            serde_json::from_value(serde_json::json!({
                "host": "127.0.0.1", "port": 1, "user": "carol", "dbname": "tenant",
                "sslmode": "disable",
            }))
            .unwrap()
        };
        let off = pools.get(&trusted()).unwrap();
        let kept = pools
            .get(&DatabaseConfig {
                jit: true,
                ..trusted()
            })
            .unwrap();
        assert!(!Arc::ptr_eq(&off, &kept), "JIT kept is another pool");
    }

    #[test]
    fn a_pool_goes_with_its_last_source() {
        let pools = Pools::new(&SourcePoolsConfig::default());
        let a = pools.get(&db("alice", "pw")).unwrap();
        let b = pools.get(&db("alice", "pw")).unwrap();
        drop(a);
        assert_eq!(pools.live().len(), 1);
        drop(b);
        assert!(pools.live().is_empty());
        // And the next source gets a fresh one
        pools.get(&db("alice", "pw")).unwrap();
    }

    #[test]
    fn max_size_comes_from_the_config() {
        let pools = Pools::new(&SourcePoolsConfig {
            max_size: Some(5),
            ..Default::default()
        });
        assert_eq!(pools.get(&db("a", "")).unwrap().reader.max_connections(), 5);
    }

    #[test]
    fn keys_never_show_the_password() {
        let key = PoolKey::new(&db("alice", "hunter2-secret"));
        let shown = format!("{key:?} {}", key.label());
        assert!(!shown.contains("hunter2"), "{shown}");
        assert_eq!(key.label(), "alice@127.0.0.1:1/tenant");
    }
}
