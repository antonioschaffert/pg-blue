//! PostgreSQL driver (tokio-postgres).

use std::{collections::{BTreeMap, HashMap}, time::{Duration, Instant}};

use anyhow::{Context as _, Result};
use tokio_postgres::{AsyncMessage, CancelToken, Client, Config, SimpleQueryMessage};

use super::{ColumnInfo, ForeignKey, JsonColumn, QueryOutcome, RelKind, Relation, ResultSet, Schema, spawn};
use crate::config::ConnectionConfig;
use crate::json_shape::{JsonShape, SAMPLE_ROWS};

fn quote_ident(ident: &str) -> String {
    super::Dialect::Postgres.quote(ident)
}

fn tls() -> Result<postgres_native_tls::MakeTlsConnector> {
    // Matches libpq's sslmode=prefer/require: encrypt when the server offers
    // TLS, without verifying the certificate chain.
    let connector = native_tls::TlsConnector::builder()
        .danger_accept_invalid_certs(true)
        .danger_accept_invalid_hostnames(true)
        .build()?;
    Ok(postgres_native_tls::MakeTlsConnector::new(connector))
}

pub struct Postgres {
    /// Swapped for a fresh connection if the server drops this one
    /// (restart, idle timeout, network change).
    inner: tokio::sync::RwLock<(Client, CancelToken)>,
    config: Config,
    /// Server notices collected while a query runs (NOTICE, WARNING, RAISE ...).
    notices: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl Postgres {
    pub async fn connect(cfg: &ConnectionConfig) -> Result<Postgres> {
        let mut pg: Config = if !cfg.url.trim().is_empty() {
            cfg.url.trim().parse().context("invalid connection URL")?
        } else {
            let mut c = Config::new();
            c.host(if cfg.host.is_empty() { "localhost" } else { &cfg.host });
            c.port(cfg.port.parse().unwrap_or(5432));
            c.user(if cfg.user.is_empty() { "postgres" } else { &cfg.user });
            if !cfg.password.is_empty() {
                c.password(cfg.password.as_str());
            }
            if !cfg.database.is_empty() {
                c.dbname(&cfg.database);
            }
            c
        };
        pg.application_name("pg-blue");
        pg.connect_timeout(Duration::from_secs(10));
        if cfg.read_only {
            // The server rejects writes in every transaction of this session
            // (a user can still SET it off, but it can't happen by accident).
            pg.options("-c default_transaction_read_only=on");
        }
        pg.keepalives(true);
        let notices = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let pair = Self::open(&pg, notices.clone()).await?;
        Ok(Postgres { inner: tokio::sync::RwLock::new(pair), config: pg, notices })
    }

    async fn open(pg: &Config, notices: std::sync::Arc<std::sync::Mutex<Vec<String>>>) -> Result<(Client, CancelToken)> {
        let (client, mut connection) = pg.connect(tls()?).await?;
        // Drive the connection ourselves so server notices aren't dropped.
        spawn(async move {
            let mut stream = futures::stream::poll_fn(move |cx| connection.poll_message(cx));
            use futures::StreamExt as _;
            while let Some(msg) = stream.next().await {
                match msg {
                    Ok(AsyncMessage::Notice(n)) => {
                        let mut text = format!("{}: {}", n.severity(), n.message());
                        if let Some(d) = n.detail() {
                            text.push_str(&format!(" ({d})"));
                        }
                        if let Ok(mut v) = notices.lock() {
                            if v.len() < 500 {
                                v.push(text);
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(err) => {
                        eprintln!("connection closed: {err}");
                        break;
                    }
                }
            }
        });
        let cancel = client.cancel_token();
        Ok((client, cancel))
    }

    /// The live client, reconnecting first if the old one was closed.
    async fn client(&self) -> Result<tokio::sync::RwLockReadGuard<'_, (Client, CancelToken)>> {
        {
            let g = self.inner.read().await;
            if !g.0.is_closed() {
                return Ok(g);
            }
        }
        let mut w = self.inner.write().await;
        if w.0.is_closed() {
            *w = Self::open(&self.config, self.notices.clone())
                .await
                .context("the connection was lost and reconnecting failed")?;
        }
        drop(w);
        Ok(self.inner.read().await)
    }

    pub async fn cancel(&self) -> Result<()> {
        let token = self.inner.read().await.1.clone();
        token.cancel_query(tls()?).await?;
        Ok(())
    }

    /// Runs one or more statements with the simple query protocol so every
    /// type comes back as text and multiple statements are allowed.
    pub async fn run(&self, sql: &str) -> Result<QueryOutcome> {
        let started = Instant::now();
        if let Ok(mut v) = self.notices.lock() {
            v.clear();
        }
        let guard = self.client().await?;
        let messages = guard.0.simple_query(sql).await;
        let elapsed = started.elapsed();
        // Transaction state after the batch, in one round-trip: inside an open
        // transaction now() is frozen at BEGIN, so it differs from the
        // statement's own timestamp; in a failed one any query errors.
        let txn = match guard.0.simple_query("SELECT now() = statement_timestamp()").await {
            Ok(rows) => match rows.iter().find_map(|m| match m {
                SimpleQueryMessage::Row(r) => r.get(0).map(str::to_string),
                _ => None,
            }) {
                Some(v) if v == "f" => super::TxnState::Open,
                _ => super::TxnState::Idle,
            },
            Err(e) if e.code() == Some(&tokio_postgres::error::SqlState::IN_FAILED_SQL_TRANSACTION) => {
                super::TxnState::Failed
            }
            Err(_) => super::TxnState::Idle,
        };
        drop(guard);
        let messages = messages?;

        let mut result: Option<ResultSet> = None;
        let mut current: Option<ResultSet> = None;
        let mut summary = String::new();
        for msg in messages {
            match msg {
                SimpleQueryMessage::RowDescription(cols) => {
                    current = Some(ResultSet {
                        columns: cols.iter().map(|c| c.name().to_string()).collect(),
                        rows: Vec::new(),
                    });
                }
                SimpleQueryMessage::Row(row) => {
                    let set = current.get_or_insert_with(|| ResultSet {
                        columns: row.columns().iter().map(|c| c.name().to_string()).collect(),
                        rows: Vec::new(),
                    });
                    set.rows.push(
                        (0..row.len())
                            .map(|i| row.get(i).map(str::to_string))
                            .collect(),
                    );
                }
                SimpleQueryMessage::CommandComplete(n) => {
                    if let Some(set) = current.take() {
                        summary = format!("{} rows", set.rows.len());
                        result = Some(set);
                    } else {
                        summary = format!("{n} rows affected");
                    }
                }
                _ => {}
            }
        }
        if let Some(set) = current.take() {
            summary = format!("{} rows", set.rows.len());
            result = Some(set);
        }
        let notices = self.notices.lock().map(|mut v| std::mem::take(&mut *v)).unwrap_or_default();
        Ok(QueryOutcome { result, summary, elapsed, notices, txn })
    }

    pub async fn load_schema(&self) -> Result<Schema> {
        const RELATIONS: &str = "
            SELECT n.nspname, c.relname, c.relkind::text, GREATEST(c.reltuples, 0)::bigint
            FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
            WHERE c.relkind IN ('r','p','v','m','f')
              AND n.nspname NOT IN ('pg_catalog', 'information_schema')
              AND n.nspname NOT LIKE 'pg_toast%' AND n.nspname NOT LIKE 'pg_temp%'
              AND NOT c.relispartition
            ORDER BY 1, 2";
        const COLUMNS: &str = "
            SELECT n.nspname, c.relname, a.attname, format_type(a.atttypid, a.atttypmod),
                   a.atthasdef OR a.attidentity <> '' OR a.attgenerated <> '', a.attnotnull,
                   col_description(c.oid, a.attnum)
            FROM pg_attribute a
            JOIN pg_class c ON c.oid = a.attrelid
            JOIN pg_namespace n ON n.oid = c.relnamespace
            WHERE a.attnum > 0 AND NOT a.attisdropped
              AND c.relkind IN ('r','p','v','m','f')
              AND n.nspname NOT IN ('pg_catalog', 'information_schema')
              AND n.nspname NOT LIKE 'pg_toast%' AND n.nspname NOT LIKE 'pg_temp%'
            ORDER BY n.nspname, c.relname, a.attnum";

        const FOREIGN_KEYS: &str = "
            SELECT sn.nspname, s.relname,
                   array(SELECT a.attname::text FROM unnest(c.conkey) WITH ORDINALITY k(n, i)
                         JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.n ORDER BY k.i),
                   tn.nspname, t.relname,
                   array(SELECT a.attname::text FROM unnest(c.confkey) WITH ORDINALITY k(n, i)
                         JOIN pg_attribute a ON a.attrelid = c.confrelid AND a.attnum = k.n ORDER BY k.i)
            FROM pg_constraint c
            JOIN pg_class s ON s.oid = c.conrelid JOIN pg_namespace sn ON sn.oid = s.relnamespace
            JOIN pg_class t ON t.oid = c.confrelid JOIN pg_namespace tn ON tn.oid = t.relnamespace
            WHERE c.contype = 'f'
              AND sn.nspname NOT IN ('pg_catalog', 'information_schema')
            ORDER BY 1, 2, c.conname";

        const PRIMARY_KEYS: &str = "
            SELECT n.nspname, c.relname,
                   array(SELECT a.attname::text FROM unnest(i.indkey) WITH ORDINALITY k(n, o)
                         JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum = k.n ORDER BY k.o)
            FROM pg_index i
            JOIN pg_class c ON c.oid = i.indrelid JOIN pg_namespace n ON n.oid = c.relnamespace
            WHERE i.indisprimary AND n.nspname NOT IN ('pg_catalog', 'information_schema')";

        const ENUMS: &str = "
            SELECT format_type(t.oid, NULL), array_agg(e.enumlabel::text ORDER BY e.enumsortorder)
            FROM pg_type t JOIN pg_enum e ON e.enumtypid = t.oid
            GROUP BY t.oid";

        let guard = self.client().await?;
        let client = &guard.0;
        let (rels, cols, fks, pks, enums) = tokio::try_join!(
            client.query(RELATIONS, &[]),
            client.query(COLUMNS, &[]),
            client.query(FOREIGN_KEYS, &[]),
            client.query(PRIMARY_KEYS, &[]),
            client.query(ENUMS, &[])
        )?;

        let mut columns: BTreeMap<(String, String), Vec<ColumnInfo>> = BTreeMap::new();
        for row in cols {
            columns
                .entry((row.get(0), row.get(1)))
                .or_default()
                .push(ColumnInfo {
                    name: row.get(2),
                    data_type: row.get(3),
                    has_default: row.get(4),
                    not_null: row.get(5),
                    comment: row.get(6),
                });
        }

        let mut schema = Schema::default();
        schema.enums = enums.iter().map(|r| (r.get::<_, String>(0), r.get::<_, Vec<String>>(1))).collect();
        schema.foreign_keys = fks
            .iter()
            .map(|r| ForeignKey {
                from_schema: r.get(0),
                from_table: r.get(1),
                from_columns: r.get(2),
                to_schema: r.get(3),
                to_table: r.get(4),
                to_columns: r.get(5),
            })
            .collect();
        schema.primary_keys = pks.iter().map(|r| ((r.get(0), r.get(1)), r.get(2))).collect();
        for row in rels {
            let schema_name: String = row.get(0);
            let name: String = row.get(1);
            let kind: String = row.get(2);
            let kind = match kind.as_str() {
                "v" => RelKind::View,
                "m" => RelKind::MaterializedView,
                "f" => RelKind::Foreign,
                _ => RelKind::Table,
            };
            let cols = columns
                .remove(&(schema_name.clone(), name.clone()))
                .unwrap_or_default();
            schema
                .schemas
                .entry(schema_name.clone())
                .or_default()
                .push(Relation {
                    schema: schema_name,
                    name,
                    kind,
                    columns: cols,
                    estimated_rows: row.get(3),
                });
        }
        Ok(schema)
    }

    /// A `CREATE TABLE` / `CREATE VIEW` script for one relation, rebuilt from
    /// the catalogs: columns with types, defaults and NOT NULL, constraints,
    /// indexes, comments, and the view definition for views.
    pub async fn ddl(&self, schema: &str, name: &str) -> Result<String> {
        const SQL: &str = r#"
        WITH rel AS (
          SELECT c.oid, c.relkind, quote_ident(n.nspname) || '.' || quote_ident(c.relname) AS qname
          FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE n.nspname = $1 AND c.relname = $2
        )
        SELECT
          rel.relkind::text,
          rel.qname,
          CASE WHEN rel.relkind IN ('v', 'm') THEN pg_get_viewdef(rel.oid, true) END,
          (SELECT string_agg(
                    '  ' || quote_ident(a.attname) || ' ' || format_type(a.atttypid, a.atttypmod)
                    || CASE WHEN a.attidentity = 'a' THEN ' GENERATED ALWAYS AS IDENTITY'
                            WHEN a.attidentity = 'd' THEN ' GENERATED BY DEFAULT AS IDENTITY' ELSE '' END
                    || CASE WHEN a.attgenerated = 's' THEN ' GENERATED ALWAYS AS (' || pg_get_expr(d.adbin, d.adrelid) || ') STORED'
                            WHEN d.adbin IS NOT NULL THEN ' DEFAULT ' || pg_get_expr(d.adbin, d.adrelid) ELSE '' END
                    || CASE WHEN a.attnotnull THEN ' NOT NULL' ELSE '' END,
                    E',
' ORDER BY a.attnum)
           FROM pg_attribute a LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
           WHERE a.attrelid = rel.oid AND a.attnum > 0 AND NOT a.attisdropped),
          (SELECT string_agg('  CONSTRAINT ' || quote_ident(conname) || ' ' || pg_get_constraintdef(oid, true),
                             E',
' ORDER BY contype DESC, conname)
           FROM pg_constraint WHERE conrelid = rel.oid AND contype IN ('p', 'u', 'f', 'c', 'x')),
          (SELECT string_agg(pg_get_indexdef(i.indexrelid) || ';', E'
' ORDER BY ic.relname)
           FROM pg_index i JOIN pg_class ic ON ic.oid = i.indexrelid
           WHERE i.indrelid = rel.oid
             AND NOT EXISTS (SELECT 1 FROM pg_constraint k WHERE k.conindid = i.indexrelid)),
          obj_description(rel.oid, 'pg_class'),
          (SELECT string_agg('COMMENT ON COLUMN ' || rel.qname || '.' || quote_ident(a.attname)
                             || ' IS ' || quote_literal(col_description(rel.oid, a.attnum)) || ';', E'
' ORDER BY a.attnum)
           FROM pg_attribute a WHERE a.attrelid = rel.oid AND a.attnum > 0 AND col_description(rel.oid, a.attnum) IS NOT NULL),
          pg_size_pretty(pg_total_relation_size(rel.oid))
        FROM rel"#;
        let guard = self.client().await?;
        let row = guard
            .0
            .query_opt(SQL, &[&schema, &name])
            .await?
            .with_context(|| format!("{schema}.{name} not found"))?;
        let kind: String = row.get(0);
        let qname: String = row.get(1);
        let viewdef: Option<String> = row.get(2);
        let cols: Option<String> = row.get(3);
        let cons: Option<String> = row.get(4);
        let idx: Option<String> = row.get(5);
        let comment: Option<String> = row.get(6);
        let col_comments: Option<String> = row.get(7);
        let size: Option<String> = row.get(8);
        let mut out = format!("-- {qname}{}\n", size.map(|s| format!("  ({s} on disk)")).unwrap_or_default());
        match (kind.as_str(), viewdef) {
            ("v", Some(def)) => out.push_str(&format!("CREATE OR REPLACE VIEW {qname} AS\n{}\n", def.trim_end())),
            ("m", Some(def)) => out.push_str(&format!("CREATE MATERIALIZED VIEW {qname} AS\n{}\n", def.trim_end())),
            _ => {
                let body = [cols, cons].into_iter().flatten().collect::<Vec<_>>().join(",\n");
                out.push_str(&format!("CREATE TABLE {qname} (\n{body}\n);\n"));
            }
        }
        if let Some(idx) = idx {
            out.push_str(&format!("\n{idx}\n"));
        }
        if let Some(c) = comment {
            out.push_str(&format!("\nCOMMENT ON TABLE {qname} IS '{}';\n", c.replace('\'', "''")));
        }
        if let Some(c) = col_comments {
            out.push_str(&format!("{}{c}\n", if out.ends_with(";\n") && !out.contains("COMMENT ON TABLE") { "\n" } else { "" }));
        }
        Ok(out)
    }

    /// Samples up to `SAMPLE_ROWS` non-null values of each column. The inner
    /// LIMIT bounds the scan on sparse columns; unreadable tables are skipped.
    pub async fn load_json_shapes(&self, columns: Vec<JsonColumn>) -> HashMap<JsonColumn, JsonShape> {
        const MAX_COLUMNS: usize = 200;
        let mut out = HashMap::new();
        for (schema, rel, col) in columns.into_iter().take(MAX_COLUMNS) {
            let c = quote_ident(&col);
            let sql = format!(
                "SELECT v::text FROM (SELECT {c} AS v FROM {}.{} LIMIT {}) s WHERE v IS NOT NULL LIMIT {SAMPLE_ROWS}",
                quote_ident(&schema),
                quote_ident(&rel),
                SAMPLE_ROWS * 5,
            );
            let Ok(guard) = self.client().await else { break };
            let Ok(rows) = guard.0.query(sql.as_str(), &[]).await else {
                continue;
            };
            let mut shape = JsonShape::default();
            for row in rows {
                let text: String = row.get(0);
                if let Ok(v) = serde_json::from_str(&text) {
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
mod live {
    use crate::config::ConnectionConfig;
    use crate::db::Db;

    /// `PGBLUE_LIVE_PG=postgres://you@localhost:5432/shop cargo test pg_reconnect -- --ignored`
    #[test]
    #[ignore]
    fn pg_reconnect() {
        let url = std::env::var("PGBLUE_LIVE_PG").expect("PGBLUE_LIVE_PG");
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let db = Db::connect(ConnectionConfig { url, ..Default::default() }).await.unwrap();
            // Kill our own backend from the server side, like a restart or idle timeout.
            let _ = db.run("SELECT pg_terminate_backend(pg_backend_pid())").await;
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let out = db.run("SELECT 42 AS answer").await.expect("reconnects after the backend is killed");
            assert_eq!(out.result.unwrap().rows[0][0].as_deref(), Some("42"));
        });
    }
}

#[cfg(test)]
mod live_features {
    use crate::config::ConnectionConfig;
    use crate::db::{Db, TxnState};

    /// Notices, transaction state, read-only mode, enums, comments and DDL:
    /// `PGBLUE_LIVE_PG=postgres://you@localhost:5432/shop cargo test pg_features_live -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn pg_features_live() {
        let url = std::env::var("PGBLUE_LIVE_PG").expect("PGBLUE_LIVE_PG");
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let db = Db::connect(ConnectionConfig { url: url.clone(), ..Default::default() }).await.unwrap();
            // Notices from RAISE come back with the result.
            let out = db.run("SELECT refresh_order_stats()").await.unwrap();
            println!("notices: {:?}", out.notices);
            assert!(out.notices.iter().any(|n| n.starts_with("NOTICE: orders in the last day")));
            assert_eq!(out.txn, TxnState::Idle);
            // Transaction tracking: open, failed, closed.
            assert_eq!(db.run("BEGIN").await.unwrap().txn, TxnState::Open);
            assert_eq!(db.run("SELECT 1").await.unwrap().txn, TxnState::Open);
            assert!(db.run("SELECT * FROM nope").await.is_err());
            assert_eq!(db.run("ROLLBACK").await.unwrap().txn, TxnState::Idle);
            // Schema: enums and comments.
            let schema = db.load_schema().await.unwrap();
            assert_eq!(schema.enums.get("fulfillment").unwrap()[0], "awaiting_stock");
            let orders = schema.find(None, "orders").unwrap();
            let c = orders.columns.iter().find(|c| c.name == "customer_id").unwrap();
            assert_eq!(c.comment.as_deref(), Some("Customer who placed the order"));
            // DDL.
            let ddl = db.ddl("public", "orders").await.unwrap().unwrap();
            println!("{ddl}");
            assert!(ddl.contains("CREATE TABLE public.orders ("));
            assert!(ddl.contains("FOREIGN KEY (customer_id) REFERENCES customers(id)"));
            assert!(ddl.contains("COMMENT ON COLUMN public.orders.customer_id"));
            let view = db.ddl("public", "recent_orders").await.unwrap().unwrap();
            assert!(view.contains("CREATE OR REPLACE VIEW public.recent_orders AS"));
            // Read-only: the server refuses writes.
            let ro = Db::connect(ConnectionConfig { url, read_only: true, ..Default::default() }).await.unwrap();
            let Err(err) = ro.run("UPDATE orders SET notes = 'x' WHERE id = 1").await else {
                panic!("read-only connection accepted a write");
            };
            let msg = crate::table_tab::format_error(&err);
            println!("read-only: {msg}");
            assert!(msg.contains("read-only transaction"));
            assert!(ro.run("SELECT count(*) FROM orders").await.is_ok());
        });
    }
}
