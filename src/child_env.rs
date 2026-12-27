//! The programs tilefeed starts (Tippecanoe, ogr2ogr, `aws`, a `[publish]`
//! command, `--version` checks) get its environment without tilefeed's own
//! secrets. Once a child execs it is dumpable again (see `dumpable.rs`), so
//! whatever its environment holds, processes of the same user can read from
//! its `/proc/<pid>/environ` while it runs.
//!
//! Removed from every child's environment:
//!
//! - the admin API's token: `TILEFEED_ADMIN_TOKEN`, and `[admin] token_env`
//!   when it names another variable;
//! - every `password_env` variable: `[database]`'s, the config sources',
//!   `[updates] listen_database`'s, and an admin definition's (once read, by
//!   [`hide`]); and, with `[admin]` configured, every variable starting with
//!   its `password_env_prefix` (default `TILEFEED_PG_`), so a definition's
//!   variable is gone before a PUT names it;
//! - the `TILES_` variables of secret keys ([`TILES_SECRETS`]).
//!
//! Everything else stays: `PATH`, `HOME`, `AWS_*` for `aws`, the variables a
//! publish command reads. No child needs any of the removed ones today
//! (Tippecanoe and ogr2ogr read the GeoJSON tilefeed exported; neither
//! connects to PostgreSQL). One that ever does gets only the one it needs:
//! `.env(name, value)` on the command [`command`] returned, after the removal.
//!
//! Build every child with [`command`] or [`std_command`]: clippy's
//! `disallowed-methods` (clippy.toml) refuses `Command::new` elsewhere.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::sync::Mutex;

use crate::config::{AppConfig, DEFAULT_ADMIN_TOKEN_ENV};

/// The `TILES_` variables that carry secrets: the config keys `[database]
/// password`, `[updates.listen_database] password`, `[webhook] secret` and
/// `[publish] mapbox_token` set from the environment.
pub(crate) const TILES_SECRETS: &[&str] = &[
    "TILES_DATABASE__PASSWORD",
    "TILES_UPDATES__LISTEN_DATABASE__PASSWORD",
    "TILES_WEBHOOK__SECRET",
    "TILES_PUBLISH__MAPBOX_TOKEN",
];

/// Names and prefixes learnt from the config and from `password_env`s read.
#[derive(Debug, Default)]
struct Hidden {
    names: BTreeSet<String>,
    prefixes: BTreeSet<String>,
}

static HIDDEN: Mutex<Hidden> = Mutex::new(Hidden {
    names: BTreeSet::new(),
    prefixes: BTreeSet::new(),
});

fn hidden() -> std::sync::MutexGuard<'static, Hidden> {
    HIDDEN.lock().unwrap_or_else(|e| e.into_inner())
}

/// Learns the secret variables `config` names. Right after it is loaded,
/// before any child starts.
pub(crate) fn configure(config: &AppConfig) {
    let mut h = hidden();
    if let Some(admin) = &config.admin {
        h.names.insert(admin.token_env().to_string());
        // An empty prefix allows any name; it can't say which are secrets.
        let prefix = admin.password_env_prefix();
        if !prefix.is_empty() {
            h.prefixes.insert(prefix.to_string());
        }
    }
    // `[database] password_env` was read (and cleared) by `load_config`,
    // which hid it then.
    let databases = config
        .sources
        .iter()
        .filter_map(|s| s.database.as_ref())
        .chain(config.updates.listen_database.as_ref());
    for db in databases {
        if let Some(var) = &db.password_env {
            h.names.insert(var.clone());
        }
    }
}

/// Removes `var` from the environment of children started from now on:
/// called wherever a `password_env` is read.
pub(crate) fn hide(var: &str) {
    if !var.is_empty() {
        hidden().names.insert(var.to_string());
    }
}

/// An environment variable name equal to `name`: on Windows, where names
/// aren't case-sensitive, ignoring ASCII case.
fn same_name(var: &str, name: &str) -> bool {
    if cfg!(windows) {
        var.eq_ignore_ascii_case(name)
    } else {
        var == name
    }
}

fn starts_with(var: &str, prefix: &str) -> bool {
    if cfg!(windows) {
        var.len() >= prefix.len()
            && var.is_char_boundary(prefix.len())
            && var[..prefix.len()].eq_ignore_ascii_case(prefix)
    } else {
        var.starts_with(prefix)
    }
}

/// Which of `vars` (an environment's names) a child must not get.
fn to_remove<'a>(
    vars: impl IntoIterator<Item = &'a OsStr>,
    names: &BTreeSet<String>,
    prefixes: &BTreeSet<String>,
) -> Vec<OsString> {
    vars.into_iter()
        .filter(|var| {
            // A name that isn't UTF-8 is none of ours.
            let Some(var) = var.to_str() else {
                return false;
            };
            same_name(var, DEFAULT_ADMIN_TOKEN_ENV)
                || TILES_SECRETS.iter().any(|n| same_name(var, n))
                || names.iter().any(|n| same_name(var, n))
                || prefixes.iter().any(|p| starts_with(var, p))
        })
        .map(OsStr::to_os_string)
        .collect()
}

/// The variables of this process's environment a child must not get.
fn secrets_in_environment() -> Vec<OsString> {
    let vars: Vec<OsString> = std::env::vars_os().map(|(k, _)| k).collect();
    let h = hidden();
    to_remove(vars.iter().map(OsString::as_os_str), &h.names, &h.prefixes)
}

/// Removes tilefeed's secrets from `cmd`'s environment.
fn scrub(cmd: &mut std::process::Command) {
    for var in secrets_in_environment() {
        cmd.env_remove(var);
    }
}

/// `std::process::Command::new(program)`, without tilefeed's secrets in its
/// environment.
pub(crate) fn std_command(program: impl AsRef<OsStr>) -> std::process::Command {
    #[allow(clippy::disallowed_methods)] // the one place children are built
    let mut cmd = std::process::Command::new(program);
    scrub(&mut cmd);
    cmd
}

/// `tokio::process::Command::new(program)`, without tilefeed's secrets in
/// its environment.
pub(crate) fn command(program: impl AsRef<OsStr>) -> tokio::process::Command {
    #[allow(clippy::disallowed_methods)] // the one place children are built
    let mut cmd = tokio::process::Command::new(program);
    scrub(cmd.as_std_mut());
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn removed(vars: &[&str], names: &[&str], prefixes: &[&str]) -> Vec<String> {
        let vars: Vec<OsString> = vars.iter().map(OsString::from).collect();
        to_remove(
            vars.iter().map(OsString::as_os_str),
            &set(names),
            &set(prefixes),
        )
        .into_iter()
        .map(|v| v.into_string().unwrap())
        .collect()
    }

    #[test]
    fn the_secrets_are_removed_and_nothing_else() {
        let vars = [
            "PATH",
            "HOME",
            "TILEFEED_ADMIN_TOKEN",
            "MY_ADMIN_TOKEN",
            "GEODATA_DB_PW",
            "TILEFEED_PG_TENANT_1",
            "TILEFEED_PG_",
            "TILEFEED_PGX",
            "TILES_DATABASE__PASSWORD",
            "TILES_DATABASE__HOST",
            "TILES_WEBHOOK__SECRET",
            "TILES_PUBLISH__MAPBOX_TOKEN",
            "TILES_UPDATES__LISTEN_DATABASE__PASSWORD",
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "TILEFEED_MBTILES_PATH",
            "TILEFEED_DUMPABLE",
            "MY_PUBLISH_SETTING",
        ];
        let out = removed(
            &vars,
            &["MY_ADMIN_TOKEN", "GEODATA_DB_PW"],
            &["TILEFEED_PG_"],
        );
        assert_eq!(
            out,
            [
                "TILEFEED_ADMIN_TOKEN",
                "MY_ADMIN_TOKEN",
                "GEODATA_DB_PW",
                "TILEFEED_PG_TENANT_1",
                "TILEFEED_PG_",
                "TILES_DATABASE__PASSWORD",
                "TILES_WEBHOOK__SECRET",
                "TILES_PUBLISH__MAPBOX_TOKEN",
                "TILES_UPDATES__LISTEN_DATABASE__PASSWORD",
            ]
        );
        // Without a config, the default token and the TILES_ secrets only.
        assert_eq!(
            removed(&vars, &[], &[]),
            [
                "TILEFEED_ADMIN_TOKEN",
                "TILES_DATABASE__PASSWORD",
                "TILES_WEBHOOK__SECRET",
                "TILES_PUBLISH__MAPBOX_TOKEN",
                "TILES_UPDATES__LISTEN_DATABASE__PASSWORD",
            ]
        );
        // Names are matched whole: a longer or shorter name is another one.
        assert!(removed(&["GEODATA_DB_PW_2", "GEODATA_DB"], &["GEODATA_DB_PW"], &[]).is_empty());
    }

    #[test]
    fn names_differ_by_case_except_on_windows() {
        let out = removed(
            &["tilefeed_admin_token", "tilefeed_pg_a"],
            &[],
            &["TILEFEED_PG_"],
        );
        if cfg!(windows) {
            assert_eq!(out, ["tilefeed_admin_token", "tilefeed_pg_a"]);
        } else {
            assert!(out.is_empty(), "{out:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_name_that_isnt_utf8_is_kept() {
        use std::os::unix::ffi::OsStrExt;
        let var = OsStr::from_bytes(b"TILEFEED_PG_\xff");
        assert!(to_remove([var], &set(&[]), &set(&["TILEFEED_PG_"])).is_empty());
    }

    #[test]
    fn the_config_names_its_secret_variables_and_reading_one_hides_it() {
        let id = std::process::id();
        let db_var = format!("CHILDENV_TEST_DB_PASSWORD_ENV_{id}");
        let source_var = format!("CHILDENV_TEST_SOURCE_PASSWORD_{id}");
        std::env::set_var(&db_var, "pw");
        let dir = std::env::temp_dir().join(format!("tilefeed-childenv-{id}"));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            format!(
                r#"
[database]
host = "localhost"
port = 5432
user = "u"
dbname = "d"
password_env = "{db_var}"

[admin]
bind = "127.0.0.1:0"
cache_dir = "/tmp/x"
token_env = "CHILDENV_TEST_ADMIN_TOKEN"
password_env_prefix = "CHILDENV_TEST_PG_"

[updates]
listen_database = {{ password_env = "CHILDENV_TEST_LISTEN_PASSWORD" }}

[[sources]]
name = "a"
mbtiles_path = "a.mbtiles"
min_zoom = 0
max_zoom = 2
database = {{ password_env = "{source_var}" }}

[[sources.layers]]
name = "l"
table = "t"
"#
            ),
        )
        .unwrap();
        let loaded = crate::config::load_config(path.to_str().unwrap());
        std::env::remove_var(&db_var);
        let _ = std::fs::remove_dir_all(&dir);
        let config = loaded.unwrap();
        // Read (and cleared) while loading: hidden then.
        assert!(config.database.password_env.is_none());
        assert!(hidden().names.contains(&db_var));
        configure(&config);
        let h = hidden();
        for name in [
            "CHILDENV_TEST_ADMIN_TOKEN",
            "CHILDENV_TEST_LISTEN_PASSWORD",
            source_var.as_str(),
        ] {
            assert!(h.names.contains(name), "{name}: {h:?}");
        }
        assert!(h.prefixes.contains("CHILDENV_TEST_PG_"), "{h:?}");
        drop(h);

        // An admin definition's, once resolved.
        let definition_var = format!("CHILDENV_TEST_PG_DEFINITION_{id}");
        std::env::set_var(&definition_var, "pw");
        let definition = crate::config::SourceDatabaseConfig {
            password_env: Some(definition_var.clone()),
            ..Default::default()
        };
        let resolved = definition.resolve(&config.database);
        std::env::remove_var(&definition_var);
        resolved.unwrap();
        assert!(hidden().names.contains(&definition_var));
    }

    /// A child started with [`command`] (here a publish command printing
    /// its environment) doesn't get the token or a password variable, and
    /// gets everything else.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_child_gets_everything_but_the_secrets() {
        let id = std::process::id();
        let password_var = format!("CHILDENV_TEST_DB_PASSWORD_{id}");
        let other_var = format!("CHILDENV_TEST_UNRELATED_{id}");
        let prefixed_var = format!("CHILDENV_TEST_CHILD_PG_{id}");
        std::env::set_var(&password_var, "child-env-password-marker");
        std::env::set_var(&other_var, "child-env-unrelated-marker");
        std::env::set_var(&prefixed_var, "child-env-prefixed-marker");
        hide(&password_var);
        hidden()
            .prefixes
            .insert("CHILDENV_TEST_CHILD_PG_".to_string());

        let dir = std::env::temp_dir().join(format!("tilefeed-childenv-run-{id}"));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("env.txt");
        let publisher = crate::storage::StoragePublisher::Command {
            command: format!("env > '{}'", out.display()),
        };
        // TILEFEED_ADMIN_TOKEN is removed whatever the config; checked only
        // when this process has it (set here, it would race other tests).
        let token = std::env::var_os(DEFAULT_ADMIN_TOKEN_ENV);
        publisher
            .publish_mbtiles(dir.join("x.mbtiles").to_str().unwrap(), "test")
            .await
            .unwrap();
        let env = std::fs::read_to_string(&out).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        for var in [&password_var, &other_var, &prefixed_var] {
            std::env::remove_var(var);
        }

        assert!(!env.contains("child-env-password-marker"), "{env}");
        assert!(!env.contains("child-env-prefixed-marker"), "{env}");
        assert!(
            env.contains(&format!("{other_var}=child-env-unrelated-marker")),
            "{env}"
        );
        assert!(env.contains("TILEFEED_MBTILES_PATH="), "{env}");
        assert!(env.contains("PATH="), "{env}");
        if token.is_some() {
            assert!(
                !env.contains(&format!("{DEFAULT_ADMIN_TOKEN_ENV}=")),
                "{env}"
            );
        }
    }
}
