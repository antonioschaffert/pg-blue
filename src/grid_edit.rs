//! Staged grid edits for table tabs: cell changes, new rows and row deletes,
//! saved together as one transaction of statements that each target a single
//! row by primary key.

use std::collections::{BTreeMap, BTreeSet};

use crate::db::{ColumnInfo, Dialect};

#[derive(Default, Clone)]
pub struct Edits {
    /// (row, col) -> new value (`None` = NULL), for rows loaded from the table.
    pub cells: BTreeMap<(usize, usize), Option<String>>,
    /// Rows to delete, by row index.
    pub deleted: BTreeSet<usize>,
    /// Rows appended in the grid (index >= `loaded`), not in the table yet.
    pub inserted: BTreeSet<usize>,
}

impl Edits {
    pub fn count(&self) -> usize {
        let edited_rows: BTreeSet<usize> =
            self.cells.keys().map(|(r, _)| *r).filter(|r| !self.inserted.contains(r) && !self.deleted.contains(r)).collect();
        edited_rows.len() + self.deleted.len() + self.inserted.len()
    }
}

/// A value as a SQL literal. Typed columns get a cast-free literal that
/// Postgres/MySQL/T-SQL coerce from text; numbers and booleans stay bare.
pub fn literal(v: &Option<String>, col: Option<&ColumnInfo>, dialect: Dialect) -> String {
    let Some(v) = v else { return "NULL".into() };
    let numeric = col.is_some_and(|c| c.is_numeric());
    if numeric && !v.trim().is_empty() && v.trim().parse::<f64>().is_ok() {
        return v.trim().to_string();
    }
    let ty = col.map(|c| c.data_type.to_lowercase()).unwrap_or_default();
    if matches!(ty.as_str(), "boolean" | "bool") && matches!(v.to_lowercase().as_str(), "t" | "f" | "true" | "false") {
        return if v.starts_with(['t', 'T']) { "true".into() } else { "false".into() };
    }
    let escaped = v.replace('\'', "''");
    if dialect == Dialect::Mysql {
        format!("'{}'", escaped.replace('\\', "\\\\"))
    } else if dialect == Dialect::Mssql && ty.starts_with('n') {
        format!("N'{escaped}'")
    } else {
        format!("'{escaped}'")
    }
}

pub struct Target<'a> {
    pub table: String,
    pub columns: &'a [String],
    pub info: &'a [ColumnInfo],
    pub keys: &'a [String],
    pub dialect: Dialect,
}

impl Target<'_> {
    fn info(&self, name: &str) -> Option<&ColumnInfo> {
        self.info.iter().find(|c| c.name == name)
    }

    fn where_key(&self, row: &[Option<String>]) -> Option<String> {
        let mut parts = Vec::new();
        for k in self.keys {
            let i = self.columns.iter().position(|c| c == k)?;
            let v = row.get(i)?;
            parts.push(match v {
                None => format!("{} IS NULL", self.dialect.ident(k)),
                v => format!("{} = {}", self.dialect.ident(k), literal(v, self.info(k), self.dialect)),
            });
        }
        (!parts.is_empty()).then(|| parts.join(" AND "))
    }

    /// One statement per changed row. `rows` are the grid's current values
    /// before edits; `loaded` is how many came from the table.
    pub fn statements(&self, rows: &[Vec<Option<String>>], edits: &Edits) -> Result<Vec<String>, String> {
        if self.keys.is_empty() {
            return Err("This table has no primary key, so rows can't be edited safely".into());
        }
        let d = self.dialect;
        let mut out = Vec::new();
        for &r in &edits.deleted {
            if edits.inserted.contains(&r) {
                continue;
            }
            let w = self.where_key(&rows[r]).ok_or("Missing key value")?;
            out.push(format!("DELETE FROM {} WHERE {w}", self.table));
        }
        let mut by_row: BTreeMap<usize, Vec<(usize, &Option<String>)>> = BTreeMap::new();
        for ((r, c), v) in &edits.cells {
            by_row.entry(*r).or_default().push((*c, v));
        }
        for (r, changes) in &by_row {
            if edits.deleted.contains(r) || edits.inserted.contains(r) {
                continue;
            }
            let sets: Vec<String> = changes
                .iter()
                .map(|(c, v)| {
                    let name = &self.columns[*c];
                    format!("{} = {}", d.ident(name), literal(v, self.info(name), d))
                })
                .collect();
            let w = self.where_key(&rows[*r]).ok_or("Missing key value")?;
            out.push(format!("UPDATE {} SET {} WHERE {w}", self.table, sets.join(", ")));
        }
        for &r in &edits.inserted {
            if edits.deleted.contains(&r) {
                continue;
            }
            let given: Vec<(usize, &Option<String>)> =
                by_row.get(&r).map(|v| v.iter().map(|(c, v)| (*c, *v)).collect()).unwrap_or_default();
            if given.is_empty() {
                out.push(match d {
                    Dialect::Mysql => format!("INSERT INTO {} () VALUES ()", self.table),
                    _ => format!("INSERT INTO {} DEFAULT VALUES", self.table),
                });
                continue;
            }
            let cols: Vec<String> = given.iter().map(|(c, _)| d.ident(&self.columns[*c])).collect();
            let vals: Vec<String> =
                given.iter().map(|(c, v)| literal(v, self.info(&self.columns[*c]), d)).collect();
            out.push(format!("INSERT INTO {} ({}) VALUES ({})", self.table, cols.join(", "), vals.join(", ")));
        }
        Ok(out)
    }
}

/// Wraps statements in the dialect's transaction so a failure applies nothing.
pub fn transaction(stmts: &[String], dialect: Dialect) -> String {
    let (begin, commit) = match dialect {
        Dialect::Mssql => ("SET XACT_ABORT ON; BEGIN TRAN", "COMMIT"),
        Dialect::Mysql => ("START TRANSACTION", "COMMIT"),
        _ => ("BEGIN", "COMMIT"),
    };
    let mut sql = format!("{begin};\n");
    for s in stmts {
        sql.push_str(s);
        sql.push_str(";\n");
    }
    sql.push_str(commit);
    sql.push(';');
    sql
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(name: &str, ty: &str) -> ColumnInfo {
        ColumnInfo { name: name.into(), data_type: ty.into(), has_default: false, not_null: false, comment: None }
    }

    #[test]
    fn builds_row_statements() {
        let columns = vec!["id".to_string(), "email".to_string(), "active".to_string()];
        let info = vec![col("id", "integer"), col("email", "text"), col("active", "boolean")];
        let keys = vec!["id".to_string()];
        let t = Target { table: "customers".into(), columns: &columns, info: &info, keys: &keys, dialect: Dialect::Postgres };
        let rows = vec![
            vec![Some("1".into()), Some("a@x".into()), Some("t".into())],
            vec![Some("2".into()), Some("b@x".into()), Some("f".into())],
            vec![None, None, None],
        ];
        let mut e = Edits::default();
        e.cells.insert((0, 1), Some("o'neil@x".into()));
        e.cells.insert((0, 2), Some("f".into()));
        e.deleted.insert(1);
        e.inserted.insert(2);
        e.cells.insert((2, 1), Some("new@x".into()));
        let s = t.statements(&rows, &e).unwrap();
        assert_eq!(
            s,
            vec![
                "DELETE FROM customers WHERE id = 2",
                "UPDATE customers SET email = 'o''neil@x', active = false WHERE id = 1",
                "INSERT INTO customers (email) VALUES ('new@x')",
            ]
        );
        assert_eq!(e.count(), 3);
        assert!(transaction(&s, Dialect::Postgres).starts_with("BEGIN;\nDELETE"));
    }

    #[test]
    fn refuses_without_key() {
        let columns = vec!["a".to_string()];
        let t = Target { table: "t".into(), columns: &columns, info: &[], keys: &[], dialect: Dialect::Postgres };
        let mut e = Edits::default();
        e.cells.insert((0, 0), None);
        assert!(t.statements(&[vec![None]], &e).is_err());
    }
}

#[cfg(test)]
mod live {
    /// Grid edits run against a real table (rolled back afterwards):
    /// `PGBLUE_LIVE_PG=postgres://you@localhost:5432/shop cargo test grid_edit_live -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn grid_edit_live() {
        let url = std::env::var("PGBLUE_LIVE_PG").expect("PGBLUE_LIVE_PG");
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let db = crate::db::Db::connect(crate::config::ConnectionConfig { url, ..Default::default() }).await.unwrap();
            let schema = db.load_schema().await.unwrap();
            let rel = schema.find(Some("public"), "orders").unwrap();
            let keys = schema.primary_keys.get(&("public".into(), "orders".into())).unwrap().clone();
            let set = db.run("SELECT * FROM orders ORDER BY id LIMIT 3").await.unwrap().result.unwrap();
            let notes = set.columns.iter().position(|c| c == "notes").unwrap();
            let fulfillment = set.columns.iter().position(|c| c == "fulfillment");
            let mut rows = set.rows.clone();
            rows.push(vec![None; set.columns.len()]);
            let mut e = super::Edits::default();
            e.cells.insert((0, notes), Some("grid 'edit'".into()));
            e.cells.insert((1, notes), None);
            if let Some(f) = fulfillment {
                e.cells.insert((0, f), schema.enums.values().next().and_then(|v| v.last().cloned()));
            }
            e.deleted.insert(2);
            e.inserted.insert(3);
            let cust = set.columns.iter().position(|c| c == "customer_id").unwrap();
            e.cells.insert((3, cust), rows[0][cust].clone());
            let total = set.columns.iter().position(|c| c == "total_cents").unwrap();
            e.cells.insert((3, total), Some("1234".into()));
            let t = super::Target { table: "orders".into(), columns: &set.columns, info: &rel.columns, keys: &keys, dialect: crate::db::Dialect::Postgres };
            let stmts = t.statements(&rows, &e).unwrap();
            let sql = super::transaction(&stmts, crate::db::Dialect::Postgres).replace("COMMIT;", "");
            println!("{sql}");
            // The delete may hit FKs (order_items); drop it if so, the rest must run.
            let r = db.run(&sql).await;
            let _ = db.run("ROLLBACK").await;
            if let Err(err) = r {
                assert!(format!("{err:#}").contains("foreign key"), "{err:#}");
                let stmts: Vec<_> = stmts.into_iter().filter(|s| !s.starts_with("DELETE")).collect();
                let sql = super::transaction(&stmts, crate::db::Dialect::Postgres).replace("COMMIT;", "");
                db.run(&sql).await.unwrap();
                let _ = db.run("ROLLBACK").await;
            }
        });
    }
}
