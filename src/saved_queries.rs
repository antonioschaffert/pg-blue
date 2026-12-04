//! Query tabs are saved automatically, per connection, and reopened the next
//! time that connection is opened. Stored as JSON under
//! `<config dir>/pg-blue/queries/<hash of connection name>.json`.

use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    path::PathBuf,
};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct SavedQuery {
    pub title: String,
    pub sql: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct SavedQueries {
    /// The connection label these belong to (for humans reading the file).
    #[serde(default)]
    pub connection: String,
    #[serde(default)]
    pub tabs: Vec<SavedQuery>,
}

fn path(connection: &str) -> Option<PathBuf> {
    let mut h = DefaultHasher::new();
    connection.hash(&mut h);
    Some(
        dirs::config_dir()?
            .join("pg-blue")
            .join("queries")
            .join(format!("{:016x}.json", h.finish())),
    )
}

pub fn load(connection: &str) -> SavedQueries {
    path(connection)
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Writes atomically (temp file + rename) so a crash mid-write never leaves a
/// half-written file that would lose every saved query.
pub fn save(connection: &str, tabs: Vec<SavedQuery>) -> std::io::Result<()> {
    let Some(path) = path(connection) else { return Ok(()) };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = SavedQueries { connection: connection.to_string(), tabs };
    let json = serde_json::to_string_pretty(&file).map_err(std::io::Error::other)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(tmp, path)
}
