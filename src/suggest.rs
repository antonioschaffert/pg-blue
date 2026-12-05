//! "Suggest queries" for a table, built from what the schema already tells us:
//! foreign keys (joins both ways), timestamps (recent rows, per-day counts),
//! low-cardinality text columns (group by), numeric columns (stats), and
//! sampled JSON keys. Results are cached on disk per connection.

use std::{
    collections::{BTreeMap, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    path::PathBuf,
};

use serde::{Deserialize, Serialize};

use crate::db::{ColumnInfo, Dialect, Relation, Schema};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Suggestion {
    pub title: String,
    pub sql: String,
}

thread_local! {
    /// (dialect, default schema) for the suggestion set being built.
    static CTX: std::cell::RefCell<(Dialect, String)> = std::cell::RefCell::new((Dialect::Postgres, "public".into()));
}

fn dialect() -> Dialect {
    CTX.with(|c| c.borrow().0)
}

fn id(name: &str) -> String {
    dialect().ident(name)
}

fn qualified(schema: &str, name: &str) -> String {
    let default = CTX.with(|c| c.borrow().1.clone());
    if schema == default { id(name) } else { format!("{}.{}", id(schema), id(name)) }
}

fn mssql() -> bool {
    dialect() == Dialect::Mssql
}

/// `SELECT <cols> FROM <rest>` capped at `n` rows: `TOP (n)` in T-SQL,
/// `LIMIT n` elsewhere. `rest` is everything after `FROM `.
fn select_top(cols: &str, rest: &str, n: usize) -> String {
    if mssql() {
        format!("SELECT TOP ({n}) {cols}\nFROM {rest};")
    } else {
        format!("SELECT {cols}\nFROM {rest}\nLIMIT {n};")
    }
}

fn is_time(c: &ColumnInfo) -> bool {
    c.is_time()
}

fn is_numeric(c: &ColumnInfo) -> bool {
    c.is_numeric()
}

fn is_text(c: &ColumnInfo) -> bool {
    c.is_text()
}

fn is_key_like(name: &str) -> bool {
    name == "id" || name.ends_with("_id")
}

/// Short alias from a table name: `order_items` -> `oi`, `customers` -> `c`.
fn alias_for(name: &str, taken: &[String]) -> String {
    let base: String = name.split('_').filter_map(|p| p.chars().next()).collect::<String>().to_lowercase();
    let base = if base.is_empty() || !base.starts_with(|c: char| c.is_ascii_alphabetic()) { "t".to_string() } else { base };
    let mut alias = base.clone();
    let mut n = 2;
    while taken.contains(&alias) {
        alias = format!("{base}{n}");
        n += 1;
    }
    alias
}

/// A typed placeholder literal for a column, e.g. `'text'`, `0`, `now()`.
fn placeholder(c: &ColumnInfo, schema: &Schema) -> String {
    // Enum columns: the type's first value (a made-up string would be rejected).
    if let Some(first) = schema.enums.get(&c.data_type).and_then(|v| v.first()) {
        return format!("'{}'", first.replace('\'', "''"));
    }
    let t = c.data_type.as_str();
    let base = t.split('(').next().unwrap_or(t).trim_end_matches("[]");
    if t.ends_with("[]") {
        return "'{}'".into();
    }
    if c.is_numeric() {
        return "0".into();
    }
    match base {
        "boolean" | "bool" => "false".into(),
        "jsonb" | "json" => "'{}'".into(),
        "uuid" => "gen_random_uuid()".into(),
        "uniqueidentifier" => "NEWID()".into(),
        "bit" => "0".into(),
        "datetime" | "datetime2" | "smalldatetime" | "datetimeoffset" if mssql() => "SYSDATETIME()".into(),
        "date" if mssql() => "CAST(GETDATE() AS date)".into(),
        "datetime" => "now()".into(),
        "year" => "year(curdate())".into(),
        "date" => "current_date".into(),
        _ if base.starts_with("timestamp") => "now()".into(),
        _ if base.starts_with("time") => "localtime".into(),
        "interval" => "interval '1 day'".into(),
        _ => format!("'{}'", c.name.replace('\'', "''")),
    }
}

/// Primary key columns, falling back to `id` when there's no PK constraint.
fn key_columns<'a>(rel: &'a Relation, schema: &Schema) -> Vec<&'a ColumnInfo> {
    let pk = schema.primary_keys.get(&(rel.schema.clone(), rel.name.clone()));
    let cols: Vec<_> = match pk {
        Some(pk) => pk.iter().filter_map(|k| rel.columns.iter().find(|c| &c.name == k)).collect(),
        None => rel.columns.iter().filter(|c| c.name == "id").collect(),
    };
    cols
}

/// INSERT / UPDATE / DELETE templates with typed placeholders. Writes always
/// target a single row by primary key and run in a transaction you can roll back.
fn write_boilerplate(rel: &Relation, schema: &Schema) -> Vec<Suggestion> {
    if rel.kind != crate::db::RelKind::Table {
        return Vec::new();
    }
    let t = qualified(&rel.schema, &rel.name);
    let keys = key_columns(rel, schema);
    let key_names: Vec<&str> = keys.iter().map(|c| c.name.as_str()).collect();
    let mut out = Vec::new();

    // INSERT: required columns first; columns with defaults are left out.
    let required: Vec<_> = rel.columns.iter().filter(|c| !c.has_default).collect();
    let optional: Vec<_> = rel.columns.iter().filter(|c| c.has_default && !key_names.contains(&c.name.as_str())).collect();
    if !required.is_empty() {
        let cols = required.iter().map(|c| id(&c.name)).collect::<Vec<_>>().join(", ");
        let last = required.len() - 1;
        let vals = required
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let v = placeholder(c, schema) + if i < last { "," } else { "" };
                format!("  {v:<14} -- {}{}", c.name, if c.not_null { " (required)" } else { "" })
            })
            .collect::<Vec<_>>()
            .join("\n");
        let skipped = if optional.is_empty() {
            String::new()
        } else {
            format!(
                "\n-- Left out (have defaults): {}",
                optional.iter().map(|c| c.name.as_str()).collect::<Vec<_>>().join(", ")
            )
        };
        let returning = if key_names.is_empty() { "*".to_string() } else { key_names.iter().map(|k| id(k)).collect::<Vec<_>>().join(", ") };
        let output = if mssql() {
            let keys = if key_names.is_empty() { "*".to_string() } else { key_names.iter().map(|k| format!("inserted.{}", id(k))).collect::<Vec<_>>().join(", ") };
            let keys = if keys == "*" { "inserted.*".to_string() } else { keys };
            format!("\nOUTPUT {keys}")
        } else {
            String::new()
        };
        let returning = if mssql() {
            ";".to_string()
        } else if dialect().has_returning() {
            format!("\nRETURNING {returning};")
        } else {
            ";\nSELECT LAST_INSERT_ID();".into()
        };
        out.push(Suggestion {
            title: "Insert a row".into(),
            sql: format!("INSERT INTO {t} ({cols}){output}\nVALUES (\n{vals}\n){returning}{skipped}"),
        });
    }

    if !keys.is_empty() {
        let where_pk = keys
            .iter()
            .map(|c| format!("{} = {}", id(&c.name), placeholder(c, schema)))
            .collect::<Vec<_>>()
            .join(" AND ");
        let settable: Vec<_> = rel
            .columns
            .iter()
            .filter(|c| !key_names.contains(&c.name.as_str()) && !c.name.ends_with("created_at"))
            .collect();
        if !settable.is_empty() {
            let sets = settable
                .iter()
                .map(|c| format!("  {} = {}", id(&c.name), placeholder(c, schema)))
                .collect::<Vec<_>>()
                .join(",\n");
            out.push(Suggestion {
                title: "Update a row by primary key".into(),
                sql: if mssql() {
                    format!(
                        "-- Delete the lines you don't want to change.\nBEGIN TRAN;\nUPDATE {t}\nSET\n{sets}\nOUTPUT inserted.*\nWHERE {where_pk};\n-- Check the result, then COMMIT; (or ROLLBACK;)"
                    )
                } else if dialect().has_returning() {
                    format!(
                        "-- Delete the lines you don't want to change.\nBEGIN;\nUPDATE {t}\nSET\n{sets}\nWHERE {where_pk}\nRETURNING *;\n-- Check the result, then COMMIT; (or ROLLBACK;)"
                    )
                } else {
                    format!(
                        "-- Delete the lines you don't want to change.\nSTART TRANSACTION;\nUPDATE {t}\nSET\n{sets}\nWHERE {where_pk};\nSELECT * FROM {t} WHERE {where_pk};\n-- Check the result, then COMMIT; (or ROLLBACK;)"
                    )
                },
            });
        }
        out.push(Suggestion {
            title: "Delete a row by primary key".into(),
            sql: if mssql() {
                format!("BEGIN TRAN;\nDELETE FROM {t}\nOUTPUT deleted.*\nWHERE {where_pk};\n-- Check the result, then COMMIT; (or ROLLBACK;)")
            } else if dialect().has_returning() {
                format!("BEGIN;\nDELETE FROM {t}\nWHERE {where_pk}\nRETURNING *;\n-- Check the result, then COMMIT; (or ROLLBACK;)")
            } else {
                format!(
                    "START TRANSACTION;\nSELECT * FROM {t} WHERE {where_pk};\nDELETE FROM {t}\nWHERE {where_pk};\n-- Check the result, then COMMIT; (or ROLLBACK;)"
                )
            },
        });
    }
    out
}

pub fn suggest(rel: &Relation, schema: &Schema) -> Vec<Suggestion> {
    if schema.dialect == Dialect::Soql {
        // Salesforce is read-only: SOQL reads only, never write boilerplate.
        return suggest_soql(rel, schema);
    }
    let prev = CTX.with(|c| c.replace((schema.dialect, schema.default_schema().to_string())));
    let mut out = suggest_reads(rel, schema);
    out.extend(write_boilerplate(rel, schema));
    CTX.with(|c| *c.borrow_mut() = prev);
    out
}

/// Read-only SOQL suggestions for one sObject.
fn suggest_soql(rel: &Relation, schema: &Schema) -> Vec<Suggestion> {
    let t = &rel.name;
    let has = |n: &str| rel.columns.iter().any(|c| c.name == n);
    let mut out = Vec::new();
    // A readable default field list: Id, Name-like, then up to 8 more simple fields.
    let mut fields: Vec<String> = Vec::new();
    for n in ["Id", "Name", "Subject", "CaseNumber", "Title", "Email", "Status", "StageName"] {
        if has(n) {
            fields.push(n.into());
        }
    }
    for c in &rel.columns {
        if fields.len() >= 10 {
            break;
        }
        let simple = !matches!(c.data_type.as_str(), "address" | "location" | "base64" | "textarea" | "reference" | "id");
        if simple && !fields.contains(&c.name) && !c.name.starts_with("System") && c.name != "IsDeleted" {
            fields.push(c.name.clone());
        }
    }
    if fields.is_empty() {
        fields.push("Id".into());
    }
    let list = fields.join(", ");
    let order = if has("CreatedDate") { " ORDER BY CreatedDate DESC" } else { "" };
    out.push(Suggestion { title: format!("Latest {t} records"), sql: format!("SELECT {list}\nFROM {t}{order}\nLIMIT 50") });
    out.push(Suggestion { title: format!("Count {t}"), sql: format!("SELECT COUNT() FROM {t}") });
    if has("CreatedDate") {
        out.push(Suggestion {
            title: format!("{t} created in the last 30 days"),
            sql: format!("SELECT {list}\nFROM {t}\nWHERE CreatedDate = LAST_N_DAYS:30\nORDER BY CreatedDate DESC"),
        });
        out.push(Suggestion {
            title: format!("{t} created per month"),
            sql: format!(
                "SELECT CALENDAR_YEAR(CreatedDate) y, CALENDAR_MONTH(CreatedDate) m, COUNT(Id) n\nFROM {t}\nGROUP BY CALENDAR_YEAR(CreatedDate), CALENDAR_MONTH(CreatedDate)\nORDER BY CALENDAR_YEAR(CreatedDate) DESC, CALENDAR_MONTH(CreatedDate) DESC"
            ),
        });
    }
    if has("OwnerId") {
        out.push(Suggestion {
            title: format!("My {t} records"),
            sql: format!("SELECT {list}\nFROM {t}\nWHERE OwnerId = '<your user Id>'{order}\nLIMIT 50"),
        });
    }
    // Group by picklists (low-cardinality by definition).
    for c in rel.columns.iter().filter(|c| c.data_type == "picklist").take(3) {
        out.push(Suggestion {
            title: format!("{t} by {}", c.name),
            sql: format!("SELECT {n}, COUNT(Id) total\nFROM {t}\nGROUP BY {n}\nORDER BY COUNT(Id) DESC", n = c.name),
        });
    }
    // Currency/number stats.
    for c in rel.columns.iter().filter(|c| matches!(c.data_type.as_str(), "currency" | "double" | "int" | "percent")).take(2) {
        out.push(Suggestion {
            title: format!("{} stats", c.name),
            sql: format!("SELECT MIN({n}) min, MAX({n}) max, AVG({n}) avg, SUM({n}) total\nFROM {t}", n = c.name),
        });
    }
    // Parent lookups: pull a field from each related record.
    let lc = t.to_lowercase();
    let mut parents: Vec<(&String, &String)> = schema
        .sf_parents
        .iter()
        .filter(|((obj, _), _)| *obj == lc)
        .map(|(_, (rn, target))| (rn, target))
        .collect();
    parents.sort();
    if !parents.is_empty() {
        let extra: Vec<String> = parents
            .iter()
            .filter(|(rn, _)| !matches!(rn.as_str(), "CreatedBy" | "LastModifiedBy" | "MasterRecord"))
            .take(3)
            .map(|(rn, _)| format!("{rn}.Name"))
            .collect();
        if !extra.is_empty() {
            out.push(Suggestion {
                title: format!("{t} with related names"),
                sql: format!("SELECT Id, {}{}\nFROM {t}{order}\nLIMIT 50", if has("Name") { "Name, " } else { "" }, extra.join(", ")),
            });
        }
    }
    // Child subqueries: e.g. Accounts with their Contacts.
    if let Some(children) = schema.sf_children.get(t) {
        let common = ["Contacts", "Opportunities", "Cases", "Tasks", "Events", "OpportunityLineItems", "OrderItems"];
        let mut picks: Vec<&(String, String)> = children.iter().filter(|(rn, _)| common.contains(&rn.as_str())).collect();
        if picks.is_empty() {
            picks = children.iter().filter(|(rn, _)| rn.ends_with("__r")).take(2).collect();
        }
        for (rn, child) in picks.into_iter().take(3) {
            out.push(Suggestion {
                title: format!("{t} with their {rn}"),
                sql: format!("SELECT Id{}, (SELECT Id FROM {rn} LIMIT 5)\nFROM {t}{order}\nLIMIT 20", if has("Name") { ", Name" } else { "" }),
            });
            let _ = child;
        }
    }
    out
}

fn suggest_reads(rel: &Relation, schema: &Schema) -> Vec<Suggestion> {
    let mut out = Vec::new();
    let t = qualified(&rel.schema, &rel.name);
    let a = alias_for(&rel.name, &[]);
    let cols = &rel.columns;
    let time = cols.iter().find(|c| is_time(c) && (c.name.contains("created") || c.name.ends_with("_at")))
        .or_else(|| cols.iter().find(|c| is_time(c)));

    // Latest rows.
    match time {
        Some(tc) => out.push(Suggestion {
            title: format!("Latest rows by {}", tc.name),
            sql: select_top("*", &format!("{t}\nORDER BY {} DESC", id(&tc.name)), 100),
        }),
        None => out.push(Suggestion {
            title: "First 100 rows".into(),
            sql: select_top("*", &t, 100),
        }),
    }

    out.push(Suggestion {
        title: "Exact row count".into(),
        sql: format!("SELECT count(*)\nFROM {t};"),
    });

    // Outgoing foreign keys: join to the referenced table.
    let mut taken = vec![a.clone()];
    for fk in schema.foreign_keys.iter().filter(|f| f.from_schema == rel.schema && f.from_table == rel.name) {
        let ta = alias_for(&fk.to_table, &taken);
        taken.push(ta.clone());
        let on = fk.from_columns.iter().zip(&fk.to_columns)
            .map(|(f, to)| format!("{ta}.{} = {a}.{}", id(to), id(f)))
            .collect::<Vec<_>>()
            .join(" AND ");
        let label_col = schema
            .find(Some(&fk.to_schema), &fk.to_table)
            .and_then(|r| r.columns.iter().find(|c| is_text(c) && !is_key_like(&c.name)))
            .map(|c| format!(", {ta}.{}", id(&c.name)))
            .unwrap_or_default();
        out.push(Suggestion {
            title: format!("Join {} via {}", fk.to_table, fk.from_columns.join(", ")),
            sql: select_top(
                &format!("{a}.*{label_col}"),
                &format!("{t} {a}\nJOIN {} {ta} ON {on}", qualified(&fk.to_schema, &fk.to_table)),
                100,
            ),
        });
    }

    // Incoming foreign keys: how many children each row has.
    for fk in schema.foreign_keys.iter().filter(|f| f.to_schema == rel.schema && f.to_table == rel.name) {
        if fk.from_schema == rel.schema && fk.from_table == rel.name {
            continue;
        }
        let ca = alias_for(&fk.from_table, &taken);
        taken.push(ca.clone());
        let on = fk.to_columns.iter().zip(&fk.from_columns)
            .map(|(to, f)| format!("{ca}.{} = {a}.{}", id(f), id(to)))
            .collect::<Vec<_>>()
            .join(" AND ");
        let keys = fk.to_columns.iter().map(|c| format!("{a}.{}", id(c))).collect::<Vec<_>>().join(", ");
        // count(child.fk_col) counts matching children (NULL when none) and is
        // valid in every dialect, unlike Postgres' count(alias.*).
        let counted = format!("{ca}.{}", id(&fk.from_columns[0]));
        out.push(Suggestion {
            title: format!("Count {} per row", fk.from_table),
            sql: select_top(
                &format!("{keys}, count({counted}) AS {}", id(&format!("{}_count", fk.from_table))),
                &format!(
                    "{t} {a}\nLEFT JOIN {} {ca} ON {on}\nGROUP BY {keys}\nORDER BY {} DESC",
                    qualified(&fk.from_schema, &fk.from_table),
                    id(&format!("{}_count", fk.from_table)),
                ),
                100,
            ),
        });
    }

    // Per-day counts on the time column.
    if let Some(tc) = time {
        let day = match dialect() {
            Dialect::Mysql => format!("DATE({})", id(&tc.name)),
            Dialect::Mssql => format!("CAST({} AS date)", id(&tc.name)),
            _ => format!("date_trunc('day', {})", id(&tc.name)),
        };
        out.push(Suggestion {
            title: format!("Rows per day ({})", tc.name),
            // T-SQL can't GROUP BY / ORDER BY ordinal positions.
            sql: if mssql() {
                select_top(&format!("{day} AS day, count(*) AS n"), &format!("{t}\nGROUP BY {day}\nORDER BY day DESC"), 60)
            } else {
                format!("SELECT {day} AS day, count(*)\nFROM {t}\nGROUP BY 1\nORDER BY 1 DESC\nLIMIT 60;")
            },
        });
    }

    // Category breakdowns on text columns that look like enums.
    for c in cols.iter().filter(|c| is_text(c) && !is_key_like(&c.name)).filter(|c| {
        let n = c.name.as_str();
        ["status", "state", "type", "kind", "country", "category", "currency", "role", "plan", "tier"]
            .iter()
            .any(|k| n == *k || n.ends_with(&format!("_{k}")))
    }) {
        out.push(Suggestion {
            title: format!("Breakdown by {}", c.name),
            sql: if mssql() {
                format!("SELECT {c}, count(*) AS n\nFROM {t}\nGROUP BY {c}\nORDER BY n DESC;", c = id(&c.name))
            } else {
                format!("SELECT {c}, count(*)\nFROM {t}\nGROUP BY 1\nORDER BY 2 DESC;", c = id(&c.name))
            },
        });
    }

    // Stats for numeric measure columns.
    let measures: Vec<_> = cols.iter().filter(|c| is_numeric(c) && !is_key_like(&c.name)).take(3).collect();
    if !measures.is_empty() {
        let exprs = measures
            .iter()
            .map(|c| {
                let n = id(&c.name);
                let avg = if dialect() == Dialect::Mysql {
                    format!("round(avg({n}), 2)")
                } else if mssql() {
                    format!("CAST(avg(CAST({n} AS decimal(20,2))) AS decimal(20,2))")
                } else {
                    format!("avg({n})::numeric(20,2)")
                };
                format!("  min({n}) AS {}, {avg} AS {}, max({n}) AS {}", id(&format!("min_{}", c.name)), id(&format!("avg_{}", c.name)), id(&format!("max_{}", c.name)))
            })
            .collect::<Vec<_>>()
            .join(",\n");
        out.push(Suggestion {
            title: format!(
                "Min / avg / max of {}",
                measures.iter().map(|c| c.name.as_str()).collect::<Vec<_>>().join(", ")
            ),
            sql: format!("SELECT\n{exprs}\nFROM {t};"),
        });
    }

    // JSON: key frequency, and a filter on the most common scalar key.
    for c in cols.iter().filter(|c| c.is_json()) {
        let col = id(&c.name);
        let mysql = dialect() == Dialect::Mysql;
        let keys_sql = if mssql() {
            format!("SELECT k.[key], count(*) AS n\nFROM {t}\nCROSS APPLY OPENJSON({col}) AS k\nWHERE ISJSON({col}) = 1\nGROUP BY k.[key]\nORDER BY n DESC;")
        } else if mysql {
            format!(
                "SELECT k.key_name AS `key`, count(*)\nFROM {t},\n  JSON_TABLE(JSON_KEYS({col}), '$[*]' COLUMNS (key_name VARCHAR(255) PATH '$')) AS k\nGROUP BY 1\nORDER BY 2 DESC;"
            )
        } else {
            let each = if c.data_type == "jsonb" { "jsonb_object_keys" } else { "json_object_keys" };
            format!("SELECT k AS key, count(*)\nFROM {t}, {each}({col}) AS k\nGROUP BY 1\nORDER BY 2 DESC;")
        };
        out.push(Suggestion { title: format!("Keys used in {}", c.name), sql: keys_sql });
        let shape = schema.json.get(&(rel.schema.clone(), rel.name.clone(), c.name.clone()));
        if let Some((key, _)) = shape.and_then(|s| {
            s.keys
                .iter()
                .filter(|(_, k)| k.keys.is_empty() && k.items.is_none())
                // Most common key; strings beat numbers (better categories),
                // and ties go to the earliest key so the pick is stable.
                .min_by(|(ka, a), (kb, b)| {
                    s.presence(kb)
                        .total_cmp(&s.presence(ka))
                        .then(b.is_string().cmp(&a.is_string()))
                        .then(ka.cmp(kb))
                })
        }) {
            let lit = if mysql {
                format!("'$.\"{}\"'", key.replace('\'', "''").replace('"', "\\\""))
            } else {
                format!("'{}'", key.replace('\'', "''"))
            };
            if mssql() {
                let path = format!("'$.\"{}\"'", key.replace('\'', "''").replace('"', "\\\""));
                let expr = format!("JSON_VALUE({col}, {path})");
                out.push(Suggestion {
                    title: format!("Breakdown by {}.{key}", c.name),
                    sql: format!("SELECT {expr} AS {}, count(*) AS n\nFROM {t}\nGROUP BY {expr}\nORDER BY n DESC;", id(key)),
                });
                continue;
            }
            out.push(Suggestion {
                title: format!("Breakdown by {}->>{lit}", c.name),
                sql: format!("SELECT {col}->>{lit} AS {}, count(*)\nFROM {t}\nGROUP BY 1\nORDER BY 2 DESC;", id(key)),
            });
        }
    }

    out
}

/// Fingerprint of everything `suggest` looks at for `rel`, so a cached list is
/// dropped as soon as the table, its foreign keys, or its JSON keys change.
fn fingerprint(rel: &Relation, schema: &Schema) -> String {
    let mut h = DefaultHasher::new();
    for c in &rel.columns {
        (&c.name, &c.data_type, c.has_default, c.not_null).hash(&mut h);
    }
    schema.primary_keys.get(&(rel.schema.clone(), rel.name.clone())).hash(&mut h);
    for fk in schema.foreign_keys.iter().filter(|f| {
        (f.from_schema == rel.schema && f.from_table == rel.name) || (f.to_schema == rel.schema && f.to_table == rel.name)
    }) {
        (&fk.from_schema, &fk.from_table, &fk.from_columns, &fk.to_schema, &fk.to_table, &fk.to_columns).hash(&mut h);
    }
    for c in rel.columns.iter().filter(|c| c.is_json()) {
        if let Some(s) = schema.json.get(&(rel.schema.clone(), rel.name.clone(), c.name.clone())) {
            s.keys.keys().collect::<Vec<_>>().hash(&mut h);
        }
    }
    schema.sf_children.get(&rel.name).hash(&mut h);
    format!("{:016x}", h.finish())
}

#[derive(Default, Serialize, Deserialize)]
struct CacheFile {
    /// "schema.table" -> entry
    tables: BTreeMap<String, CacheEntry>,
}

#[derive(Serialize, Deserialize)]
struct CacheEntry {
    fingerprint: String,
    suggestions: Vec<Suggestion>,
}

/// On-disk cache, one JSON file per connection under
/// `<config dir>/pg-blue/suggestions/`.
pub struct SuggestionCache {
    path: Option<PathBuf>,
    file: CacheFile,
}

impl SuggestionCache {
    /// `connection` is a display label (no password); it is hashed into the file name.
    pub fn open(connection: &str) -> Self {
        let mut h = DefaultHasher::new();
        connection.hash(&mut h);
        let path = dirs::config_dir().map(|d| {
            d.join("pg-blue").join("suggestions").join(format!("{:016x}.json", h.finish()))
        });
        let file = path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Self { path, file }
    }

    /// Cached suggestions when still valid, otherwise freshly built and saved.
    /// Returns (suggestions, came_from_cache).
    pub fn get(&mut self, rel: &Relation, schema: &Schema) -> (Vec<Suggestion>, bool) {
        let key = format!("{}.{}", rel.schema, rel.name);
        let fp = fingerprint(rel, schema);
        if let Some(e) = self.file.tables.get(&key).filter(|e| e.fingerprint == fp) {
            return (e.suggestions.clone(), true);
        }
        let suggestions = suggest(rel, schema);
        self.file.tables.insert(key, CacheEntry { fingerprint: fp, suggestions: suggestions.clone() });
        self.save();
        (suggestions, false)
    }

    /// Drops the cached entry for one table.
    pub fn forget(&mut self, rel: &Relation) {
        self.file.tables.remove(&format!("{}.{}", rel.schema, rel.name));
    }

    pub fn clear(&mut self) {
        self.file.tables.clear();
        self.save();
    }

    fn save(&self) {
        let Some(path) = &self.path else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_string_pretty(&self.file) {
            let _ = std::fs::write(path, json);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{ForeignKey, RelKind};

    fn col(name: &str, ty: &str) -> ColumnInfo {
        ColumnInfo { name: name.into(), data_type: ty.into(), ..Default::default() }
    }

    fn schema() -> Schema {
        let mut s = Schema::default();
        let rel = |name: &str, columns: Vec<ColumnInfo>| Relation {
            schema: "public".into(),
            name: name.into(),
            kind: RelKind::Table,
            columns,
            estimated_rows: 0,
        };
        s.schemas.insert(
            "public".into(),
            vec![
                rel("customers", vec![col("id", "integer"), col("email", "text"), col("country", "text")]),
                rel(
                    "orders",
                    vec![
                        col("id", "bigint"),
                        col("customer_id", "integer"),
                        col("status", "text"),
                        col("total_cents", "integer"),
                        col("placed_at", "timestamp with time zone"),
                    ],
                ),
            ],
        );
        s.foreign_keys.push(ForeignKey {
            from_schema: "public".into(),
            from_table: "orders".into(),
            from_columns: vec!["customer_id".into()],
            to_schema: "public".into(),
            to_table: "customers".into(),
            to_columns: vec!["id".into()],
        });
        s
    }

    #[test]
    fn orders_suggestions() {
        let s = schema();
        let orders = s.find(None, "orders").unwrap();
        let got = suggest(orders, &s);
        let titles: Vec<_> = got.iter().map(|g| g.title.as_str()).collect();
        assert_eq!(titles[0], "Latest rows by placed_at");
        assert!(titles.contains(&"Join customers via customer_id"));
        assert!(titles.contains(&"Breakdown by status"));
        assert!(titles.contains(&"Rows per day (placed_at)"));
        let join = got.iter().find(|g| g.title.starts_with("Join")).unwrap();
        assert_eq!(
            join.sql,
            "SELECT o.*, c.email\nFROM orders o\nJOIN customers c ON c.id = o.customer_id\nLIMIT 100;"
        );
    }

    #[test]
    fn customers_get_child_counts() {
        let s = schema();
        let got = suggest(s.find(None, "customers").unwrap(), &s);
        let count = got.iter().find(|g| g.title == "Count orders per row").unwrap();
        assert!(count.sql.contains("LEFT JOIN orders o ON o.customer_id = c.id"));
        assert!(got.iter().any(|g| g.title == "Breakdown by country"));
    }

    #[test]
    fn write_boilerplate_uses_primary_key() {
        let mut s = schema();
        s.primary_keys.insert(("public".into(), "orders".into()), vec!["id".into()]);
        {
            let orders = &mut s.schemas.get_mut("public").unwrap()[1];
            for c in &mut orders.columns {
                c.has_default = matches!(c.name.as_str(), "id" | "status" | "placed_at");
                c.not_null = true;
            }
        }
        let got = suggest(s.find(None, "orders").unwrap(), &s);
        let insert = got.iter().find(|g| g.title == "Insert a row").unwrap();
        assert_eq!(
            insert.sql,
            "INSERT INTO orders (customer_id, total_cents)\nVALUES (\n  0,             -- customer_id (required)\n  0              -- total_cents (required)\n)\nRETURNING id;\n-- Left out (have defaults): status, placed_at"
        );
        let update = got.iter().find(|g| g.title.starts_with("Update")).unwrap();
        assert!(update.sql.contains("WHERE id = 0"));
        assert!(update.sql.contains("  status = 'status'"));
        assert!(!update.sql.contains("  id ="));
        let delete = got.iter().find(|g| g.title.starts_with("Delete")).unwrap();
        assert!(delete.sql.starts_with("BEGIN;\nDELETE FROM orders\nWHERE id = 0"));
    }

    #[test]
    fn soql_suggestions_are_read_only() {
        let mut s = Schema { dialect: Dialect::Soql, default_schema: "sobjects".into(), ..Default::default() };
        s.schemas.insert(
            "sobjects".into(),
            vec![Relation {
                schema: "sobjects".into(),
                name: "Account".into(),
                kind: crate::db::RelKind::Table,
                columns: vec![
                    col("Id", "id"),
                    col("Name", "string"),
                    col("Industry", "picklist"),
                    col("AnnualRevenue", "currency"),
                    col("OwnerId", "reference"),
                    col("CreatedDate", "datetime"),
                ],
                estimated_rows: 10,
            }],
        );
        s.sf_parents.insert(("account".into(), "owner".into()), ("Owner".into(), "User".into()));
        s.sf_children.insert("Account".into(), vec![("Contacts".into(), "Contact".into())]);
        let out = suggest(s.find(None, "Account").unwrap(), &s);
        assert!(out.len() >= 6, "{out:#?}");
        for q in &out {
            assert!(q.sql.starts_with("SELECT"), "{}: {}", q.title, q.sql);
            assert!(crate::db::salesforce::read_only_statements(&q.sql).is_ok());
        }
        assert!(out.iter().any(|q| q.sql.contains("Owner.Name")));
        assert!(out.iter().any(|q| q.sql.contains("(SELECT Id FROM Contacts LIMIT 5)")));
        assert!(out.iter().any(|q| q.sql.contains("GROUP BY Industry")));
    }

    #[test]
    fn fingerprint_changes_with_columns() {
        let mut s = schema();
        let before = fingerprint(s.find(None, "orders").unwrap(), &s);
        s.schemas.get_mut("public").unwrap()[1].columns.push(col("notes", "text"));
        assert_ne!(before, fingerprint(s.find(None, "orders").unwrap(), &s));
    }
}

#[cfg(test)]
mod live {
    /// `PGBLUE_LIVE_URL=postgres://... cargo test live_suggestions -- --ignored --nocapture`
    /// prints every suggestion for every table, then runs each with EXPLAIN.
    #[test]
    #[ignore]
    fn live_suggestions() {
        let url = std::env::var("PGBLUE_LIVE_URL").expect("PGBLUE_LIVE_URL");
        let kind = crate::config::DbKind::from_url(&url).unwrap_or_default();
        let cfg = crate::config::ConnectionConfig { url, kind, ..Default::default() };
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let db = crate::db::Db::connect(cfg).await.unwrap();
            let mut schema = db.load_schema().await.unwrap();
            schema.json = db.load_json_shapes(schema.json_columns()).await;
            let mut failures = 0;
            for rel in schema.relations() {
                for s in super::suggest(rel, &schema) {
                    // Write templates: EXPLAIN just the DML statement (planning
                    // checks names and types without changing any rows).
                    // EXPLAIN each statement (planning checks names and types
                    // without changing rows). Transaction control and pure
                    // SELECT LAST_INSERT_ID() lines are skipped.
                    let cleaned: String = s
                        .sql
                        .lines()
                        .filter(|l| !l.trim_start().starts_with("--"))
                        .map(|l| l.split(" --").next().unwrap_or(l))
                        .collect::<Vec<_>>()
                        .join("\n");
                    let mut res: anyhow::Result<()> = Ok(());
                    if schema.dialect == crate::db::Dialect::Mssql {
                        // T-SQL has no EXPLAIN: NOEXEC compiles the batch without running it.
                        let body: String = cleaned
                            .split(';')
                            .map(str::trim)
                            .filter(|s| !s.is_empty() && !matches!(s.to_uppercase().as_str(), "BEGIN TRAN" | "COMMIT" | "ROLLBACK"))
                            .map(|s| format!("{s};"))
                            .collect::<Vec<_>>()
                            .join("\n");
                        res = db.run(&format!("SET NOEXEC ON;\n{body}\nSET NOEXEC OFF;")).await.map(|_| ());
                        let _ = db.run("SET NOEXEC OFF").await;
                        let ok = res.is_ok();
                        if !ok {
                            failures += 1;
                        }
                        println!("{} {}.{} :: {}{}", if ok { "OK  " } else { "FAIL" }, rel.schema, rel.name, s.title,
                            res.err().map(|e| format!("\n     {e:#}\n{}", s.sql)).unwrap_or_default());
                        continue;
                    }
                    for stmt in cleaned.split(';').map(str::trim).filter(|s| !s.is_empty()) {
                        let upper = stmt.to_uppercase();
                        if matches!(upper.as_str(), "BEGIN" | "START TRANSACTION" | "COMMIT" | "ROLLBACK")
                            || upper.starts_with("SELECT LAST_INSERT_ID")
                        {
                            continue;
                        }
                        if let Err(e) = db.run(&format!("EXPLAIN {stmt}")).await {
                            res = Err(e);
                            break;
                        }
                    }
                    let ok = res.is_ok();
                    if !ok {
                        failures += 1;
                    }
                    println!("{} {}.{} :: {}{}", if ok { "OK  " } else { "FAIL" }, rel.schema, rel.name, s.title,
                        res.err().map(|e| format!("\n     {e:#}\n{}", s.sql)).unwrap_or_default());
                }
            }
            assert_eq!(failures, 0);
        });
    }
}
