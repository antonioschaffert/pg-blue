//! "Manage" templates for a table or view: schema changes and grants as
//! editable SQL. Nothing runs until you press Run, and the destructive
//! guard still asks before DROP / TRUNCATE.

use crate::db::{Dialect, RelKind, Relation, Schema};

pub struct Template {
    pub label: &'static str,
    pub sql: String,
    /// Shown in red in the menu.
    pub danger: bool,
}

fn t(label: &'static str, sql: String) -> Template {
    Template { label, sql, danger: false }
}

fn danger(label: &'static str, sql: String) -> Template {
    Template { label, sql, danger: true }
}

pub fn templates(rel: &Relation, schema: &Schema) -> Vec<Template> {
    let d = schema.dialect;
    if !d.allows_writes() {
        return Vec::new();
    }
    let table = if d == Dialect::Postgres && rel.schema == "public" || d == Dialect::Mysql {
        d.ident(&rel.name)
    } else {
        format!("{}.{}", d.ident(&rel.schema), d.ident(&rel.name))
    };
    let first = rel.columns.first().map(|c| d.ident(&c.name)).unwrap_or_else(|| "column_name".into());
    let first_type = rel.columns.first().map(|c| c.data_type.clone()).unwrap_or_else(|| "text".into());
    let mut out = Vec::new();

    if rel.kind == RelKind::View {
        out.push(danger("Drop view…", format!("-- Drops the view (not the data it reads).\nDROP VIEW {table};")));
        return out;
    }

    let (text, now) = match d {
        Dialect::Mssql => ("nvarchar(200)", "SYSDATETIME()"),
        Dialect::Mysql => ("varchar(200)", "CURRENT_TIMESTAMP"),
        _ => ("text", "now()"),
    };
    out.push(t(
        "Add column…",
        match d {
            Dialect::Mssql => format!("ALTER TABLE {table} ADD new_column {text} NULL;"),
            _ => format!("ALTER TABLE {table} ADD COLUMN new_column {text};\n-- With a default for existing rows:\n-- ALTER TABLE {table} ADD COLUMN created_at timestamp NOT NULL DEFAULT {now};"),
        },
    ));
    out.push(t(
        "Rename column…",
        match d {
            Dialect::Mssql => format!(
                "EXEC sp_rename '{}.{}.{}', 'new_name', 'COLUMN';",
                rel.schema,
                rel.name,
                rel.columns.first().map(|c| c.name.as_str()).unwrap_or("column_name")
            ),
            _ => format!("-- Queries and apps using the old name will break.\nALTER TABLE {table} RENAME COLUMN {first} TO new_name;"),
        },
    ));
    out.push(t(
        "Change column type…",
        match d {
            Dialect::Postgres => format!(
                "-- Rewrites the table and locks it while it runs on big tables.\nALTER TABLE {table}\n  ALTER COLUMN {first} TYPE {first_type} USING {first}::{first_type};"
            ),
            Dialect::Mysql => format!("ALTER TABLE {table} MODIFY COLUMN {first} {first_type};"),
            _ => format!("ALTER TABLE {table} ALTER COLUMN {first} {first_type};"),
        },
    ));
    if d == Dialect::Postgres {
        out.push(t(
            "Set / drop NOT NULL, default…",
            format!(
                "ALTER TABLE {table} ALTER COLUMN {first} SET NOT NULL;\n-- ALTER TABLE {table} ALTER COLUMN {first} DROP NOT NULL;\n-- ALTER TABLE {table} ALTER COLUMN {first} SET DEFAULT 0;\n-- ALTER TABLE {table} ALTER COLUMN {first} DROP DEFAULT;"
            ),
        ));
        out.push(t(
            "Comment on table / column…",
            format!("COMMENT ON TABLE {table} IS 'What this table holds';\nCOMMENT ON COLUMN {table}.{first} IS 'What this column means';"),
        ));
    }
    let idx_name = format!("{}_{}_idx", rel.name, rel.columns.first().map(|c| c.name.as_str()).unwrap_or("col"));
    out.push(t(
        "Add index…",
        match d {
            Dialect::Postgres => format!(
                "-- CONCURRENTLY doesn't block writes (can't run inside BEGIN).\nCREATE INDEX CONCURRENTLY {} ON {table} ({first});\n-- Unique:  CREATE UNIQUE INDEX CONCURRENTLY ... ON {table} ({first});",
                d.ident(&idx_name)
            ),
            Dialect::Mssql => format!("CREATE INDEX {} ON {table} ({first}) WITH (ONLINE = ON);", d.ident(&idx_name)),
            _ => format!("CREATE INDEX {} ON {table} ({first});", d.ident(&idx_name)),
        },
    ));
    out.push(t(
        "Add foreign key…",
        format!(
            "ALTER TABLE {table}\n  ADD CONSTRAINT {}_fk FOREIGN KEY ({first})\n  REFERENCES other_table (id){};",
            rel.name,
            if d == Dialect::Postgres { "\n  NOT VALID;  -- then: ALTER TABLE ... VALIDATE CONSTRAINT ... (no long lock)\n--" } else { "" }
        ),
    ));
    out.push(t(
        "Add check constraint…",
        format!("ALTER TABLE {table}\n  ADD CONSTRAINT {}_check CHECK ({first} IS NOT NULL);", rel.name),
    ));
    out.push(t(
        "Rename table…",
        match d {
            Dialect::Mssql => format!("EXEC sp_rename '{}.{}', 'new_name';", rel.schema, rel.name),
            Dialect::Mysql => format!("RENAME TABLE {table} TO new_name;"),
            _ => format!("-- Queries and apps using the old name will break.\nALTER TABLE {table} RENAME TO new_name;"),
        },
    ));
    match d {
        Dialect::Postgres => {
            out.push(t(
                "Grant read access…",
                format!("GRANT SELECT ON {table} TO role_name;\n-- Read and write:\n-- GRANT SELECT, INSERT, UPDATE, DELETE ON {table} TO role_name;"),
            ));
            out.push(t(
                "Copy table structure…",
                format!("CREATE TABLE {}_copy (LIKE {table} INCLUDING ALL);\n-- With the data:\n-- INSERT INTO {}_copy SELECT * FROM {table};", rel.name, rel.name),
            ));
            out.push(t(
                "Export to CSV (server COPY)…",
                format!("-- Writes on the database server; use \\copy in psql for a local file.\nCOPY {table} TO '/tmp/{}.csv' WITH (FORMAT csv, HEADER);", rel.name),
            ));
        }
        Dialect::Mysql => out.push(t("Grant read access…", format!("GRANT SELECT ON {table} TO 'user'@'%';"))),
        Dialect::Mssql => out.push(t("Grant read access…", format!("GRANT SELECT ON {table} TO user_name;"))),
        Dialect::Soql => {}
    }
    out.push(danger(
        "Truncate (remove all rows)…",
        match d {
            Dialect::Postgres => format!("-- Removes EVERY row. Can be rolled back inside a transaction.\nBEGIN;\nTRUNCATE {table};\n-- RESTART IDENTITY resets sequences; CASCADE also truncates referencing tables.\n-- COMMIT; or ROLLBACK;"),
            _ => format!("-- Removes EVERY row.\nTRUNCATE TABLE {table};"),
        },
    ));
    out.push(danger(
        "Drop table…",
        match d {
            Dialect::Postgres => format!("-- Deletes the table and all its data. Referencing views and FKs block it (CASCADE drops them too).\nBEGIN;\nDROP TABLE {table};\n-- COMMIT; or ROLLBACK;"),
            _ => format!("-- Deletes the table and all its data.\nDROP TABLE {table};"),
        },
    ));
    out
}

/// Server-level templates for the DBA tab (Postgres).
pub fn server_templates() -> Vec<Template> {
    vec![
        t(
            "Create login user…",
            "CREATE ROLE app_user WITH LOGIN PASSWORD 'change-me'\n  CONNECTION LIMIT 20\n  VALID UNTIL '2027-12-31';\nGRANT CONNECT ON DATABASE current_db TO app_user;".into(),
        ),
        t(
            "Create read-only role…",
            "CREATE ROLE readonly NOLOGIN;\nGRANT CONNECT ON DATABASE current_db TO readonly;\nGRANT USAGE ON SCHEMA public TO readonly;\nGRANT SELECT ON ALL TABLES IN SCHEMA public TO readonly;\n-- Tables created later too:\nALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT SELECT ON TABLES TO readonly;\n-- Give it to a user:\n-- GRANT readonly TO app_user;".into(),
        ),
        t(
            "Create read-write role…",
            "CREATE ROLE readwrite NOLOGIN;\nGRANT CONNECT ON DATABASE current_db TO readwrite;\nGRANT USAGE ON SCHEMA public TO readwrite;\nGRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO readwrite;\nGRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA public TO readwrite;\nALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO readwrite;\nALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT USAGE, SELECT ON SEQUENCES TO readwrite;".into(),
        ),
        t("Change a password…", "ALTER ROLE app_user WITH PASSWORD 'new-password';".into()),
        t(
            "Set a role's statement timeout…",
            "ALTER ROLE app_user SET statement_timeout = '30s';\nALTER ROLE app_user SET idle_in_transaction_session_timeout = '5min';".into(),
        ),
        t(
            "Show a role's privileges…",
            "SELECT table_schema, table_name, string_agg(privilege_type, ', ' ORDER BY privilege_type) AS privileges\nFROM information_schema.role_table_grants\nWHERE grantee = 'app_user'\nGROUP BY 1, 2\nORDER BY 1, 2;".into(),
        ),
        t("Create database…", "CREATE DATABASE new_db\n  OWNER app_user\n  ENCODING 'UTF8'\n  TEMPLATE template0;".into()),
        t("Create schema…", "CREATE SCHEMA reporting AUTHORIZATION app_user;".into()),
        t("Install an extension…", "-- See what's available: SELECT * FROM pg_available_extensions ORDER BY name;\nCREATE EXTENSION IF NOT EXISTS pg_stat_statements;".into()),
        t(
            "Change a setting (ALTER SYSTEM)…",
            "-- Written to postgresql.auto.conf; some settings need a restart (see pending_restart).\nALTER SYSTEM SET log_min_duration_statement = '500ms';\nSELECT pg_reload_conf();".into(),
        ),
        danger("Drop role…", "-- Reassign or drop what it owns first:\n-- REASSIGN OWNED BY old_user TO postgres;\n-- DROP OWNED BY old_user;\nDROP ROLE old_user;".into()),
        danger("Drop database…", "-- Nobody may be connected to it. WITH (FORCE) ends their sessions (PG 13+).\nDROP DATABASE old_db;".into()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::ColumnInfo;

    #[test]
    fn table_templates() {
        let rel = Relation {
            schema: "public".into(),
            name: "orders".into(),
            kind: RelKind::Table,
            columns: vec![ColumnInfo { name: "id".into(), data_type: "integer".into(), has_default: true, not_null: true, comment: None }],
            estimated_rows: 0,
        };
        let schema = Schema { dialect: Dialect::Postgres, ..Default::default() };
        let ts = templates(&rel, &schema);
        assert!(ts.iter().any(|t| t.label.starts_with("Add column") && t.sql.contains("ALTER TABLE orders ADD COLUMN")));
        let drop = ts.iter().find(|t| t.label.starts_with("Drop table")).unwrap();
        assert!(drop.danger);
        assert!(crate::history::destructive(&drop.sql).is_some());
        let soql = Schema { dialect: Dialect::Soql, ..Default::default() };
        assert!(templates(&rel, &soql).is_empty());
    }
}

#[cfg(test)]
mod live {
    /// Table templates run (inside a rolled-back transaction) on a real table:
    /// `PGBLUE_LIVE_PG=postgres://you@localhost:5432/shop cargo test manage_live -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn manage_live() {
        let url = std::env::var("PGBLUE_LIVE_PG").expect("PGBLUE_LIVE_PG");
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let db = crate::db::Db::connect(crate::config::ConnectionConfig { url, ..Default::default() }).await.unwrap();
            let schema = db.load_schema().await.unwrap();
            let rel = schema.find(Some("public"), "orders").unwrap();
            let mut failures = 0;
            for t in super::templates(rel, &schema) {
                // Placeholders that need user input, and server-side files, are skipped.
                if t.sql.contains("other_table") || t.sql.contains("role_name") || t.sql.contains("COPY ") {
                    println!("SKIP {}", t.label);
                    continue;
                }
                let body: String = t
                    .sql
                    .lines()
                    .filter(|l| !l.trim_start().starts_with("--") && !matches!(l.trim(), "BEGIN;"))
                    .collect::<Vec<_>>()
                    .join("\n")
                    .replace(" CONCURRENTLY", "");
                let r = db.run(&format!("BEGIN;\n{body}\nROLLBACK;")).await;
                let _ = db.run("ROLLBACK").await;
                match r {
                    Ok(_) => println!("OK   {}", t.label),
                    // The server protecting dependents (views, FKs) is the right outcome.
                    Err(e) if ["depends on", "referenced in a foreign key"].iter().any(|m| format!("{e:#}").contains(m)) => {
                        println!("OK   {} (refused: dependents)", t.label)
                    }
                    Err(e) => {
                        failures += 1;
                        println!("FAIL {}: {e:#}\n{body}", t.label);
                    }
                }
            }
            assert_eq!(failures, 0);
            assert!(db.run("SELECT count(*) FROM orders").await.is_ok(), "orders still there");
        });
    }
}
