//! Microsoft SQL Server / Azure SQL driver (tiberius, TDS over TCP).
//!
//! One connection runs queries. SQL Server cancels with an in-band
//! "attention" packet on that same connection, so Cancel signals the running
//! query's task, which drops its result stream and sends the attention.

use std::{
    collections::{BTreeMap, HashMap},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail};
use futures::TryStreamExt as _;
use tiberius::{AuthMethod, Client, ColumnData, Config, EncryptionLevel, QueryItem, Row};
use tokio::{net::TcpStream, sync::{Mutex, Notify}};
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt as _};

use super::{ColumnInfo, Dialect, ForeignKey, JsonColumn, QueryOutcome, RelKind, Relation, ResultSet, Schema};
use crate::config::ConnectionConfig;
use crate::json_shape::{JsonShape, SAMPLE_ROWS};

type Conn = Client<Compat<TcpStream>>;

pub struct Mssql {
    conn: Mutex<Conn>,
    cancel: Notify,
    database: String,
}

fn q(ident: &str) -> String {
    Dialect::Mssql.quote(ident)
}

/// `mssql://user:password@host:1433/database?trust_cert=true&encrypt=false`
/// or `sqlserver://...`. Also accepts ADO.NET strings
/// (`Server=tcp:host,1433;User Id=...;Password=...`).
fn config_for(cfg: &ConnectionConfig) -> Result<Config> {
    let url = cfg.url.trim();
    if !url.is_empty() && !url.contains("://") {
        return Config::from_ado_string(url).context("invalid SQL Server connection string");
    }
    let mut c = Config::new();
    let (mut host, mut port, mut user, mut pass, mut db) =
        (cfg.host.clone(), cfg.port.clone(), cfg.user.clone(), cfg.password.clone(), cfg.database.clone());
    let mut trust = true;
    let mut encrypt: Option<bool> = None;
    if !url.is_empty() {
        let u = reqwest::Url::parse(url).context("invalid SQL Server URL (mssql://user:password@host:1433/db)")?;
        host = u.host_str().unwrap_or("localhost").to_string();
        port = u.port().map(|p| p.to_string()).unwrap_or_default();
        user = percent_decode(u.username());
        pass = u.password().map(percent_decode).unwrap_or_default();
        db = u.path().trim_start_matches('/').to_string();
        for (k, v) in u.query_pairs() {
            let on = matches!(v.to_lowercase().as_str(), "true" | "yes" | "1");
            match k.to_lowercase().as_str() {
                "trust_cert" | "trustservercertificate" => trust = on,
                "encrypt" => encrypt = Some(on),
                "database" => db = v.to_string(),
                _ => {}
            }
        }
    }
    // `host\INSTANCE` names a named instance.
    let (host, instance) = match host.split_once('\\') {
        Some((h, i)) => (h.to_string(), Some(i.to_string())),
        None => (host, None),
    };
    c.host(if host.is_empty() { "localhost" } else { &host });
    c.port(port.parse().unwrap_or(1433));
    if let Some(i) = instance {
        c.instance_name(i);
    }
    if !db.is_empty() {
        c.database(db);
    }
    c.authentication(AuthMethod::sql_server(if user.is_empty() { "sa" } else { &user }, pass));
    c.application_name("pg-blue");
    if trust {
        c.trust_cert();
    }
    c.encryption(match encrypt {
        Some(false) => EncryptionLevel::NotSupported,
        Some(true) => EncryptionLevel::Required,
        // Local servers often have no usable cert; remote ones need TLS.
        // Local dev servers: no TLS (their self-signed certs often fail the
        // handshake). Anything remote defaults to required encryption.
        None if matches!(host.as_str(), "" | "localhost" | "127.0.0.1") => EncryptionLevel::NotSupported,
        None => EncryptionLevel::Required,
    });
    Ok(c)
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() + 0 && i + 2 <= b.len() - 1 {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A SQL Server value as display text; `None` for NULL.
fn text<'a>(v: &'a ColumnData<'static>) -> Option<String> {
    use chrono::{NaiveDate, NaiveDateTime, NaiveTime};
    use tiberius::FromSql;
    match v {
        ColumnData::U8(x) => x.map(|v| v.to_string()),
        ColumnData::I16(x) => x.map(|v| v.to_string()),
        ColumnData::I32(x) => x.map(|v| v.to_string()),
        ColumnData::I64(x) => x.map(|v| v.to_string()),
        ColumnData::F32(x) => x.map(|v| v.to_string()),
        ColumnData::F64(x) => x.map(|v| v.to_string()),
        ColumnData::Bit(x) => x.map(|v| if v { "1".into() } else { "0".into() }),
        ColumnData::String(x) => x.as_ref().map(|s| s.to_string()),
        ColumnData::Guid(x) => x.map(|g| g.to_string().to_uppercase()),
        ColumnData::Binary(x) => x.as_ref().map(|b| {
            let mut s = String::from("0x");
            for byte in b.iter().take(64) {
                s.push_str(&format!("{byte:02X}"));
            }
            if b.len() > 64 {
                s.push('…');
            }
            s
        }),
        ColumnData::Numeric(x) => x.map(|n| n.to_string()),
        ColumnData::Xml(x) => x.as_ref().map(|x| x.to_string()),
        ColumnData::DateTime(_) | ColumnData::SmallDateTime(_) | ColumnData::DateTime2(_) => {
            NaiveDateTime::from_sql(v).ok().flatten().map(|d| {
                let s = d.format("%Y-%m-%d %H:%M:%S%.f").to_string();
                s.trim_end_matches(".000").to_string()
            })
        }
        ColumnData::Date(_) => NaiveDate::from_sql(v).ok().flatten().map(|d| d.to_string()),
        ColumnData::Time(_) => NaiveTime::from_sql(v).ok().flatten().map(|t| t.to_string()),
        ColumnData::DateTimeOffset(_) => chrono::DateTime::<chrono::FixedOffset>::from_sql(v)
            .ok()
            .flatten()
            .map(|d| d.format("%Y-%m-%d %H:%M:%S%.f %:z").to_string()),
        #[allow(unreachable_patterns)]
        _ => Some(format!("{v:?}")),
    }
}

fn cell(row: &Row, i: usize) -> Option<String> {
    row.cells().nth(i).and_then(|(_, v)| text(v))
}

fn cell_string(row: &Row, i: usize) -> String {
    cell(row, i).unwrap_or_default()
}

fn server_error(err: tiberius::error::Error) -> anyhow::Error {
    match &err {
        tiberius::error::Error::Server(e) => {
            anyhow::anyhow!("SQL Server error {} (line {}): {}", e.code(), e.line(), e.message())
        }
        _ => anyhow::Error::new(err),
    }
}

impl Mssql {
    pub async fn connect(cfg: &ConnectionConfig) -> Result<Mssql> {
        let config = config_for(cfg)?;
        let addr = config.get_addr();
        let tcp = tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(&addr))
            .await
            .with_context(|| format!("timed out connecting to {addr}"))?
            .with_context(|| format!("could not connect to {addr}"))?;
        tcp.set_nodelay(true)?;
        let mut conn = tokio::time::timeout(Duration::from_secs(15), Client::connect(config, tcp.compat_write()))
            .await
            .context("timed out logging in to SQL Server")?
            .map_err(server_error)?;
        let database = conn
            .simple_query("SELECT DB_NAME()")
            .await
            .map_err(server_error)?
            .into_row()
            .await
            .map_err(server_error)?
            .and_then(|r| cell(&r, 0))
            .unwrap_or_else(|| "master".into());
        Ok(Mssql { conn: Mutex::new(conn), cancel: Notify::new(), database })
    }

    /// The connected database; its `dbo` schema is the default one.
    pub fn database(&self) -> &str {
        &self.database
    }

    pub async fn cancel(&self) -> Result<()> {
        self.cancel.notify_waiters();
        Ok(())
    }

    /// Runs a batch (may hold several statements, or `GO`-free T-SQL).
    /// The last result set with columns is returned.
    pub async fn run(&self, sql: &str) -> Result<QueryOutcome> {
        let started = Instant::now();
        let mut conn = self.conn.lock().await;
        let cancelled = self.cancel.notified();
        tokio::pin!(cancelled);
        let outcome = {
            let work = async {
                let mut stream = conn.simple_query(sql).await.map_err(server_error)?;
                let mut sets: Vec<ResultSet> = Vec::new();
                while let Some(item) = stream.try_next().await.map_err(server_error)? {
                    match item {
                        QueryItem::Metadata(meta) => sets.push(ResultSet {
                            columns: meta.columns().iter().map(|c| c.name().to_string()).collect(),
                            rows: Vec::new(),
                        }),
                        QueryItem::Row(row) => {
                            if let Some(set) = sets.last_mut() {
                                set.rows.push(row.cells().map(|(_, v)| text(v)).collect());
                            }
                        }
                    }
                }
                Ok::<_, anyhow::Error>(sets)
            };
            tokio::select! {
                r = work => Some(r),
                _ = &mut cancelled => None,
            }
        };
        let sets = match outcome {
            Some(r) => r?,
            None => {
                // The stream was dropped mid-query; tell the server to stop.
                let _ = conn.cancel_query().await;
                bail!("query cancelled");
            }
        };
        let last = sets.into_iter().filter(|s| !s.columns.is_empty()).last();
        let summary = match &last {
            Some(s) => format!("{} rows", s.rows.len()),
            None => "done".into(),
        };
        Ok(QueryOutcome { result: last, summary, elapsed: started.elapsed(), notices: Vec::new(), txn: Default::default() })
    }

    async fn rows(&self, sql: &str) -> Result<Vec<Row>> {
        let mut conn = self.conn.lock().await;
        let rows = conn
            .simple_query(sql)
            .await
            .map_err(server_error)?
            .into_first_result()
            .await
            .map_err(server_error)?;
        Ok(rows)
    }

    pub async fn load_schema(&self) -> Result<Schema> {
        let relations = self
            .rows(
                "SELECT s.name, o.name, o.type,
                        CAST(COALESCE((SELECT SUM(p.rows) FROM sys.partitions p
                                       WHERE p.object_id = o.object_id AND p.index_id IN (0, 1)), 0) AS bigint)
                 FROM sys.objects o JOIN sys.schemas s ON s.schema_id = o.schema_id
                 WHERE o.type IN ('U', 'V') AND o.is_ms_shipped = 0
                 ORDER BY s.name, o.name",
            )
            .await?;
        let columns = self
            .rows(
                "SELECT s.name, o.name, c.name,
                        t.name + CASE
                          WHEN t.name IN ('varchar', 'char', 'varbinary', 'binary')
                            THEN '(' + CASE WHEN c.max_length = -1 THEN 'max' ELSE CAST(c.max_length AS varchar(10)) END + ')'
                          WHEN t.name IN ('nvarchar', 'nchar')
                            THEN '(' + CASE WHEN c.max_length = -1 THEN 'max' ELSE CAST(c.max_length / 2 AS varchar(10)) END + ')'
                          WHEN t.name IN ('decimal', 'numeric')
                            THEN '(' + CAST(c.precision AS varchar(5)) + ',' + CAST(c.scale AS varchar(5)) + ')'
                          ELSE '' END,
                        CAST(CASE WHEN c.default_object_id <> 0 OR c.is_identity = 1 OR c.is_computed = 1
                                       OR t.name IN ('timestamp', 'rowversion') THEN 1 ELSE 0 END AS bit),
                        CAST(CASE WHEN c.is_nullable = 0 THEN 1 ELSE 0 END AS bit)
                 FROM sys.columns c
                 JOIN sys.objects o ON o.object_id = c.object_id
                 JOIN sys.schemas s ON s.schema_id = o.schema_id
                 JOIN sys.types t ON t.user_type_id = c.user_type_id
                 WHERE o.type IN ('U', 'V') AND o.is_ms_shipped = 0
                 ORDER BY s.name, o.name, c.column_id",
            )
            .await?;
        let fks = self
            .rows(
                "SELECT fs.name, ft.name, fk.name, fc.name, ts.name, tt.name, tc.name
                 FROM sys.foreign_key_columns k
                 JOIN sys.foreign_keys fk ON fk.object_id = k.constraint_object_id
                 JOIN sys.tables ft ON ft.object_id = k.parent_object_id
                 JOIN sys.schemas fs ON fs.schema_id = ft.schema_id
                 JOIN sys.columns fc ON fc.object_id = k.parent_object_id AND fc.column_id = k.parent_column_id
                 JOIN sys.tables tt ON tt.object_id = k.referenced_object_id
                 JOIN sys.schemas ts ON ts.schema_id = tt.schema_id
                 JOIN sys.columns tc ON tc.object_id = k.referenced_object_id AND tc.column_id = k.referenced_column_id
                 ORDER BY fs.name, ft.name, fk.name, k.constraint_column_id",
            )
            .await?;
        let pks = self
            .rows(
                "SELECT s.name, t.name, c.name
                 FROM sys.indexes i
                 JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id
                 JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id
                 JOIN sys.tables t ON t.object_id = i.object_id
                 JOIN sys.schemas s ON s.schema_id = t.schema_id
                 WHERE i.is_primary_key = 1
                 ORDER BY s.name, t.name, ic.key_ordinal",
            )
            .await?;

        let mut cols: BTreeMap<(String, String), Vec<ColumnInfo>> = BTreeMap::new();
        for r in &columns {
            cols.entry((cell_string(r, 0), cell_string(r, 1))).or_default().push(ColumnInfo {
                name: cell_string(r, 2),
                data_type: cell_string(r, 3),
                has_default: cell_string(r, 4) == "1",
                not_null: cell_string(r, 5) == "1",
                comment: None,
            });
        }
        let mut schema = Schema::default();
        for r in &relations {
            let (s, n) = (cell_string(r, 0), cell_string(r, 1));
            let kind = if cell_string(r, 2).trim() == "V" { RelKind::View } else { RelKind::Table };
            let columns = cols.remove(&(s.clone(), n.clone())).unwrap_or_default();
            schema.schemas.entry(s.clone()).or_default().push(Relation {
                schema: s,
                name: n,
                kind,
                columns,
                estimated_rows: cell_string(r, 3).parse().unwrap_or(0),
            });
        }
        let mut fk_map: BTreeMap<(String, String, String), ForeignKey> = BTreeMap::new();
        for r in &fks {
            let fk = fk_map.entry((cell_string(r, 0), cell_string(r, 1), cell_string(r, 2))).or_insert_with(|| {
                ForeignKey {
                    from_schema: cell_string(r, 0),
                    from_table: cell_string(r, 1),
                    from_columns: Vec::new(),
                    to_schema: cell_string(r, 4),
                    to_table: cell_string(r, 5),
                    to_columns: Vec::new(),
                }
            });
            fk.from_columns.push(cell_string(r, 3));
            fk.to_columns.push(cell_string(r, 6));
        }
        schema.foreign_keys = fk_map.into_values().collect();
        for r in &pks {
            schema.primary_keys.entry((cell_string(r, 0), cell_string(r, 1))).or_default().push(cell_string(r, 2));
        }
        Ok(schema)
    }

    /// Samples JSON stored in `nvarchar` columns flagged by an `ISJSON` check
    /// constraint, or named like JSON (`*_json`, `attributes`, `metadata`).
    pub async fn load_json_shapes(&self, columns: Vec<JsonColumn>) -> HashMap<JsonColumn, JsonShape> {
        let mut out = HashMap::new();
        for (schema, rel, col) in columns.into_iter().take(200) {
            let sql = format!(
                "SELECT TOP ({SAMPLE_ROWS}) {c} FROM (SELECT TOP ({}) {c} FROM {}.{}) s WHERE ISJSON({c}) = 1",
                SAMPLE_ROWS * 5,
                q(&schema),
                q(&rel),
                c = q(&col),
            );
            let Ok(rows) = self.rows(&sql).await else { continue };
            let mut shape = JsonShape::default();
            for r in &rows {
                if let Some(Ok(v)) = cell(r, 0).map(|t| serde_json::from_str(&t)) {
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
    fn url_config() {
        let cfg = ConnectionConfig {
            url: "mssql://app:p%40ss@db.example.com:14330/shop?trust_cert=true".into(),
            ..Default::default()
        };
        let c = config_for(&cfg).unwrap();
        assert_eq!(c.get_addr(), "db.example.com:14330");
    }

    #[test]
    fn percent_decoding() {
        assert_eq!(percent_decode("p%40ss%21"), "p@ss!");
        assert_eq!(percent_decode("plain"), "plain");
    }
}

#[cfg(test)]
mod live {
    use crate::config::{ConnectionConfig, DbKind};
    use crate::db::Db;

    /// `PGBLUE_MSSQL_URL='mssql://sa:...@127.0.0.1:1433/shop' cargo test mssql_live -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn mssql_live() {
        let url = std::env::var("PGBLUE_MSSQL_URL").expect("PGBLUE_MSSQL_URL");
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let db = Db::connect(ConnectionConfig { url, kind: DbKind::Mssql, ..Default::default() }).await.unwrap();
            let out = db
                .run("SELECT 1 AS one; SELECT TOP (2) id, notes, CAST(placed_at AS date) AS d, total FROM dbo.orders ORDER BY id")
                .await
                .unwrap();
            let rs = out.result.unwrap();
            assert_eq!(rs.columns, vec!["id", "notes", "d", "total"]);
            assert_eq!(rs.rows[0][1], None, "NULL notes");
            assert_eq!(rs.rows[0][2].as_ref().unwrap().len(), 10, "date as YYYY-MM-DD");
            println!("first row: {:?}", rs.rows[0]);
            let out = db
                .run("BEGIN TRAN; UPDATE dbo.orders SET notes = 'x' WHERE id <= 3; ROLLBACK")
                .await
                .unwrap();
            assert!(out.result.is_none());
            assert!(db.run("SELECT * FROM no_such_table").await.is_err());
            assert!(db.run("SELECT 1").await.is_ok(), "connection usable after an error");
            let schema = db.load_schema().await.unwrap();
            assert_eq!(schema.default_schema, "dbo");
            assert!(schema.foreign_keys.iter().any(|f| f.from_table == "orders" && f.to_table == "customers"));
            assert_eq!(
                schema.primary_keys.get(&("dbo".into(), "order_items".into())).unwrap(),
                &vec!["order_id".to_string(), "product_id".to_string()]
            );
            let shapes = db.load_json_shapes(schema.json_columns()).await;
            assert!(shapes.values().any(|s| s.keys.contains_key("dims")), "json shapes: {}", shapes.len());
            // Cancel a long WAITFOR from another task.
            let db = std::sync::Arc::new(db);
            let runner = {
                let db = db.clone();
                tokio::spawn(async move { db.run("WAITFOR DELAY '00:00:20'; SELECT 1").await })
            };
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            let started = std::time::Instant::now();
            db.cancel().await.unwrap();
            assert!(runner.await.unwrap().is_err());
            assert!(started.elapsed().as_secs() < 5, "cancel took {:?}", started.elapsed());
            assert!(db.run("SELECT 1").await.is_ok(), "connection usable after cancel");
        });
    }
}
