//! MySQL / MariaDB driver (mysql_async).
//!
//! One connection runs queries; Cancel opens a short-lived second connection
//! to send `KILL QUERY <id>`, the standard way to stop a running statement.
//! "Schemas" in the sidebar are MySQL databases; the connected database is the
//! default one, so unqualified names resolve against it.

use std::{collections::{BTreeMap, HashMap}, time::{Duration, Instant}};

use anyhow::{Context as _, Result};
use mysql_async::{Conn, Opts, OptsBuilder, Row, Value, prelude::Queryable};
use tokio::sync::Mutex;

use super::{ColumnInfo, Dialect, ForeignKey, JsonColumn, QueryOutcome, RelKind, Relation, ResultSet, Schema};
use crate::config::ConnectionConfig;
use crate::json_shape::{JsonShape, SAMPLE_ROWS};

pub struct Mysql {
    conn: Mutex<Conn>,
    opts: Opts,
    connection_id: u32,
    database: String,
}

/// System databases hidden from the sidebar.
const SYSTEM_SCHEMAS: &[&str] = &["mysql", "information_schema", "performance_schema", "sys"];

fn q(ident: &str) -> String {
    Dialect::Mysql.quote(ident)
}

/// A MySQL value as display text; `None` for NULL.
fn text(v: &Value) -> Option<String> {
    match v {
        Value::NULL => None,
        Value::Bytes(b) => Some(String::from_utf8_lossy(b).into_owned()),
        Value::Int(i) => Some(i.to_string()),
        Value::UInt(u) => Some(u.to_string()),
        Value::Float(f) => Some(f.to_string()),
        Value::Double(d) => Some(d.to_string()),
        Value::Date(y, mo, d, h, mi, s, us) => Some(if (*h, *mi, *s, *us) == (0, 0, 0, 0) {
            format!("{y:04}-{mo:02}-{d:02}")
        } else if *us == 0 {
            format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}")
        } else {
            format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}.{us:06}")
        }),
        Value::Time(neg, days, h, m, s, us) => {
            let hours = *days * 24 + u32::from(*h);
            let sign = if *neg { "-" } else { "" };
            Some(if *us == 0 {
                format!("{sign}{hours:02}:{m:02}:{s:02}")
            } else {
                format!("{sign}{hours:02}:{m:02}:{s:02}.{us:06}")
            })
        }
    }
}

fn row_text(row: &Row, i: usize) -> Option<String> {
    row.as_ref(i).and_then(text)
}

fn row_string(row: &Row, i: usize) -> String {
    row_text(row, i).unwrap_or_default()
}

impl Mysql {
    pub async fn connect(cfg: &ConnectionConfig) -> Result<Mysql> {
        let opts: Opts = if !cfg.url.trim().is_empty() {
            Opts::from_url(cfg.url.trim()).context("invalid MySQL URL (mysql://user:password@host:3306/db)")?
        } else {
            OptsBuilder::default()
                .ip_or_hostname(if cfg.host.is_empty() { "localhost" } else { cfg.host.as_str() })
                .tcp_port(cfg.port.parse().unwrap_or(3306))
                .user(Some(if cfg.user.is_empty() { "root" } else { cfg.user.as_str() }))
                .pass((!cfg.password.is_empty()).then(|| cfg.password.clone()))
                .db_name((!cfg.database.is_empty()).then(|| cfg.database.clone()))
                .into()
        };
        let opts: Opts = OptsBuilder::from_opts(opts)
            .conn_ttl(None::<Duration>)
            .wait_timeout(Some(28_800))
            .into();
        let mut conn = tokio::time::timeout(Duration::from_secs(10), Conn::new(opts.clone()))
            .await
            .context("timed out connecting to MySQL")??;
        conn.query_drop("SET NAMES utf8mb4").await?;
        let database: Option<String> = conn.query_first("SELECT DATABASE()").await?;
        let connection_id = conn.id();
        Ok(Mysql { conn: Mutex::new(conn), opts, connection_id, database: database.unwrap_or_default() })
    }

    pub fn database(&self) -> &str {
        &self.database
    }

    pub async fn cancel(&self) -> Result<()> {
        let mut killer = Conn::new(self.opts.clone()).await?;
        killer.query_drop(format!("KILL QUERY {}", self.connection_id)).await?;
        killer.disconnect().await?;
        Ok(())
    }

    /// Runs one or more `;`-separated statements (text protocol). The last
    /// result set with columns is returned, like the Postgres driver.
    pub async fn run(&self, sql: &str) -> Result<QueryOutcome> {
        let started = Instant::now();
        let mut conn = self.conn.lock().await;
        let mut result = conn.query_iter(sql).await?;
        let mut last: Option<ResultSet> = None;
        let mut summary = String::new();
        loop {
            let columns = result.columns();
            let rows: Vec<Row> = result.collect().await?;
            match columns {
                Some(cols) if !cols.is_empty() => {
                    let set = ResultSet {
                        columns: cols.iter().map(|c| c.name_str().into_owned()).collect(),
                        rows: rows.iter().map(|r| (0..r.len()).map(|i| row_text(r, i)).collect()).collect(),
                    };
                    summary = format!("{} rows", set.rows.len());
                    last = Some(set);
                }
                _ => {
                    if last.is_none() {
                        summary = format!("{} rows affected", result.affected_rows());
                    }
                }
            }
            if result.is_empty() {
                break;
            }
        }
        drop(result);
        Ok(QueryOutcome { result: last, summary, elapsed: started.elapsed(), notices: Vec::new(), txn: Default::default() })
    }

    pub async fn load_schema(&self) -> Result<Schema> {
        let system = SYSTEM_SCHEMAS.iter().map(|s| format!("'{s}'")).collect::<Vec<_>>().join(", ");
        let tables = format!(
            "SELECT TABLE_SCHEMA, TABLE_NAME, TABLE_TYPE, COALESCE(TABLE_ROWS, 0)
             FROM information_schema.TABLES
             WHERE TABLE_SCHEMA NOT IN ({system})
             ORDER BY 1, 2"
        );
        let columns = format!(
            "SELECT TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME, COLUMN_TYPE,
                    (COLUMN_DEFAULT IS NOT NULL OR EXTRA LIKE '%auto_increment%' OR EXTRA LIKE '%GENERATED%'),
                    IS_NULLABLE = 'NO'
             FROM information_schema.COLUMNS
             WHERE TABLE_SCHEMA NOT IN ({system})
             ORDER BY TABLE_SCHEMA, TABLE_NAME, ORDINAL_POSITION"
        );
        let fks = format!(
            "SELECT TABLE_SCHEMA, TABLE_NAME, CONSTRAINT_NAME, COLUMN_NAME,
                    REFERENCED_TABLE_SCHEMA, REFERENCED_TABLE_NAME, REFERENCED_COLUMN_NAME
             FROM information_schema.KEY_COLUMN_USAGE
             WHERE REFERENCED_TABLE_NAME IS NOT NULL AND TABLE_SCHEMA NOT IN ({system})
             ORDER BY TABLE_SCHEMA, TABLE_NAME, CONSTRAINT_NAME, ORDINAL_POSITION"
        );
        let pks = format!(
            "SELECT TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME
             FROM information_schema.KEY_COLUMN_USAGE
             WHERE CONSTRAINT_NAME = 'PRIMARY' AND TABLE_SCHEMA NOT IN ({system})
             ORDER BY TABLE_SCHEMA, TABLE_NAME, ORDINAL_POSITION"
        );

        let mut conn = self.conn.lock().await;
        let table_rows: Vec<Row> = conn.query(tables).await?;
        let column_rows: Vec<Row> = conn.query(columns).await?;
        let fk_rows: Vec<Row> = conn.query(fks).await?;
        let pk_rows: Vec<Row> = conn.query(pks).await?;
        drop(conn);

        let mut cols: BTreeMap<(String, String), Vec<ColumnInfo>> = BTreeMap::new();
        for r in &column_rows {
            cols.entry((row_string(r, 0), row_string(r, 1))).or_default().push(ColumnInfo {
                name: row_string(r, 2),
                data_type: row_string(r, 3),
                has_default: row_string(r, 4) == "1",
                not_null: row_string(r, 5) == "1",
                comment: None,
            });
        }

        let mut schema = Schema::default();
        for r in &table_rows {
            let (s, n) = (row_string(r, 0), row_string(r, 1));
            let kind = if row_string(r, 2).contains("VIEW") { RelKind::View } else { RelKind::Table };
            let columns = cols.remove(&(s.clone(), n.clone())).unwrap_or_default();
            schema.schemas.entry(s.clone()).or_default().push(Relation {
                schema: s,
                name: n,
                kind,
                columns,
                estimated_rows: row_string(r, 3).parse().unwrap_or(0),
            });
        }

        // Group FK column rows by constraint, keeping column order.
        let mut fk_map: BTreeMap<(String, String, String), ForeignKey> = BTreeMap::new();
        for r in &fk_rows {
            let key = (row_string(r, 0), row_string(r, 1), row_string(r, 2));
            let fk = fk_map.entry(key).or_insert_with(|| ForeignKey {
                from_schema: row_string(r, 0),
                from_table: row_string(r, 1),
                from_columns: Vec::new(),
                to_schema: row_string(r, 4),
                to_table: row_string(r, 5),
                to_columns: Vec::new(),
            });
            fk.from_columns.push(row_string(r, 3));
            fk.to_columns.push(row_string(r, 6));
        }
        schema.foreign_keys = fk_map.into_values().collect();

        for r in &pk_rows {
            schema
                .primary_keys
                .entry((row_string(r, 0), row_string(r, 1)))
                .or_default()
                .push(row_string(r, 2));
        }
        Ok(schema)
    }

    /// Samples JSON columns, like the Postgres driver.
    pub async fn load_json_shapes(&self, columns: Vec<JsonColumn>) -> HashMap<JsonColumn, JsonShape> {
        const MAX_COLUMNS: usize = 200;
        let mut out = HashMap::new();
        for (schema, rel, col) in columns.into_iter().take(MAX_COLUMNS) {
            let sql = format!(
                "SELECT CAST(v AS CHAR) FROM (SELECT {c} AS v FROM {}.{} LIMIT {}) s WHERE v IS NOT NULL LIMIT {SAMPLE_ROWS}",
                q(&schema),
                q(&rel),
                SAMPLE_ROWS * 5,
                c = q(&col),
            );
            let rows: Vec<Row> = match self.conn.lock().await.query(sql).await {
                Ok(rows) => rows,
                Err(_) => continue,
            };
            let mut shape = JsonShape::default();
            for r in &rows {
                if let Some(Ok(v)) = row_text(r, 0).map(|t| serde_json::from_str(&t)) {
                    shape.add(&v);
                }
            }
            if shape.seen > 0 {
                out.insert((schema, rel, col), shape);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn value_text() {
        assert_eq!(text(&Value::NULL), None);
        assert_eq!(text(&Value::Bytes(b"hi".to_vec())).as_deref(), Some("hi"));
        assert_eq!(text(&Value::Int(-3)).as_deref(), Some("-3"));
        assert_eq!(text(&Value::Date(2026, 12, 4, 0, 0, 0, 0)).as_deref(), Some("2026-12-04"));
        assert_eq!(text(&Value::Date(2026, 12, 4, 9, 5, 1, 0)).as_deref(), Some("2026-12-04 09:05:01"));
        assert_eq!(text(&Value::Time(false, 1, 2, 3, 4, 0)).as_deref(), Some("26:03:04"));
    }
}

#[cfg(test)]
mod live {
    use crate::config::{ConnectionConfig, DbKind};
    use crate::db::Db;

    /// `PGBLUE_MYSQL_URL=mysql://root@127.0.0.1:3306/shop cargo test mysql_live -- --ignored`
    #[test]
    #[ignore]
    fn mysql_live() {
        let url = std::env::var("PGBLUE_MYSQL_URL").expect("PGBLUE_MYSQL_URL");
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let db = Db::connect(ConnectionConfig { url, kind: DbKind::Mysql, ..Default::default() }).await.unwrap();
            // Several statements: the last result set wins; NULL and dates render as text.
            let out = db
                .run("SELECT 1; SELECT id, notes, DATE(placed_at) AS d FROM orders ORDER BY id LIMIT 2")
                .await
                .unwrap();
            let rs = out.result.unwrap();
            assert_eq!(rs.columns, vec!["id", "notes", "d"]);
            assert_eq!(rs.rows.len(), 2);
            assert_eq!(rs.rows[0][1], None, "NULL notes");
            assert!(rs.rows[0][2].as_ref().unwrap().len() == 10, "date as YYYY-MM-DD");
            // Writes report affected rows (inside a rolled-back transaction).
            let out = db
                .run("START TRANSACTION; UPDATE orders SET notes = 'x' WHERE id <= 3; ROLLBACK")
                .await
                .unwrap();
            assert!(out.result.is_none());
            // Errors surface instead of hanging the connection, which stays usable.
            assert!(db.run("SELECT * FROM no_such_table").await.is_err());
            assert!(db.run("SELECT 1").await.is_ok());
            // Schema: FKs, PKs and the default database.
            let schema = db.load_schema().await.unwrap();
            assert_eq!(schema.default_schema, "shop");
            assert!(schema.foreign_keys.iter().any(|f| f.from_table == "orders" && f.to_table == "customers"));
            assert_eq!(
                schema.primary_keys.get(&("shop".into(), "order_items".into())).unwrap(),
                &vec!["order_id".to_string(), "product_id".to_string()]
            );
            let json = db.load_json_shapes(schema.json_columns()).await;
            let shape = json.get(&("shop".into(), "products".into(), "attributes".into())).unwrap();
            assert!(shape.keys.contains_key("dims"));
            // Cancel stops a long query from a second connection.
            let db = std::sync::Arc::new(db);
            let runner = {
                let db = db.clone();
                tokio::spawn(async move { db.run("SELECT SLEEP(20)").await })
            };
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            let started = std::time::Instant::now();
            db.cancel().await.unwrap();
            let _ = runner.await.unwrap();
            assert!(started.elapsed().as_secs() < 5, "cancel took {:?}", started.elapsed());
        });
    }
}
