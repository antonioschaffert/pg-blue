//! Saved connections, stored as JSON in the platform config directory
//! (~/Library/Application Support/pg-blue on macOS, %APPDATA%\pg-blue on Windows).
//!
//! On macOS, passwords (the password field, and any password inside a URL)
//! are kept in the Keychain instead of the file; see `secrets`. `load` and
//! `save` handle that, so the rest of the app sees full configs.

use std::path::PathBuf;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::secrets;

/// Which database a connection talks to. Older saved connections have no
/// `kind` and are PostgreSQL.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DbKind {
    #[default]
    Postgres,
    Mysql,
    /// Microsoft SQL Server / Azure SQL.
    Mssql,
    /// Read-only: SOQL queries only, never writes.
    Salesforce,
}

impl DbKind {
    pub const ALL: [DbKind; 4] = [DbKind::Postgres, DbKind::Mysql, DbKind::Mssql, DbKind::Salesforce];

    pub fn label(self) -> &'static str {
        match self {
            DbKind::Postgres => "PostgreSQL",
            DbKind::Mysql => "MySQL",
            DbKind::Mssql => "SQL Server",
            DbKind::Salesforce => "Salesforce",
        }
    }

    pub fn default_port(self) -> u16 {
        match self {
            DbKind::Postgres => 5432,
            DbKind::Mysql => 3306,
            DbKind::Mssql => 1433,
            DbKind::Salesforce => 443,
        }
    }

    pub fn default_user(self) -> &'static str {
        match self {
            DbKind::Postgres => "postgres",
            DbKind::Mysql => "root",
            DbKind::Mssql => "sa",
            DbKind::Salesforce => "",
        }
    }

    pub fn url_example(self) -> &'static str {
        match self {
            DbKind::Postgres => "postgres://user:password@host:5432/dbname",
            DbKind::Mysql => "mysql://user:password@host:3306/dbname",
            DbKind::Mssql => "mssql://user:password@host:1433/dbname",
            DbKind::Salesforce => "salesforce://<sf org alias>",
        }
    }

    /// Guesses the kind from a URL scheme (`mysql://`, `mariadb://`).
    pub fn from_url(url: &str) -> Option<DbKind> {
        let scheme = url.trim().split_once("://")?.0.to_lowercase();
        match scheme.as_str() {
            "postgres" | "postgresql" => Some(DbKind::Postgres),
            "mysql" | "mariadb" => Some(DbKind::Mysql),
            "mssql" | "sqlserver" => Some(DbKind::Mssql),
            "salesforce" | "sf" => Some(DbKind::Salesforce),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ConnectionConfig {
    #[serde(default, skip_serializing_if = "is_postgres")]
    pub kind: DbKind,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub port: String,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub database: String,
    /// Badge/environment: "" or "auto" (guess from the name), "dev", "qa",
    /// "staging", "prod", "none", or a "#rrggbb" custom color.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub env: String,
    /// Refuse writes: Postgres enforces it server-side
    /// (default_transaction_read_only), other databases are guarded in the app.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
    /// On disk: the password is in the Keychain under this connection's name.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keychain: bool,
}

fn is_postgres(k: &DbKind) -> bool {
    *k == DbKind::Postgres
}

impl ConnectionConfig {
    pub fn display_name(&self) -> String {
        if !self.name.trim().is_empty() {
            return self.name.trim().to_string();
        }
        if !self.url.trim().is_empty() {
            // Strip any password from the URL before showing it.
            let url = self.url.trim();
            if let Some((scheme, rest)) = url.split_once("://") {
                if let Some((creds, host)) = rest.rsplit_once('@') {
                    let user = creds.split(':').next().unwrap_or("");
                    return format!("{scheme}://{user}@{host}");
                }
            }
            return url.to_string();
        }
        let host = if self.host.is_empty() { "localhost" } else { &self.host };
        let db = if self.database.is_empty() { "postgres" } else { &self.database };
        format!("{db} @ {host}")
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Store {
    connections: Vec<ConnectionConfig>,
}

fn path() -> Option<PathBuf> {
    Some(dirs::config_dir()?.join("pg-blue").join("connections.json"))
}

/// The stored secret: the password field, or the password inside the URL.
#[derive(Serialize, Deserialize, Default)]
struct Secret {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    password: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    url_password: String,
}

fn read_store() -> Vec<ConnectionConfig> {
    path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str::<Store>(&s).ok())
        .map(|s| s.connections)
        .unwrap_or_default()
}

/// Loads saved connections with their passwords filled back in from the
/// Keychain. Any passwords still in the file (from before Keychain support)
/// are moved into the Keychain on the way.
pub fn load() -> Vec<ConnectionConfig> {
    let mut all = read_store();
    let needs_migration = secrets::available()
        && all.iter().any(|c| !c.password.is_empty() || secrets::split_url_password(&c.url).1.is_some());
    for c in &mut all {
        if c.keychain {
            if let Some(json) = secrets::get(&c.display_name()) {
                let secret: Secret = serde_json::from_str(&json).unwrap_or_default();
                if c.password.is_empty() {
                    c.password = secret.password;
                }
                if !secret.url_password.is_empty() {
                    c.url = secrets::join_url_password(&c.url, &secret.url_password);
                }
            }
            c.keychain = false;
        }
    }
    if needs_migration {
        if let Err(err) = save(&all) {
            eprintln!("could not move passwords to the Keychain: {err:#}");
        }
    }
    all
}

/// Saves connections. On macOS, passwords go to the Keychain and the file
/// keeps only `"keychain": true`; if the Keychain refuses, the password is
/// kept in the file (0600) rather than lost.
pub fn save(connections: &[ConnectionConfig]) -> Result<()> {
    let Some(path) = path() else { return Ok(()) };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut on_disk = Vec::with_capacity(connections.len());
    for c in connections {
        let mut c = c.clone();
        c.keychain = false;
        if secrets::available() {
            let (url, url_password) = secrets::split_url_password(&c.url);
            let secret = Secret { password: c.password.clone(), url_password: url_password.unwrap_or_default() };
            let name = c.display_name();
            if secret.password.is_empty() && secret.url_password.is_empty() {
                secrets::delete(&name);
            } else {
                match secrets::set(&name, &serde_json::to_string(&secret)?) {
                    Ok(()) => {
                        c.url = url;
                        c.password.clear();
                        c.keychain = true;
                    }
                    Err(err) => eprintln!("Keychain unavailable for '{name}', keeping password in file: {err:#}"),
                }
            }
        }
        on_disk.push(c);
    }
    let json = serde_json::to_string_pretty(&Store { connections: on_disk })?;
    // Write atomically so a crash can't truncate the list.
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// Whether two configs point at the same place (ignoring name, badge, password).
pub fn same_target(a: &ConnectionConfig, b: &ConnectionConfig) -> bool {
    a.kind == b.kind
        && secrets::split_url_password(a.url.trim()).0 == secrets::split_url_password(b.url.trim()).0
        && a.host.trim() == b.host.trim()
        && a.port.trim() == b.port.trim()
        && a.user.trim() == b.user.trim()
        && a.database.trim() == b.database.trim()
}

/// A name for `cfg` that doesn't collide with a saved connection pointing
/// somewhere else: "Shop QA" becomes "Shop QA (2)". Editing the same target
/// keeps its name.
pub fn unique_name(cfg: &ConnectionConfig) -> String {
    let all = load();
    let base = cfg.display_name();
    let taken = |n: &str| all.iter().any(|c| c.display_name() == n && !same_target(c, cfg));
    if !taken(&base) {
        return base;
    }
    (2..).map(|i| format!("{base} ({i})")).find(|n| !taken(n)).unwrap()
}

/// Saves `cfg`, replacing an entry with the same display name.
pub fn remember(cfg: &ConnectionConfig) -> Result<()> {
    let mut all = load();
    let name = cfg.display_name();
    all.retain(|c| c.display_name() != name);
    all.insert(0, cfg.clone());
    save(&all)
}

/// Adds `cfg` at the end unless a connection with the same display name is
/// already saved. Used for the bundled sample so it never jumps to the top
/// or overwrites edits.
pub fn add_if_missing(cfg: &ConnectionConfig) -> Result<bool> {
    let mut all = load();
    let name = cfg.display_name();
    if all.iter().any(|c| c.display_name() == name) {
        return Ok(false);
    }
    all.push(cfg.clone());
    save(&all)?;
    Ok(true)
}

/// A one-line summary of where a connection points, without the password.
pub fn target_summary(cfg: &ConnectionConfig) -> String {
    let kind_prefix = if cfg.kind == DbKind::Postgres { String::new() } else { format!("{} · ", cfg.kind.label()) };
    let summary = target_summary_inner(cfg);
    if summary.is_empty() { summary } else { format!("{kind_prefix}{summary}") }
}

fn target_summary_inner(cfg: &ConnectionConfig) -> String {
    if cfg.kind == DbKind::Salesforce {
        return format!("{} (read-only)", crate::db::salesforce::org_label(cfg));
    }
    if !cfg.url.trim().is_empty() && cfg.kind == DbKind::Mssql {
        return match reqwest::Url::parse(cfg.url.trim()) {
            Ok(u) => format!(
                "{}@{}:{}{}",
                if u.username().is_empty() { "sa" } else { u.username() },
                u.host_str().unwrap_or("localhost"),
                u.port().unwrap_or(1433),
                u.path()
            ),
            Err(_) => String::new(),
        };
    }
    if !cfg.url.trim().is_empty() && cfg.kind == DbKind::Mysql {
        if let Ok(o) = mysql_async::Opts::from_url(cfg.url.trim()) {
            return format!(
                "{}@{}:{}/{}",
                o.user().unwrap_or("root"),
                o.ip_or_hostname(),
                o.tcp_port(),
                o.db_name().unwrap_or("")
            );
        }
        return String::new();
    }
    if !cfg.url.trim().is_empty() {
        if let Ok(pg) = cfg.url.trim().parse::<tokio_postgres::Config>() {
            let host = pg
                .get_hosts()
                .first()
                .map(|h| match h {
                    tokio_postgres::config::Host::Tcp(h) => h.clone(),
                    #[cfg(unix)]
                    tokio_postgres::config::Host::Unix(p) => p.display().to_string(),
                })
                .unwrap_or_else(|| "localhost".into());
            let port = pg.get_ports().first().copied().unwrap_or(5432);
            let user = pg.get_user().unwrap_or("");
            let db = pg.get_dbname().unwrap_or(user);
            return format!("{user}@{host}:{port}/{db}");
        }
        return String::new();
    }
    let host = if cfg.host.is_empty() { "localhost" } else { &cfg.host };
    let port = if cfg.port.is_empty() { cfg.kind.default_port().to_string() } else { cfg.port.clone() };
    let user = if cfg.user.is_empty() { cfg.kind.default_user() } else { &cfg.user };
    let db = if cfg.database.is_empty() && cfg.kind == DbKind::Postgres { "postgres" } else { &cfg.database };
    format!("{user}@{host}:{port}/{db}")
}

pub fn forget(cfg: &ConnectionConfig) -> Result<()> {
    let mut all = load();
    let name = cfg.display_name();
    all.retain(|c| c.display_name() != name);
    secrets::delete(&name);
    save(&all)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Saving keeps the password out of the JSON and load() restores it.
    /// Uses the real Keychain on macOS, so it's opt-in:
    /// `cargo test keychain_round_trip -- --ignored`
    #[test]
    fn same_target_ignores_name_and_password() {
        let a = ConnectionConfig { name: "Shop QA".into(), url: "postgres://u:pw@h:5433/shop".into(), ..Default::default() };
        let b = ConnectionConfig { name: "Other".into(), url: "postgres://u@h:5433/shop".into(), env: "qa".into(), ..Default::default() };
        assert!(same_target(&a, &b));
        let sf = ConnectionConfig { name: "Shop QA".into(), url: "salesforce://dev04".into(), kind: DbKind::Salesforce, ..Default::default() };
        assert!(!same_target(&a, &sf));
    }

    #[test]
    #[ignore]
    fn keychain_round_trip() {
        let name = format!("pg-blue test {}", std::process::id());
        let cfg = ConnectionConfig {
            name: name.clone(),
            url: "postgres://app:Sup3r%40Secret@db.example.com:5432/shop".into(),
            password: "field-secret".into(),
            ..Default::default()
        };
        let mut all = load();
        all.push(cfg.clone());
        save(&all).unwrap();
        let raw = std::fs::read_to_string(path().unwrap()).unwrap();
        let cleanup = || {
            let _ = forget(&cfg);
        };
        let ok_file = !raw.contains("Sup3r") && !raw.contains("field-secret");
        let back = load().into_iter().find(|c| c.name == name);
        cleanup();
        assert!(ok_file, "password leaked into connections.json");
        let back = back.expect("connection saved");
        assert_eq!(back.url, cfg.url);
        assert_eq!(back.password, cfg.password);
        assert!(crate::secrets::get(&name).is_none(), "forget() removes the Keychain item");
    }
}
