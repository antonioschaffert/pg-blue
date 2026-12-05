//! Database access behind one `Db` type with a driver per database kind.
//! All network work runs on a dedicated tokio runtime; the UI awaits the
//! returned `JoinHandle`s from GPUI's own executor.
//!
//! Adding a database: implement connect/run/cancel/load_schema in a new
//! module, add a `Driver` variant and a `Dialect`, and wire it into the
//! `match`es below. Everything above this layer works on `Schema`,
//! `ResultSet` and `Dialect` only.

mod mssql;
mod mysql;
mod postgres;
pub mod salesforce;

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
    time::Duration,
};

use anyhow::Result;
use tokio::runtime::Runtime;

use crate::config::{ConnectionConfig, DbKind};
use crate::json_shape::JsonShape;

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

enum Driver {
    Postgres(postgres::Postgres),
    Mysql(mysql::Mysql),
    Mssql(mssql::Mssql),
    Salesforce(salesforce::Salesforce),
}

pub struct Db {
    driver: Driver,
    pub label: String,
    /// The connection's badge setting (see `ConnectionConfig::env`).
    pub env: String,
    pub dialect: Dialect,
    /// Writes are refused (see `ConnectionConfig::read_only`).
    pub read_only: bool,
}

/// SQL flavour differences the UI needs: quoting, paging, default schema.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Dialect {
    Postgres,
    Mysql,
    /// Microsoft SQL Server (T-SQL).
    Mssql,
    /// Salesforce SOQL: read-only, no quoting, no joins or writes.
    Soql,
}

impl Dialect {
    /// Quotes an identifier: `"name"` for Postgres, `` `name` `` for MySQL.
    pub fn quote(self, ident: &str) -> String {
        match self {
            Dialect::Postgres => format!("\"{}\"", ident.replace('"', "\"\"")),
            Dialect::Mysql => format!("`{}`", ident.replace('`', "``")),
            Dialect::Mssql => format!("[{}]", ident.replace(']', "]]")),
            // SOQL has no quoted identifiers; API names are always plain.
            Dialect::Soql => ident.to_string(),
        }
    }

    /// Identifiers that can appear unquoted.
    pub fn is_plain(self, ident: &str) -> bool {
        if self == Dialect::Soql {
            return true;
        }
        !ident.is_empty()
            && !ident.starts_with(|c: char| c.is_ascii_digit())
            && ident.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    }

    /// Quotes only when needed.
    pub fn ident(self, ident: &str) -> String {
        if self.is_plain(ident) { ident.to_string() } else { self.quote(ident) }
    }

    /// Paging clause appended to a SELECT.
    pub fn limit_offset(self, limit: usize, offset: usize) -> String {
        if self == Dialect::Soql && offset == 0 {
            return format!(" LIMIT {limit}");
        }
        if self == Dialect::Mssql {
            // OFFSET/FETCH needs an ORDER BY; callers add one (see `needs_order_for_paging`).
            return format!(" OFFSET {offset} ROWS FETCH NEXT {limit} ROWS ONLY");
        }
        format!(" LIMIT {limit} OFFSET {offset}")
    }

    /// T-SQL paging (`OFFSET ... FETCH`) only works after an ORDER BY.
    pub fn needs_order_for_paging(self) -> bool {
        self == Dialect::Mssql
    }

    /// Whether writes (INSERT/UPDATE/DELETE) are possible at all. Salesforce
    /// connections are read-only, permanently.
    pub fn allows_writes(self) -> bool {
        self != Dialect::Soql
    }

    /// Postgres JSON operators (`->`, `->>`) and jsonb functions.
    pub fn has_jsonb(self) -> bool {
        self == Dialect::Postgres
    }

    /// `INSERT ... RETURNING` / `UPDATE ... RETURNING`.
    pub fn has_returning(self) -> bool {
        self == Dialect::Postgres
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TxnState {
    #[default]
    Idle,
    Open,
    Failed,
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
    /// Server messages raised while running (Postgres NOTICE/WARNING/INFO, RAISE).
    pub notices: Vec<String>,
    /// Postgres: the session is inside a transaction (BEGIN without COMMIT yet),
    /// or a failed one that needs ROLLBACK.
    pub txn: TxnState,
    /// Command tag style summary, e.g. "UPDATE 3".
    pub summary: String,
    pub elapsed: Duration,
}

#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct Schema {
    /// schema name -> relations, sorted.
    pub schemas: BTreeMap<String, Vec<Relation>>,
    /// Sampled structure of json/jsonb columns, keyed by (schema, relation, column).
    /// Filled in after the schema itself loads (not cached on disk).
    #[serde(skip)]
    pub json: HashMap<JsonColumn, JsonShape>,
    /// Single- and multi-column foreign keys between loaded relations.
    pub foreign_keys: Vec<ForeignKey>,
    /// Primary key columns, keyed by (schema, relation).
    #[serde(with = "pair_map")]
    pub primary_keys: HashMap<(String, String), Vec<String>>,
    /// The schema unqualified names resolve to (`public`, or the MySQL database).
    pub default_schema: String,
    /// SQL flavour of the connection this schema came from.
    #[serde(default)]
    pub dialect: Dialect,
    /// SOQL parent relationships: (object lc, relationship lc) -> (relationship name, target object).
    #[serde(with = "pair_map")]
    pub sf_parents: HashMap<(String, String), (String, String)>,
    /// SOQL child relationships per object: (relationship name, child object).
    #[serde(default)]
    pub sf_children: HashMap<String, Vec<(String, String)>>,
    /// Postgres enum types: type name (as `format_type` prints it) -> labels in order.
    #[serde(default)]
    pub enums: HashMap<String, Vec<String>>,
}

/// Serde for maps with tuple keys (JSON keys must be strings): a list of pairs.
mod pair_map {
    use std::collections::HashMap;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<V: Serialize, S: Serializer>(m: &HashMap<(String, String), V>, s: S) -> Result<S::Ok, S::Error> {
        let mut v: Vec<(&(String, String), &V)> = m.iter().collect();
        v.sort_by(|a, b| a.0.cmp(b.0));
        v.serialize(s)
    }

    pub fn deserialize<'de, V: Deserialize<'de>, D: Deserializer<'de>>(d: D) -> Result<HashMap<(String, String), V>, D::Error> {
        Ok(Vec::<((String, String), V)>::deserialize(d)?.into_iter().collect())
    }
}

impl Default for Dialect {
    fn default() -> Self {
        Dialect::Postgres
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ForeignKey {
    pub from_schema: String,
    pub from_table: String,
    pub from_columns: Vec<String>,
    pub to_schema: String,
    pub to_table: String,
    pub to_columns: Vec<String>,
}

/// (schema, relation, column)
pub type JsonColumn = (String, String, String);

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Relation {
    pub schema: String,
    pub name: String,
    pub kind: RelKind,
    pub columns: Vec<ColumnInfo>,
    pub estimated_rows: i64,
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum RelKind {
    Table,
    View,
    MaterializedView,
    Foreign,
}

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ColumnInfo {
    pub name: String,
    pub data_type: String,
    /// Has a default, identity or generated value (can be left out of INSERTs).
    pub has_default: bool,
    pub not_null: bool,
    /// `COMMENT ON COLUMN` text (Postgres), shown in completion and the sidebar.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
}

impl ColumnInfo {
    pub fn is_json(&self) -> bool {
        matches!(self.data_type.as_str(), "json" | "jsonb")
            // SQL Server keeps JSON in nvarchar(max); sample likely columns.
            || (self.data_type == "nvarchar(max)"
                && (self.name.ends_with("_json") || matches!(self.name.as_str(), "attributes" | "metadata" | "data" | "payload" | "settings")))
    }

    /// Numeric column in either dialect (`int(11)`, `bigint unsigned`, `numeric(10,2)`...).
    pub fn is_numeric(&self) -> bool {
        let t = self.data_type.to_lowercase();
        let base = t.split(['(', ' ']).next().unwrap_or("");
        matches!(
            base,
            "integer" | "int" | "bigint" | "smallint" | "tinyint" | "mediumint" | "numeric" | "decimal" | "smallmoney"
                | "real" | "double" | "float" | "money" | "currency" | "percent" | "long"
        ) || t.starts_with("double precision")
    }

    /// Timestamp/date column in either dialect.
    pub fn is_time(&self) -> bool {
        let t = self.data_type.to_lowercase();
        t.starts_with("timestamp") || t == "date" || t.starts_with("datetime") || t == "smalldatetime"
    }

    /// Text column in either dialect.
    pub fn is_text(&self) -> bool {
        let t = self.data_type.to_lowercase();
        t == "text" || t.starts_with("character") || t.starts_with("varchar") || t.starts_with("char")
            || t.ends_with("text") || t.starts_with("enum")
            || t.starts_with("nvarchar") || t.starts_with("nchar")
            || matches!(t.as_str(), "string" | "picklist" | "email" | "phone" | "url" | "textarea")
    }

}

impl Schema {
    /// json/jsonb columns of tables and materialized views, which are cheap to sample.
    pub fn json_columns(&self) -> Vec<JsonColumn> {
        self.relations()
            .filter(|r| matches!(r.kind, RelKind::Table | RelKind::MaterializedView))
            .flat_map(|r| {
                r.columns
                    .iter()
                    .filter(|c| c.is_json())
                    .map(|c| (r.schema.clone(), r.name.clone(), c.name.clone()))
            })
            .collect()
    }

    /// `public` unless the driver said otherwise.
    pub fn default_schema(&self) -> &str {
        if self.default_schema.is_empty() { "public" } else { &self.default_schema }
    }

    /// `name`, or `schema.name` when outside the default schema.
    pub fn display_name(&self, schema: &str, name: &str) -> String {
        if schema == self.default_schema() { name.to_string() } else { format!("{schema}.{name}") }
    }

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
                .filter(|r| r.schema == self.default_schema())
                .find(matches)
                .or_else(|| self.relations().find(matches)),
        }
    }
}

impl Db {
    pub async fn connect(mut cfg: ConnectionConfig) -> Result<Db> {
        // A URL scheme wins over the saved kind (older entries saved
        // `mysql://` URLs without a kind).
        if let Some(kind) = DbKind::from_url(&cfg.url) {
            cfg.kind = kind;
        }
        let (driver, dialect) = match cfg.kind {
            DbKind::Postgres => (Driver::Postgres(postgres::Postgres::connect(&cfg).await?), Dialect::Postgres),
            DbKind::Mysql => (Driver::Mysql(mysql::Mysql::connect(&cfg).await?), Dialect::Mysql),
            DbKind::Mssql => (Driver::Mssql(mssql::Mssql::connect(&cfg).await?), Dialect::Mssql),
            DbKind::Salesforce => (Driver::Salesforce(salesforce::Salesforce::connect(&cfg).await?), Dialect::Soql),
        };
        Ok(Db {
            driver,
            label: cfg.display_name(),
            env: cfg.env.clone(),
            dialect,
            read_only: cfg.read_only || cfg.kind == DbKind::Salesforce,
        })
    }

    pub async fn cancel(&self) -> Result<()> {
        match &self.driver {
            Driver::Postgres(d) => d.cancel().await,
            Driver::Mysql(d) => d.cancel().await,
            Driver::Mssql(d) => d.cancel().await,
            Driver::Salesforce(d) => d.cancel().await,
        }
    }

    /// Runs one or more statements; every value comes back as text.
    pub async fn run(&self, sql: &str) -> Result<QueryOutcome> {
        // Postgres enforces read-only on the server; others are checked here.
        if self.read_only && !matches!(self.driver, Driver::Postgres(_)) && crate::history::is_write(sql) {
            anyhow::bail!("This connection is read-only: writes are turned off in its connection settings.");
        }
        match &self.driver {
            Driver::Postgres(d) => d.run(sql).await,
            Driver::Mysql(d) => d.run(sql).await,
            Driver::Mssql(d) => d.run(sql).await,
            Driver::Salesforce(d) => d.run(sql).await,
        }
    }

    pub async fn load_schema(&self) -> Result<Schema> {
        let mut schema = match &self.driver {
            Driver::Postgres(d) => d.load_schema().await?,
            Driver::Mysql(d) => d.load_schema().await?,
            Driver::Mssql(d) => d.load_schema().await?,
            Driver::Salesforce(d) => d.load_schema().await?,
        };
        schema.default_schema = match &self.driver {
            Driver::Postgres(_) => "public".into(),
            Driver::Mysql(d) => d.database().to_string(),
            Driver::Mssql(d) => {
                let _ = d.database();
                "dbo".into()
            }
            Driver::Salesforce(_) => salesforce::SCHEMA.into(),
        };
        schema.dialect = self.dialect;
        Ok(schema)
    }

    /// Samples JSON columns for key completion.
    pub async fn load_json_shapes(&self, columns: Vec<JsonColumn>) -> HashMap<JsonColumn, JsonShape> {
        match &self.driver {
            Driver::Postgres(d) => d.load_json_shapes(columns).await,
            Driver::Mysql(d) => d.load_json_shapes(columns).await,
            Driver::Mssql(d) => d.load_json_shapes(columns).await,
            Driver::Salesforce(d) => d.load_json_shapes(columns).await,
        }
    }

    /// CREATE script for a relation (Postgres). `None` for other drivers.
    pub async fn ddl(&self, schema: &str, name: &str) -> Option<Result<String>> {
        match &self.driver {
            Driver::Postgres(d) => Some(d.ddl(schema, name).await),
            _ => None,
        }
    }

    /// Fills in the fields of an object listed but not yet described
    /// (Salesforce describes most objects on demand). `None` for other drivers.
    pub async fn describe(&self, name: &str) -> Option<Result<(Relation, Schema)>> {
        match &self.driver {
            Driver::Salesforce(d) => Some(d.describe(name).await),
            _ => None,
        }
    }
}

pub type SharedDb = Arc<Db>;
