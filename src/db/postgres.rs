//! PostgreSQL driver (tokio-postgres).

use std::{collections::{BTreeMap, HashMap}, time::{Duration, Instant}};

use anyhow::{Context as _, Result};
use tokio_postgres::{CancelToken, Client, Config, SimpleQueryMessage};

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
        pg.keepalives(true);
        let pair = Self::open(&pg).await?;
        Ok(Postgres { inner: tokio::sync::RwLock::new(pair), config: pg })
    }

    async fn open(pg: &Config) -> Result<(Client, CancelToken)> {
        let (client, connection) = pg.connect(tls()?).await?;
        spawn(async move {
            if let Err(err) = connection.await {
                eprintln!("connection closed: {err}");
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
            *w = Self::open(&self.config).await.context("the connection was lost and reconnecting failed")?;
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
        let messages = self.client().await?.0.simple_query(sql).await?;
        let elapsed = started.elapsed();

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
        Ok(QueryOutcome {
            result,
            summary,
            elapsed,
        })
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
                   a.atthasdef OR a.attidentity <> '' OR a.attgenerated <> '', a.attnotnull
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

        let guard = self.client().await?;
        let client = &guard.0;
        let (rels, cols, fks, pks) = tokio::try_join!(
            client.query(RELATIONS, &[]),
            client.query(COLUMNS, &[]),
            client.query(FOREIGN_KEYS, &[]),
            client.query(PRIMARY_KEYS, &[])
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
                });
        }

        let mut schema = Schema::default();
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
