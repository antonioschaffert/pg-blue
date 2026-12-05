//! Starred tables per connection, pinned to the top of the sidebar. Stored as
//! JSON under `<config dir>/pg-blue/favorites/<hash of connection name>.json`.

use std::{
    collections::{BTreeSet, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    path::PathBuf,
};

fn path(connection: &str) -> Option<PathBuf> {
    let mut h = DefaultHasher::new();
    connection.hash(&mut h);
    Some(dirs::config_dir()?.join("pg-blue").join("favorites").join(format!("{:016x}.json", h.finish())))
}

/// (schema, relation) pairs.
pub fn load(connection: &str) -> BTreeSet<(String, String)> {
    path(connection)
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save(connection: &str, favorites: &BTreeSet<(String, String)>) {
    let Some(p) = path(connection) else { return };
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(json) = serde_json::to_string_pretty(favorites) {
        let tmp = p.with_extension("json.tmp");
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, &p);
        }
    }
}
