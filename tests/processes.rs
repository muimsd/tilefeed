//! The `tilefeed` binary as a process among others: it stops cleanly and
//! promptly on SIGINT and SIGTERM at every step of startup (and `generate`
//! stopped that way doesn't exit as if it had finished), and it leaves alone
//! the files another process has open. Needs PostGIS, as the PostGIS unit
//! tests do: `TILEFEED_TEST_PG="host=… port=… user=… dbname=…"`. On Linux,
//! other processes of its user can't read its environment in /proc (no
//! database needed).
#![cfg(unix)]
// Starting processes is what these tests do (clippy.toml is for tilefeed).
#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// The `[database]` table for the test database, or `None` to skip.
fn database_toml() -> Option<(String, String)> {
    let Ok(spec) = std::env::var("TILEFEED_TEST_PG") else {
        if std::env::var_os("TILEFEED_REQUIRE_PG").is_some() {
            panic!("TILEFEED_REQUIRE_PG is set but TILEFEED_TEST_PG is not");
        }
        eprintln!("skipped: set TILEFEED_TEST_PG to run PostGIS tests");
        return None;
    };
    let mut toml = String::from("[database]\n");
    for pair in spec.split_whitespace() {
        let (key, value) = pair.split_once('=').expect("key=value");
        match key {
            "port" => toml.push_str(&format!("{key} = {value}\n")),
            _ => toml.push_str(&format!("{key} = {value:?}\n")),
        }
    }
    if !spec.contains("password=") {
        toml.push_str("password = \"\"\n");
    }
    Some((spec, toml))
}

/// A table of one point, and a directory for the run.
async fn setup(name: &str) -> Option<(PathBuf, String)> {
    let (spec, database) = database_toml()?;
    let (client, connection) = tokio_postgres::connect(&spec, tokio_postgres::NoTls)
        .await
        .expect("the test database");
    tokio::spawn(connection);
    client
        .batch_execute(&format!(
            "DROP SCHEMA IF EXISTS {name} CASCADE; CREATE SCHEMA {name};
             CREATE TABLE {name}.pois (id int PRIMARY KEY, geom geometry(Point, 4326));
             INSERT INTO {name}.pois VALUES (1, ST_Point(2.35, 48.85, 4326));"
        ))
        .await
        .unwrap();
    let dir = std::env::temp_dir().join(format!("tilefeed-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    Some((dir, database))
}

/// A native source of the table; `slow`, each of its tile queries waits
/// 300 ms (so a generation takes seconds).
fn source(name: &str, dir: &Path, slow: bool) -> String {
    let filter = if slow {
        "filter = \"(SELECT true FROM pg_sleep(0.3))\"\n"
    } else {
        ""
    };
    format!(
        r#"
[[sources]]
name = "{name}"
mbtiles_path = "{}"
min_zoom = 0
max_zoom = 14
generation_backend = "native"

[[sources.layers]]
name = "pois"
schema = "{name}"
table = "pois"
{filter}"#,
        dir.join("out.mbtiles").display()
    )
}

fn start(dir: &Path, config: &str, args: &[&str]) -> Child {
    start_with_env(dir, config, args, &[])
}

/// [`start`], with these variables added to its environment.
fn start_with_env(dir: &Path, config: &str, args: &[&str], env: &[(&str, &str)]) -> Child {
    let path = dir.join("config.toml");
    std::fs::write(&path, config).unwrap();
    let log = std::fs::File::create(dir.join("log")).unwrap();
    Command::new(env!("CARGO_BIN_EXE_tilefeed"))
        .arg("-c")
        .arg(&path)
        .args(args)
        .env("RUST_LOG", "info")
        .env_remove("TILEFEED_DUMPABLE")
        .envs(env.iter().copied())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .stdin(Stdio::null())
        .spawn()
        .unwrap()
}

fn log(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("log")).unwrap_or_default()
}

/// Wait until the log has `text` (the process still running).
fn wait_for(child: &mut Child, dir: &Path, text: &str) {
    let started = Instant::now();
    while !log(dir).contains(text) {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("exited ({status}) before {text:?}:\n{}", log(dir));
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "no {text:?} in 30s:\n{}",
            log(dir)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Send `signal` and wait (at most 5s) for the exit code; `None` when a
/// signal killed it.
fn stop(mut child: Child, dir: &Path, signal: &str) -> Option<i32> {
    let ok = Command::new("kill")
        .args([&format!("-{signal}"), &child.id().to_string()])
        .status()
        .unwrap();
    assert!(ok.success());
    let sent = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status.code();
        }
        if sent.elapsed() > Duration::from_secs(5) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("still running 5s after SIG{signal}:\n{}", log(dir));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[tokio::test]
async fn a_generate_stopped_mid_way_exits_as_stopped() {
    let Some((dir, database)) = setup("it_sd_generate").await else {
        return;
    };
    let config = database + &source("it_sd_generate", &dir, true);
    let mut child = start(&dir, &config, &["generate"]);
    wait_for(&mut child, &dir, "Generating");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(stop(child, &dir, "INT"), Some(130), "{}", log(&dir));
    let log = log(&dir);
    assert!(log.contains("was stopped by Ctrl+C (SIGINT)"), "{log}");
    assert!(!log.contains("Tile generation complete"), "{log}");
}

#[tokio::test]
async fn a_signal_while_publishing_stops_the_process() {
    let Some((dir, database)) = setup("it_sd_publish").await else {
        return;
    };
    let config = format!(
        "{database}
[publish]
backend = \"command\"
command = \"sleep 30\"
{}",
        source("it_sd_publish", &dir, false)
    );
    let mut child = start(&dir, &config, &["generate"]);
    // Generation done (its signal handling over): publishing.
    wait_for(&mut child, &dir, "Native generation complete");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(stop(child, &dir, "TERM"), Some(143), "{}", log(&dir));
    assert!(
        log(&dir).contains("Stopped during publishing"),
        "{}",
        log(&dir)
    );
}

#[tokio::test]
async fn a_signal_during_the_startup_checks_stops_the_process_cleanly() {
    let Some((dir, database)) = setup("it_sd_checks").await else {
        return;
    };
    let config = database + &source("it_sd_checks", &dir, true);
    // A file a crash left damaged and open: `watch` generates it again
    // before it watches.
    std::fs::write(dir.join("out.mbtiles"), b"damaged").unwrap();
    std::fs::write(dir.join("out.mbtiles-wal"), b"").unwrap();
    let mut child = start(&dir, &config, &["watch"]);
    wait_for(&mut child, &dir, "generating it again");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(stop(child, &dir, "TERM"), Some(0), "{}", log(&dir));
    assert!(
        log(&dir).contains("Stopped during the startup checks"),
        "{}",
        log(&dir)
    );
}

#[tokio::test]
async fn a_file_another_process_has_open_is_neither_checked_nor_regenerated() {
    let Some((dir, database)) = setup("it_pr_open").await else {
        return;
    };
    let config = database + &source("it_pr_open", &dir, false);
    // Another process's `generate`, mid-way: tiles, no metadata yet, and
    // its WAL beside the file, as if a crash had left it.
    let path = dir.join("out.mbtiles");
    let theirs = rusqlite::Connection::open(&path).unwrap();
    theirs
        .execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE metadata (name TEXT NOT NULL, value TEXT NOT NULL, UNIQUE (name));
             CREATE TABLE tiles (zoom_level INTEGER NOT NULL, tile_column INTEGER NOT NULL,
                 tile_row INTEGER NOT NULL, tile_data BLOB, UNIQUE (zoom_level, tile_column, tile_row));
             INSERT INTO tiles VALUES (0, 0, 0, x'01');",
        )
        .unwrap();
    assert!(dir.join("out.mbtiles-wal").exists());
    let mut child = start(&dir, &config, &["watch"]);
    wait_for(&mut child, &dir, "Watching PostgreSQL notifications");
    assert_eq!(stop(child, &dir, "TERM"), Some(0), "{}", log(&dir));
    // The file at that path is still theirs.
    let now = rusqlite::Connection::open(&path).unwrap();
    let count = |table: &str| -> i64 {
        now.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!((count("metadata"), count("tiles")), (0, 1));
    assert!(
        log(&dir).contains("is open in another process"),
        "{}",
        log(&dir)
    );
    drop(theirs);
}

#[tokio::test]
async fn serve_without_listening_stops_at_once() {
    let Some((dir, database)) = setup("it_pr_nolisten").await else {
        return;
    };
    let config = format!(
        "{database}
[serve]
port = 0

[updates]
listen = false
{}",
        source("it_pr_nolisten", &dir, false)
    );
    let mut child = start(&dir, &config, &["serve"]);
    wait_for(&mut child, &dir, "Tile server listening");
    // Nothing held back to wait for: well within `docker stop`'s 10 s.
    let sent = Instant::now();
    assert_eq!(stop(child, &dir, "TERM"), Some(0), "{}", log(&dir));
    assert!(
        sent.elapsed() < Duration::from_secs(3),
        "{:?}",
        sent.elapsed()
    );
    assert!(!log(&dir).contains("were not applied"), "{}", log(&dir));
}

#[tokio::test]
async fn a_damaged_output_another_process_has_open_is_not_replaced() {
    let Some((dir, database)) = setup("it_pr_damaged").await else {
        return;
    };
    let config = database
        + &source("it_pr_damaged", &dir, false).replace(
            r#"generation_backend = "native""#,
            r#"generation_backend = "memory""#,
        );
    // Tiles but no metadata table (damaged, or another tool's file being
    // written), held open by this process.
    let path = dir.join("out.mbtiles");
    let theirs = rusqlite::Connection::open(&path).unwrap();
    theirs
        .execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE tiles (zoom_level INTEGER, tile_column INTEGER, tile_row INTEGER, tile_data BLOB);
             INSERT INTO tiles VALUES (0, 0, 0, x'01');",
        )
        .unwrap();
    let mut child = start(&dir, &config, &["generate"]);
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(started.elapsed() < Duration::from_secs(30), "{}", log(&dir));
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(!status.success(), "{}", log(&dir));
    // Still theirs; the new tiles wait in the work file.
    let now = rusqlite::Connection::open(&path).unwrap();
    let tables: i64 = now
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'metadata'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(tables, 0, "replaced:\n{}", log(&dir));
    assert!(dir.join("out.mbtiles.build").exists());
    assert!(
        log(&dir).contains("another process has it open"),
        "{}",
        log(&dir)
    );
    drop(theirs);
}

/// `serve --skip-generate` of an empty MBTiles, with a database that isn't
/// there (port 1) and `listen = false`: it comes up without one. Its
/// environment holds a marker where the admin token would be; whether `cat`,
/// a process of the same user, reads it from /proc. Returns whether it did,
/// what `cat` printed and the log.
#[cfg(target_os = "linux")]
fn environ_of_a_running_serve(name: &str, opt_out: Option<&str>) -> (bool, String, String) {
    let dir = std::env::temp_dir().join(format!("tilefeed-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mbtiles = dir.join("out.mbtiles");
    rusqlite::Connection::open(&mbtiles)
        .unwrap()
        .execute_batch(
            "CREATE TABLE metadata (name text, value text);
             CREATE TABLE tiles (zoom_level integer, tile_column integer,
                                 tile_row integer, tile_data blob);
             CREATE UNIQUE INDEX tile_index ON tiles (zoom_level, tile_column, tile_row);",
        )
        .unwrap();
    let config = format!(
        r#"[database]
host = "127.0.0.1"
port = 1
user = "nobody"
dbname = "none"
password = ""

[serve]
port = 0

[updates]
listen = false

[[sources]]
name = "{name}"
mbtiles_path = "{}"
min_zoom = 0
max_zoom = 2
generation_backend = "native"

[[sources.layers]]
name = "pois"
table = "pois"
"#,
        mbtiles.display()
    );
    let mut env = vec![("TILEFEED_ADMIN_TOKEN", "marker-in-the-environment")];
    if let Some(v) = opt_out {
        env.push(("TILEFEED_DUMPABLE", v));
    }
    let mut child = start_with_env(&dir, &config, &["serve", "--skip-generate"], &env);
    wait_for(&mut child, &dir, "Tile server listening");
    let out = Command::new("cat")
        .arg(format!("/proc/{}/environ", child.id()))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(stop(child, &dir, "TERM"), Some(0), "{}", log(&dir));
    let text = if out.status.success() {
        &out.stdout
    } else {
        &out.stderr
    };
    let result = (
        out.status.success(),
        String::from_utf8_lossy(text).into_owned(),
        log(&dir),
    );
    let _ = std::fs::remove_dir_all(&dir);
    result
}

#[cfg(target_os = "linux")]
#[test]
fn a_running_serve_is_not_dumpable() {
    let (read, text, log) = environ_of_a_running_serve("it_pr_nodump", None);
    assert!(!read, "read it:\n{log}");
    assert!(!text.contains("marker-in-the-environment"), "{log}");
    assert!(text.contains("Permission denied"), "{text}\n{log}");
    assert!(!log.contains("TILEFEED_DUMPABLE"), "{log}");
}

#[cfg(target_os = "linux")]
#[test]
fn tilefeed_dumpable_1_keeps_a_running_serve_dumpable() {
    let (read, text, log) = environ_of_a_running_serve("it_pr_dump", Some("1"));
    assert!(read, "{text}\n{log}");
    assert!(text.contains("marker-in-the-environment"), "{log}");
    assert!(log.contains("TILEFEED_DUMPABLE=1"), "{log}");
}

/// The programs tilefeed starts don't get its secrets: a publish command
/// printing its environment after `generate` sees neither the admin token,
/// the `[database] password_env` variable nor a variable with the admin
/// `password_env_prefix`, and sees the rest.
#[tokio::test]
async fn a_publish_command_gets_none_of_the_secrets() {
    let Some((dir, database)) = setup("it_pr_childenv").await else {
        return;
    };
    // `[database]` with its password from `password_env`.
    let password = database
        .lines()
        .find_map(|l| l.strip_prefix("password = "))
        .map(|v| v.trim_matches('"').to_string())
        .unwrap_or_default();
    let mut lines: Vec<&str> = database
        .lines()
        .filter(|l| !l.starts_with("password = "))
        .collect();
    lines.push("password_env = \"IT_CHILDENV_DB_PASSWORD\"\n");
    let database = lines.join("\n");
    let env_file = dir.join("child-env");
    let config = format!(
        "{database}
[admin]
bind = \"127.0.0.1:0\"
cache_dir = \"{}\"

[publish]
backend = \"command\"
command = \"env > '{}'\"
{}",
        dir.join("admin").display(),
        env_file.display(),
        source("it_pr_childenv", &dir, false)
    );
    let mut child = start_with_env(
        &dir,
        &config,
        &["generate"],
        &[
            ("IT_CHILDENV_DB_PASSWORD", &password),
            ("TILEFEED_ADMIN_TOKEN", "childenv-token-marker"),
            ("TILEFEED_PG_TENANT", "childenv-prefixed-marker"),
            ("IT_CHILDENV_UNRELATED", "childenv-unrelated-marker"),
        ],
    );
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(started.elapsed() < Duration::from_secs(60), "{}", log(&dir));
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "{}", log(&dir));
    let env = std::fs::read_to_string(&env_file).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(!env.contains("IT_CHILDENV_DB_PASSWORD="), "{env}");
    assert!(!env.contains("childenv-token-marker"), "{env}");
    assert!(!env.contains("childenv-prefixed-marker"), "{env}");
    assert!(
        env.contains("IT_CHILDENV_UNRELATED=childenv-unrelated-marker"),
        "{env}"
    );
    assert!(env.contains("TILEFEED_MBTILES_PATH="), "{env}");
}
