//! Query history per connection: the last statements you ran, newest first,
//! saved under `<config dir>/pg-blue/history/<hash of connection name>.json`.

use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

const MAX_ENTRIES: usize = 200;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Entry {
    pub sql: String,
    /// Unix seconds.
    pub at: u64,
    pub ok: bool,
    /// "123 rows · 45 ms" or the first line of the error.
    pub summary: String,
}

fn path(connection: &str) -> Option<PathBuf> {
    let mut h = DefaultHasher::new();
    connection.hash(&mut h);
    Some(dirs::config_dir()?.join("pg-blue").join("history").join(format!("{:016x}.json", h.finish())))
}

pub fn load(connection: &str) -> Vec<Entry> {
    path(connection)
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Adds a run to the front, dropping an identical earlier entry, and saves.
pub fn record(connection: &str, sql: &str, ok: bool, summary: &str) -> Vec<Entry> {
    let mut all = load(connection);
    let sql = sql.trim().to_string();
    all.retain(|e| e.sql != sql);
    all.insert(
        0,
        Entry {
            sql,
            at: SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
            ok,
            summary: summary.lines().next().unwrap_or("").chars().take(160).collect(),
        },
    );
    all.truncate(MAX_ENTRIES);
    if let Some(p) = path(connection) {
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_string_pretty(&all) {
            let tmp = p.with_extension("json.tmp");
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(&tmp, &p);
            }
        }
    }
    all
}

pub fn clear(connection: &str) {
    if let Some(p) = path(connection) {
        let _ = std::fs::remove_file(p);
    }
}

/// Whether a statement (comments stripped) changes data or schema.
pub fn is_write(sql: &str) -> bool {
    let mut words = Vec::new();
    for line in sql.lines() {
        let line = line.split("--").next().unwrap_or("");
        words.extend(line.split(|c: char| !c.is_alphanumeric() && c != '_').filter(|w| !w.is_empty()).map(str::to_uppercase));
    }
    const WRITES: &[&str] = &[
        "INSERT", "UPDATE", "DELETE", "MERGE", "UPSERT", "TRUNCATE", "DROP", "ALTER", "CREATE", "GRANT",
        "REVOKE", "REPLACE", "RENAME", "COPY", "VACUUM", "REINDEX", "CLUSTER",
    ];
    // Only statement-leading keywords count, so `SELECT ... WHERE updated` is a read.
    let mut leading = true;
    for w in &words {
        if leading && WRITES.contains(&w.as_str()) {
            return true;
        }
        // After WITH (CTEs) a write can follow the CTE list: `WITH x AS (...) DELETE ...`.
        leading = matches!(w.as_str(), "WITH" | "AS" | "BEGIN" | "TRAN" | "TRANSACTION" | "EXPLAIN" | "ANALYZE")
            || (leading && w == "START");
    }
    // Writes anywhere after a statement separator.
    sql.split(';').skip(1).any(|s| {
        let first = s.split_whitespace().next().unwrap_or("").to_uppercase();
        WRITES.contains(&first.as_str())
    })
}

/// Statements split on `;`, with `--` comments and string literals blanked
/// so keywords inside them don't count. Each is uppercased, whitespace-collapsed.
fn statements(sql: &str) -> Vec<String> {
    let mut clean = String::with_capacity(sql.len());
    let mut chars = sql.chars().peekable();
    let mut in_str: Option<char> = None;
    while let Some(c) = chars.next() {
        match in_str {
            Some(q) => {
                if c == q {
                    in_str = None;
                    clean.push(c);
                } else {
                    clean.push(' ');
                }
            }
            None if c == '\'' || c == '"' => {
                in_str = Some(c);
                clean.push(c);
            }
            None if c == '-' && chars.peek() == Some(&'-') => {
                while chars.peek().is_some_and(|&n| n != '\n') {
                    chars.next();
                }
            }
            None => clean.push(c),
        }
    }
    clean
        .split(';')
        .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" ").to_uppercase())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Why a batch is destructive (drops objects, removes every row, or changes
/// every row), or `None`. Used to ask before running, on any connection.
pub fn destructive(sql: &str) -> Option<String> {
    let mut reasons: Vec<String> = Vec::new();
    for st in statements(sql) {
        let st = st.trim_start_matches("EXPLAIN ANALYZE ").to_string();
        let words: Vec<&str> = st.split(' ').collect();
        let first = words.first().copied().unwrap_or("");
        let has_where = words.contains(&"WHERE");
        let r = match first {
            "DROP" => Some(format!("{} permanently", words.iter().take(4).copied().collect::<Vec<_>>().join(" "))),
            "TRUNCATE" => Some("TRUNCATE removes every row".into()),
            "DELETE" if !has_where => Some("DELETE without WHERE removes every row".into()),
            "UPDATE" if !has_where => Some("UPDATE without WHERE changes every row".into()),
            "ALTER" if words.contains(&"DROP") => Some("ALTER … DROP removes a column, constraint or object".into()),
            "ALTER" if words.windows(2).any(|w| w == ["RENAME", "TO"] || w == ["RENAME", "COLUMN"]) => {
                Some("RENAME can break queries and apps that use the old name".into())
            }
            "VACUUM" if words.contains(&"FULL") => Some("VACUUM FULL locks the table exclusively while it rewrites it".into()),
            "REINDEX" | "CLUSTER" => Some(format!("{first} locks the table while it runs")),
            "REVOKE" => Some("REVOKE removes privileges".into()),
            _ => None,
        };
        // `WHERE 1=1` / `WHERE true` still touch every row.
        let r = r.or_else(|| {
            (matches!(first, "DELETE" | "UPDATE") && (st.contains("WHERE 1=1") || st.contains("WHERE 1 = 1") || st.ends_with("WHERE TRUE")))
                .then(|| format!("{first} with an always-true WHERE affects every row"))
        });
        if let Some(r) = r {
            if !reasons.contains(&r) {
                reasons.push(r);
            }
        }
    }
    (!reasons.is_empty()).then(|| reasons.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::{destructive, is_write};

    #[test]
    fn destructive_statements() {
        assert!(destructive("drop table orders").unwrap().contains("DROP TABLE ORDERS"));
        assert!(destructive("truncate orders").is_some());
        assert!(destructive("delete from orders").is_some());
        assert!(destructive("update orders set notes = 'x'").is_some());
        assert!(destructive("update orders set notes = 'x' where 1=1").is_some());
        assert!(destructive("alter table orders drop column notes").is_some());
        assert!(destructive("vacuum full orders").is_some());
        assert!(destructive("delete from orders where id = 1").is_none());
        assert!(destructive("update t set a = 'drop table x' where id = 2").is_none());
        assert!(destructive("-- drop table x\nselect 1").is_none());
        assert!(destructive("vacuum analyze orders").is_none());
        assert!(destructive("BEGIN; DELETE FROM t; ROLLBACK").is_some());
    }

    #[test]
    fn writes_are_detected() {
        assert!(is_write("delete from orders where id = 1"));
        assert!(is_write("-- tidy up\nUPDATE t SET a = 1"));
        assert!(is_write("BEGIN; UPDATE t SET a = 1; COMMIT"));
        assert!(is_write("select 1; drop table x"));
        assert!(!is_write("SELECT updated_at, deleted FROM t WHERE status = 'update'"));
        assert!(!is_write("select now()"));
    }
}
