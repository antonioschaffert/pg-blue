//! Postgres access. All network work runs on a dedicated tokio runtime; the UI
//! awaits the returned `JoinHandle`s from GPUI's own executor.

use std::{
    collections::BTreeMap,
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use tokio::runtime::Runtime;
use tokio_postgres::{CancelToken, Client, Config, SimpleQueryMessage};

use crate::config::ConnectionConfig;

static RUNTIME: LazyLock<Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("pg-blue-io")
        .build()
        .expect("failed to start tokio runtime")
});

pub fn spawn<F>(fut: F) -> tokio::task::JoinHandle<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    RUNTIME.spawn(fut)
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

pub struct Db {
    client: Client,
    cancel: CancelToken,
    pub label: String,
}

/// A query result with every value rendered as Postgres' text representation.
#[derive(Default, Clone)]
pub struct ResultSet {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
}

pub struct QueryOutcome {
    /// The last statement that returned rows, if any.
    pub result: Option<ResultSet>,
    /// Command tag style summary, e.g. "UPDATE 3".
    pub summary: String,
    pub elapsed: Duration,
}

#[derive(Default, Clone)]
pub struct Schema {
    /// schema name -> relations, sorted.
    pub schemas: BTreeMap<String, Vec<Relation>>,
}

#[derive(Clone)]
pub struct Relation {
    pub schema: String,
    pub name: String,
    pub kind: RelKind,
    pub columns: Vec<ColumnInfo>,
    pub estimated_rows: i64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RelKind {
    Table,
    View,
    MaterializedView,
    Foreign,
}

#[derive(Clone)]
pub struct ColumnInfo {
    pub name: String,
    pub data_type: String,
}

impl Schema {
    pub fn relations(&self) -> impl Iterator<Item = &Relation> {
        self.schemas.values().flatten()
    }

    pub fn find(&self, schema: Option<&str>, name: &str) -> Option<&Relation> {
        let name_lc = name.to_lowercase();
        let matches = |r: &&Relation| r.name.to_lowercase() == name_lc;
        match schema {
            Some(s) => {
                let s_lc = s.to_lowercase();
                self.relations()
                    .filter(|r| r.schema.to_lowercase() == s_lc)
                    .find(matches)
            }
            None => self
                .relations()
                .filter(|r| r.schema == "public")
                .find(matches)
                .or_else(|| self.relations().find(matches)),
        }
    }
}

pub fn quote_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

impl Db {
    pub async fn connect(cfg: ConnectionConfig) -> Result<Db> {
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
        let (client, connection) = pg.connect(tls()?).await?;
        spawn(async move {
            if let Err(err) = connection.await {
                eprintln!("connection closed: {err}");
            }
        });
        let cancel = client.cancel_token();
        Ok(Db {
            client,
            cancel,
            label: cfg.display_name(),
        })
    }

    pub async fn cancel(&self) -> Result<()> {
        self.cancel.cancel_query(tls()?).await?;
        Ok(())
    }

    /// Runs one or more statements with the simple query protocol so every
    /// type comes back as text and multiple statements are allowed.
    pub async fn run(&self, sql: &str) -> Result<QueryOutcome> {
        let started = Instant::now();
        let messages = self.client.simple_query(sql).await?;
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
            SELECT n.nspname, c.relname, a.attname, format_type(a.atttypid, a.atttypmod)
            FROM pg_attribute a
            JOIN pg_class c ON c.oid = a.attrelid
            JOIN pg_namespace n ON n.oid = c.relnamespace
            WHERE a.attnum > 0 AND NOT a.attisdropped
              AND c.relkind IN ('r','p','v','m','f')
              AND n.nspname NOT IN ('pg_catalog', 'information_schema')
              AND n.nspname NOT LIKE 'pg_toast%' AND n.nspname NOT LIKE 'pg_temp%'
            ORDER BY n.nspname, c.relname, a.attnum";

        let (rels, cols) = tokio::try_join!(
            self.client.query(RELATIONS, &[]),
            self.client.query(COLUMNS, &[])
        )?;

        let mut columns: BTreeMap<(String, String), Vec<ColumnInfo>> = BTreeMap::new();
        for row in cols {
            columns
                .entry((row.get(0), row.get(1)))
                .or_default()
                .push(ColumnInfo {
                    name: row.get(2),
                    data_type: row.get(3),
                });
        }

        let mut schema = Schema::default();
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
}

pub type SharedDb = Arc<Db>;
