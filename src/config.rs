//! Saved connections, stored as JSON in the platform config directory
//! (~/Library/Application Support/pg-blue on macOS, %APPDATA%\pg-blue on Windows).

use std::path::PathBuf;

use anyhow::Result;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ConnectionConfig {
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

pub fn load() -> Vec<ConnectionConfig> {
    path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str::<Store>(&s).ok())
        .map(|s| s.connections)
        .unwrap_or_default()
}

pub fn save(connections: &[ConnectionConfig]) -> Result<()> {
    let Some(path) = path() else { return Ok(()) };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let json = serde_json::to_string_pretty(&Store {
        connections: connections.to_vec(),
    })?;
    std::fs::write(&path, json)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Saves `cfg`, replacing an entry with the same display name.
pub fn remember(cfg: &ConnectionConfig) -> Result<()> {
    let mut all = load();
    let name = cfg.display_name();
    all.retain(|c| c.display_name() != name);
    all.insert(0, cfg.clone());
    save(&all)
}

pub fn forget(cfg: &ConnectionConfig) -> Result<()> {
    let mut all = load();
    let name = cfg.display_name();
    all.retain(|c| c.display_name() != name);
    save(&all)
}
