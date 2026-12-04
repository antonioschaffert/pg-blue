//! Schema-aware SQL completion: tables, columns (resolving aliases from the
//! FROM/JOIN clauses of the buffer), `schema.` and `alias.` prefixes, keywords
//! and common functions.

use std::{cell::RefCell, collections::HashMap, rc::Rc};

use anyhow::Result;
use gpui_kit::component::input::{CompletionProvider, Rope, RopeExt as _};
use gpui_kit::{App, Task, Window};
use lsp_types::{
    CompletionContext, CompletionItem, CompletionItemKind, CompletionResponse, CompletionTextEdit,
    Range as LspRange, TextEdit,
};

use crate::db::{RelKind, Relation, Schema};

pub type SharedSchema = Rc<RefCell<Schema>>;

pub struct SqlCompletion {
    pub schema: SharedSchema,
}

const KEYWORDS: &[&str] = &[
    "SELECT", "FROM", "WHERE", "AND", "OR", "NOT", "NULL", "IS", "IN", "EXISTS", "BETWEEN",
    "LIKE", "ILIKE", "JOIN", "LEFT JOIN", "RIGHT JOIN", "INNER JOIN", "FULL JOIN", "CROSS JOIN",
    "ON", "USING", "GROUP BY", "ORDER BY", "HAVING", "LIMIT", "OFFSET", "AS", "DISTINCT",
    "UNION", "UNION ALL", "INTERSECT", "EXCEPT", "INSERT INTO", "VALUES", "UPDATE", "SET",
    "DELETE FROM", "RETURNING", "CREATE TABLE", "CREATE INDEX", "ALTER TABLE", "DROP TABLE",
    "TRUNCATE", "WITH", "CASE", "WHEN", "THEN", "ELSE", "END", "ASC", "DESC", "NULLS FIRST",
    "NULLS LAST", "TRUE", "FALSE", "BEGIN", "COMMIT", "ROLLBACK", "EXPLAIN", "EXPLAIN ANALYZE",
    "ON CONFLICT", "DO NOTHING", "DO UPDATE", "PRIMARY KEY", "REFERENCES", "DEFAULT",
    "INTERVAL", "LATERAL", "FILTER", "OVER", "PARTITION BY", "WINDOW",
];

const FUNCTIONS: &[&str] = &[
    "count", "sum", "avg", "min", "max", "coalesce", "nullif", "now", "current_date",
    "date_trunc", "extract", "to_char", "to_timestamp", "lower", "upper", "length", "trim",
    "substring", "concat", "string_agg", "array_agg", "jsonb_build_object", "json_agg",
    "jsonb_agg", "row_number", "rank", "dense_rank", "lag", "lead", "generate_series",
    "greatest", "least", "round", "floor", "ceil", "abs", "cast", "pg_size_pretty",
    "pg_total_relation_size",
];

/// Keywords after which a relation name is expected.
const RELATION_CONTEXT: &[&str] = &["from", "join", "into", "update", "table", "truncate"];

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// Splits SQL into lowercase identifier/keyword tokens, skipping strings and
/// comments. Quoted identifiers keep their exact (case-sensitive) name.
fn tokens(sql: &str) -> Vec<String> {
    let mut out = Vec::new();
    let chars: Vec<char> = sql.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '-' && chars.get(i + 1) == Some(&'-') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i += 2;
        } else if c == '\'' {
            i += 1;
            while i < chars.len() && chars[i] != '\'' {
                i += 1;
            }
            i += 1;
        } else if c == '"' {
            let start = i + 1;
            i += 1;
            while i < chars.len() && chars[i] != '"' {
                i += 1;
            }
            out.push(chars[start..i.min(chars.len())].iter().collect());
            i += 1;
        } else if is_ident_char(c) {
            let start = i;
            while i < chars.len() && is_ident_char(chars[i]) {
                i += 1;
            }
            out.push(chars[start..i].iter().collect::<String>().to_lowercase());
        } else if c == '.' || c == ',' || c == '(' || c == ')' || c == ';' {
            out.push(c.to_string());
            i += 1;
        } else {
            i += 1;
        }
    }
    out
}

/// Maps aliases and bare table names referenced in FROM/JOIN/UPDATE/INTO to
/// relations.
fn referenced_relations<'a>(sql: &str, schema: &'a Schema) -> HashMap<String, &'a Relation> {
    let toks = tokens(sql);
    let mut map = HashMap::new();
    let mut i = 0;
    while i < toks.len() {
        if RELATION_CONTEXT.contains(&toks[i].as_str()) || toks[i] == "," {
            let mut j = i + 1;
            let Some(first) = toks.get(j) else { break };
            let (schema_name, rel_name) = if toks.get(j + 1).map(String::as_str) == Some(".") {
                j += 2;
                (Some(first.as_str()), toks.get(j).map(String::as_str))
            } else {
                (None, Some(first.as_str()))
            };
            if let Some(rel) = rel_name.and_then(|n| schema.find(schema_name, n)) {
                map.insert(rel.name.to_lowercase(), rel);
                j += 1;
                if toks.get(j).map(String::as_str) == Some("as") {
                    j += 1;
                }
                if let Some(alias) = toks.get(j) {
                    let reserved = [
                        "where", "join", "left", "right", "inner", "full", "cross", "on",
                        "using", "group", "order", "limit", "set", "values", "returning",
                        "natural", "union", "having", "offset", "window", "lateral",
                    ];
                    if alias.chars().all(is_ident_char) && !reserved.contains(&alias.as_str()) {
                        map.insert(alias.clone(), rel);
                    }
                }
            }
        }
        i += 1;
    }
    map
}

fn match_case(word: &str, typed: &str) -> String {
    if typed.chars().any(|c| c.is_uppercase()) || typed.is_empty() {
        word.to_string()
    } else {
        word.to_lowercase()
    }
}

fn needs_quotes(ident: &str) -> bool {
    ident.is_empty()
        || ident.chars().next().is_some_and(|c| c.is_ascii_digit())
        || !ident
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

fn ident(name: &str) -> String {
    if needs_quotes(name) {
        crate::db::quote_ident(name)
    } else {
        name.to_string()
    }
}

struct Candidate {
    label: String,
    insert: String,
    kind: CompletionItemKind,
    detail: Option<String>,
    rank: u8,
}

/// Returns the completion candidates for the cursor position, as
/// (replace_start_offset, candidates).
fn candidates(sql: &str, offset: usize, schema: &Schema) -> (usize, Vec<Candidate>) {
    let before = &sql[..offset];
    // The word being typed (no dots).
    let word_start = before
        .char_indices()
        .rev()
        .find(|(_, c)| !(is_ident_char(*c) || *c == '"'))
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    let typed = before[word_start..].trim_start_matches('"');
    let typed_lc = typed.to_lowercase();

    // Qualifier before a dot: `alias.`, `schema.`, or `schema.table.`.
    let qualifier = before[..word_start].strip_suffix('.').map(|q| {
        let start = q
            .char_indices()
            .rev()
            .find(|(_, c)| !(is_ident_char(*c) || *c == '"'))
            .map(|(i, c)| i + c.len_utf8())
            .unwrap_or(0);
        q[start..].trim_matches('"').to_string()
    });

    let mut out = Vec::new();
    let refs = referenced_relations(sql, schema);

    if let Some(q) = qualifier {
        let q_lc = q.to_lowercase();
        if let Some(rel) = refs
            .get(&q_lc)
            .copied()
            .or_else(|| schema.find(None, &q))
        {
            for c in &rel.columns {
                out.push(Candidate {
                    label: c.name.clone(),
                    insert: ident(&c.name),
                    kind: CompletionItemKind::FIELD,
                    detail: Some(c.data_type.clone()),
                    rank: 0,
                });
            }
        }
        if let Some((_, rels)) = schema.schemas.iter().find(|(s, _)| s.to_lowercase() == q_lc) {
            for r in rels {
                out.push(relation_candidate(r, false, 0));
            }
        }
        return (word_start, filter(out, &typed_lc));
    }

    let prev_kw = tokens(&before[..word_start])
        .into_iter()
        .rev()
        .find(|t| t.chars().all(is_ident_char))
        .unwrap_or_default();
    let wants_relation = RELATION_CONTEXT.contains(&prev_kw.as_str());

    if !wants_relation {
        let mut seen = std::collections::HashSet::new();
        for rel in refs.values() {
            if !seen.insert((rel.schema.clone(), rel.name.clone())) {
                continue;
            }
            for c in &rel.columns {
                out.push(Candidate {
                    label: c.name.clone(),
                    insert: ident(&c.name),
                    kind: CompletionItemKind::FIELD,
                    detail: Some(format!("{} · {}", c.data_type, rel.name)),
                    rank: 0,
                });
            }
        }
    }
    for r in schema.relations() {
        out.push(relation_candidate(r, r.schema != "public", if wants_relation { 0 } else { 1 }));
    }
    if wants_relation {
        for s in schema.schemas.keys() {
            out.push(Candidate {
                label: s.clone(),
                insert: ident(s),
                kind: CompletionItemKind::MODULE,
                detail: Some("schema".into()),
                rank: 1,
            });
        }
    } else {
        for kw in KEYWORDS {
            out.push(Candidate {
                label: kw.to_string(),
                insert: match_case(kw, typed),
                kind: CompletionItemKind::KEYWORD,
                detail: None,
                rank: 2,
            });
        }
        for f in FUNCTIONS {
            out.push(Candidate {
                label: format!("{f}()"),
                insert: format!("{f}("),
                kind: CompletionItemKind::FUNCTION,
                detail: None,
                rank: 3,
            });
        }
    }
    (word_start, filter(out, &typed_lc))
}

fn relation_candidate(r: &Relation, qualified: bool, rank: u8) -> Candidate {
    let insert = if qualified {
        format!("{}.{}", ident(&r.schema), ident(&r.name))
    } else {
        ident(&r.name)
    };
    let kind_label = match r.kind {
        RelKind::Table => "table",
        RelKind::View => "view",
        RelKind::MaterializedView => "materialized view",
        RelKind::Foreign => "foreign table",
    };
    Candidate {
        label: if qualified {
            format!("{}.{}", r.schema, r.name)
        } else {
            r.name.clone()
        },
        insert,
        kind: if r.kind == RelKind::Table {
            CompletionItemKind::STRUCT
        } else {
            CompletionItemKind::INTERFACE
        },
        detail: Some(kind_label.into()),
        rank,
    }
}

fn filter(mut items: Vec<Candidate>, typed_lc: &str) -> Vec<Candidate> {
    if !typed_lc.is_empty() {
        items.retain(|c| {
            let l = c.label.to_lowercase();
            l.starts_with(typed_lc)
                || l.rsplit('.').next().is_some_and(|n| n.starts_with(typed_lc))
                || (typed_lc.len() >= 3 && l.contains(typed_lc))
        });
    }
    items.sort_by(|a, b| {
        let ap = !a.label.to_lowercase().starts_with(typed_lc);
        let bp = !b.label.to_lowercase().starts_with(typed_lc);
        (a.rank, ap, a.label.len(), &a.label).cmp(&(b.rank, bp, b.label.len(), &b.label))
    });
    items.dedup_by(|a, b| a.label == b.label && a.insert == b.insert);
    items.truncate(150);
    items
}

impl CompletionProvider for SqlCompletion {
    fn completions(
        &self,
        text: &Rope,
        offset: usize,
        _trigger: CompletionContext,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Task<Result<CompletionResponse>> {
        let sql = text.to_string();
        let offset = offset.min(sql.len());
        if !sql.is_char_boundary(offset) {
            return Task::ready(Ok(CompletionResponse::Array(vec![])));
        }
        let schema = self.schema.borrow();
        let (start, cands) = candidates(&sql, offset, &schema);
        let range = LspRange {
            start: text.offset_to_position(start),
            end: text.offset_to_position(offset),
        };
        let items = cands
            .into_iter()
            .map(|c| CompletionItem {
                label: c.label,
                kind: Some(c.kind),
                detail: c.detail,
                text_edit: Some(CompletionTextEdit::Edit(TextEdit {
                    range,
                    new_text: c.insert,
                })),
                ..Default::default()
            })
            .collect();
        Task::ready(Ok(CompletionResponse::Array(items)))
    }

    fn is_completion_trigger(&self, _offset: usize, new_text: &str, _cx: &mut App) -> bool {
        let mut chars = new_text.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) => is_ident_char(c) || c == '.',
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{ColumnInfo, RelKind, Relation};

    fn schema() -> Schema {
        let mut s = Schema::default();
        let rel = |schema: &str, name: &str, cols: &[&str]| Relation {
            schema: schema.into(),
            name: name.into(),
            kind: RelKind::Table,
            columns: cols
                .iter()
                .map(|c| ColumnInfo {
                    name: c.to_string(),
                    data_type: "text".into(),
                })
                .collect(),
            estimated_rows: 0,
        };
        s.schemas.insert(
            "public".into(),
            vec![
                rel("public", "customers", &["id", "email", "full_name"]),
                rel("public", "orders", &["id", "customer_id", "status"]),
            ],
        );
        s.schemas.insert(
            "analytics".into(),
            vec![rel("analytics", "daily_revenue", &["day", "revenue_cents"])],
        );
        s
    }

    fn labels(sql: &str) -> Vec<String> {
        let offset = sql.find('|').unwrap();
        let sql = sql.replace('|', "");
        candidates(&sql, offset, &schema())
            .1
            .into_iter()
            .map(|c| c.label)
            .collect()
    }

    #[test]
    fn tables_after_from() {
        let l = labels("select * from cu|");
        assert_eq!(l.first().map(String::as_str), Some("customers"));
    }

    #[test]
    fn alias_columns() {
        let l = labels("select o.| from orders o join customers c on c.id = o.customer_id");
        assert_eq!(l, vec!["id", "status", "customer_id"]);
    }

    #[test]
    fn schema_qualified_tables() {
        let l = labels("select * from analytics.|");
        assert_eq!(l, vec!["daily_revenue"]);
    }

    #[test]
    fn columns_of_referenced_tables_rank_first() {
        let l = labels("select em| from customers");
        assert_eq!(l.first().map(String::as_str), Some("email"));
    }

    #[test]
    fn keywords_match_case() {
        let offset = "sel".len();
        let (_, c) = candidates("sel", offset, &schema());
        let select = c.iter().find(|c| c.label == "SELECT").unwrap();
        assert_eq!(select.insert, "select");
    }
}
