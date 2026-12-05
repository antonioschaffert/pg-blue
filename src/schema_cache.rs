//! The last schema loaded for each connection, cached on disk so the sidebar
//! and autocomplete are ready instantly on the next connect. The live schema
//! still loads in the background and replaces it (and the cache) when done.
//! Stored as JSON under `<config dir>/pg-blue/schemas/<hash of connection name>.json`.

use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::db::Schema;

/// Bump when the cached format changes; older files are ignored.
const VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
struct CacheFile {
    version: u32,
    /// The connection label (for humans reading the file).
    connection: String,
    /// Unix seconds when this schema was loaded.
    saved_at: u64,
    schema: Schema,
}

fn path(connection: &str) -> Option<PathBuf> {
    let mut h = DefaultHasher::new();
    connection.hash(&mut h);
    Some(dirs::config_dir()?.join("pg-blue").join("schemas").join(format!("{:016x}.json", h.finish())))
}

/// The cached schema and when it was saved (unix seconds), if any.
pub fn load(connection: &str) -> Option<(Schema, u64)> {
    let text = std::fs::read_to_string(path(connection)?).ok()?;
    let file: CacheFile = serde_json::from_str(&text).ok()?;
    (file.version == VERSION && file.connection == connection).then_some((file.schema, file.saved_at))
}

/// Saves `schema` for `connection` (atomically; errors are ignored, it's a cache).
pub fn save(connection: &str, schema: &Schema) {
    let Some(path) = path(connection) else { return };
    let file = CacheFile {
        version: VERSION,
        connection: connection.to_string(),
        saved_at: SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
        schema: schema.clone(),
    };
    let Ok(json) = serde_json::to_vec(&file) else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, json).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// "just now", "5 min ago", "3 h ago", "2 d ago".
pub fn age(saved_at: u64) -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(saved_at);
    match now.saturating_sub(saved_at) {
        s if s < 60 => "just now".into(),
        s if s < 3600 => format!("{} min ago", s / 60),
        s if s < 86_400 => format!("{} h ago", s / 3600),
        s => format!("{} d ago", s / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{ColumnInfo, Dialect, ForeignKey, RelKind, Relation};

    #[test]
    fn schema_round_trips_through_json() {
        let mut s = Schema { dialect: Dialect::Soql, default_schema: "sobjects".into(), ..Default::default() };
        s.schemas.insert(
            "sobjects".into(),
            vec![Relation {
                schema: "sobjects".into(),
                name: "Account".into(),
                kind: RelKind::Table,
                columns: vec![ColumnInfo { name: "Id".into(), data_type: "id".into(), has_default: true, not_null: true, comment: None }],
                estimated_rows: 42,
            }],
        );
        s.primary_keys.insert(("sobjects".into(), "Account".into()), vec!["Id".into()]);
        s.sf_parents.insert(("contact".into(), "account".into()), ("Account".into(), "Account".into()));
        s.foreign_keys.push(ForeignKey {
            from_schema: "sobjects".into(),
            from_table: "Contact".into(),
            from_columns: vec!["AccountId".into()],
            to_schema: "sobjects".into(),
            to_table: "Account".into(),
            to_columns: vec!["Id".into()],
        });
        let json = serde_json::to_string(&s).unwrap();
        let back: Schema = serde_json::from_str(&json).unwrap();
        assert_eq!(back.dialect, Dialect::Soql);
        assert_eq!(back.find(None, "account").unwrap().estimated_rows, 42);
        assert_eq!(back.primary_keys.len(), 1);
        assert_eq!(back.sf_parents.get(&("contact".into(), "account".into())).unwrap().1, "Account");
        assert_eq!(back.foreign_keys, s.foreign_keys);
    }

    #[test]
    fn ages() {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        assert_eq!(age(now), "just now");
        assert_eq!(age(now - 300), "5 min ago");
        assert_eq!(age(now - 7200), "2 h ago");
    }
}
