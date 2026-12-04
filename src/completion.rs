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
use crate::json_shape::JsonShape;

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

/// A relation referenced by a query, with the aliases it goes by.
pub struct QueryRelation {
    pub relation: Relation,
    pub aliases: Vec<String>,
}

/// Relations referenced in `sql`, in the order they first appear.
pub fn query_relations(sql: &str, schema: &Schema) -> Vec<QueryRelation> {
    let refs = referenced_relations(sql, schema);
    let mut out: Vec<QueryRelation> = Vec::new();
    for (key, rel) in refs {
        let alias = (key != rel.name.to_lowercase()).then_some(key);
        match out
            .iter_mut()
            .find(|q| q.relation.schema == rel.schema && q.relation.name == rel.name)
        {
            Some(q) => q.aliases.extend(alias),
            None => out.push(QueryRelation {
                relation: rel.clone(),
                aliases: alias.into_iter().collect(),
            }),
        }
    }
    let sql_lc = sql.to_lowercase();
    out.sort_by_key(|q| sql_lc.find(&q.relation.name.to_lowercase()).unwrap_or(usize::MAX));
    for q in &mut out {
        q.aliases.sort();
    }
    out
}

/// The identifier being typed at `offset` (empty if none).
pub fn word_at(sql: &str, offset: usize) -> String {
    let before = &sql[..offset.min(sql.len())];
    let start = before
        .char_indices()
        .rev()
        .take_while(|(_, c)| is_ident_char(*c))
        .last()
        .map(|(i, _)| i)
        .unwrap_or(before.len());
    before[start..].to_string()
}

/// Inserts `name` as an identifier, quoting it if needed.
pub fn quoted_ident(name: &str) -> String {
    ident(name)
}

fn match_case(word: &str, typed: &str) -> String {
    if typed.chars().any(|c| c.is_uppercase()) || typed.is_empty() {
        word.to_string()
    } else {
        word.to_lowercase()
    }
}

thread_local! {
    /// Dialect of the schema the current completion request is for. Completion
    /// and the tables pane run on the UI thread, one request at a time.
    static DIALECT: std::cell::Cell<crate::db::Dialect> = const { std::cell::Cell::new(crate::db::Dialect::Postgres) };
}

/// Runs `f` with identifiers quoted for `dialect`.
pub fn with_dialect<T>(dialect: crate::db::Dialect, f: impl FnOnce() -> T) -> T {
    let prev = DIALECT.with(|d| d.replace(dialect));
    let out = f();
    DIALECT.with(|d| d.set(prev));
    out
}

fn ident(name: &str) -> String {
    DIALECT.with(|d| d.get()).ident(name)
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
/// Keywords after which a bare space should pop up suggestions.
const SPACE_CONTEXT: &[&str] = &[
    "select", "where", "and", "or", "on", "by", "having", "set", "from", "join", "into", "update",
    "distinct", "returning", "when", "then", "else", "not",
];

#[cfg(test)]
fn candidates(sql: &str, offset: usize, schema: &Schema) -> (usize, Vec<Candidate>) {
    candidates_with(sql, offset, schema, false)
}

/// `auto`: the request came from typing a separator (`,`, `(`, space) rather
/// than a letter or Ctrl+Space. With nothing typed yet, only offer what fits
/// the spot (columns after `,`/`select`, tables after `from`) instead of every
/// keyword, and offer nothing at all after arbitrary whitespace.
fn candidates_with(sql: &str, offset: usize, schema: &Schema, auto: bool) -> (usize, Vec<Candidate>) {
    with_dialect(schema.dialect, || candidates_inner(sql, offset, schema, auto))
}

fn candidates_inner(sql: &str, offset: usize, schema: &Schema, auto: bool) -> (usize, Vec<Candidate>) {
    // `->` / `->>` key completion uses Postgres JSON syntax.
    let json = if schema.dialect.has_jsonb() { json_context(sql, offset) } else { None };
    if let Some(ctx) = json {
        let items = json_shape_at(&ctx, sql, schema)
            .map(|shape| json_candidates(&ctx, shape))
            .unwrap_or_default();
        return (ctx.arrow_start, items);
    }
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

    // What precedes the cursor once the typed word and whitespace are skipped.
    let prev_char = before[..word_start].trim_end().chars().last();
    let after_separator = matches!(prev_char, Some(',') | Some('('));
    let columns_only = auto && typed.is_empty();
    if columns_only {
        let prev_is_keyword = before[..word_start]
            .trim_end()
            .rsplit(|c: char| !is_ident_char(c))
            .next()
            .is_some_and(|w| SPACE_CONTEXT.contains(&w.to_lowercase().as_str()));
        if !after_separator && !prev_is_keyword {
            return (word_start, Vec::new());
        }
    }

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
    if columns_only && !wants_relation {
        // `select a, |` or `where |`: columns of the tables in the query.
        return (word_start, filter(out, &typed_lc));
    }
    for r in schema.relations() {
        out.push(relation_candidate(r, r.schema != schema.default_schema(), if wants_relation { 0 } else { 1 }));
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

/// A cursor positioned after a JSON key operator, e.g. `attributes->'dims'->'w|`.
#[derive(Debug, PartialEq)]
struct JsonContext {
    /// Qualifier before the column (`p` in `p.attributes`), if any.
    qualifier: Option<String>,
    column: String,
    /// Keys already navigated, outermost first.
    path: Vec<String>,
    /// Text of the key being typed, without the opening quote.
    typed: String,
    /// Byte offset where the replacement starts (the opening quote, if typed).
    start: usize,
    /// The key is already inside an open `'...` literal.
    quoted: bool,
    /// The closing quote right after the cursor (auto-inserted by the editor).
    closing_quote: bool,
    /// Offset of the `->`/`->>` right before the key, and whether it is `->>`.
    arrow_start: usize,
    text_arrow: bool,
}

fn skip_ws_back(s: &str, mut i: usize) -> usize {
    while i > 0 && s.as_bytes()[i - 1].is_ascii_whitespace() {
        i -= 1;
    }
    i
}

/// Parses an identifier ending at `end`, returning (start, name).
fn ident_back(s: &str, end: usize) -> Option<(usize, String)> {
    let b = s.as_bytes();
    if end > 0 && b[end - 1] == b'"' {
        let open = s[..end - 1].rfind('"')?;
        return Some((open, s[open + 1..end - 1].to_string()));
    }
    let start = s[..end]
        .char_indices()
        .rev()
        .take_while(|(_, c)| is_ident_char(*c))
        .last()
        .map(|(i, _)| i)?;
    Some((start, s[start..end].to_lowercase()))
}

/// Strips a trailing `->` / `->>` (not `#>`), returning the offset before it.
fn strip_arrow(s: &str, end: usize) -> Option<usize> {
    let e = skip_ws_back(s, end);
    let t = &s[..e];
    let t = t.strip_suffix("->>").or_else(|| t.strip_suffix("->"))?;
    if t.ends_with('#') || t.ends_with('-') {
        return None;
    }
    Some(t.len())
}

fn json_context(sql: &str, offset: usize) -> Option<JsonContext> {
    let before = &sql[..offset];
    // The key being typed: either `'partial` inside a literal or a bare prefix.
    let word_start = before
        .char_indices()
        .rev()
        .take_while(|(_, c)| *c != '\'' && !c.is_whitespace() && *c != '>')
        .last()
        .map(|(i, _)| i)
        .unwrap_or(offset);
    let quoted = word_start > 0 && before.as_bytes()[word_start - 1] == b'\'';
    let start = if quoted { word_start - 1 } else { word_start };
    let typed = before[word_start..].to_string();
    if !quoted && !typed.chars().all(is_ident_char) {
        return None;
    }

    // Walk back over `-> 'key'` segments to the column.
    let mut path = Vec::new();
    let arrow_start = strip_arrow(before, start)?;
    let text_arrow = before[arrow_start..start].trim_end().ends_with("->>");
    let mut end = arrow_start;
    loop {
        let e = skip_ws_back(before, end);
        let b = before.as_bytes();
        if e > 0 && b[e - 1] == b'\'' {
            let open = before[..e - 1].rfind('\'')?;
            path.push(before[open + 1..e - 1].replace("''", "'"));
            end = strip_arrow(before, open)?;
            continue;
        }
        if e > 0 && b[e - 1].is_ascii_digit() {
            // Array index: `-> 0`. Descend into the element shape.
            let digits = before[..e].trim_end_matches(|c: char| c.is_ascii_digit()).len();
            path.push("#".into());
            end = strip_arrow(before, digits)?;
            continue;
        }
        let (col_start, column) = ident_back(before, e)?;
        let qualifier = before[..col_start]
            .strip_suffix('.')
            .and_then(|q| ident_back(q, q.len()))
            .map(|(_, q)| q);
        path.reverse();
        let closing_quote = quoted && sql[offset..].starts_with('\'');
        return Some(JsonContext {
            qualifier,
            column,
            path,
            typed,
            start,
            quoted,
            closing_quote,
            arrow_start,
            text_arrow,
        });
    }
}

/// Resolves the JSON shape at `ctx.path` for the column the cursor refers to.
fn json_shape_at<'a>(ctx: &JsonContext, sql: &str, schema: &'a Schema) -> Option<&'a JsonShape> {
    let refs = referenced_relations(sql, schema);
    let rels: Vec<&Relation> = match &ctx.qualifier {
        Some(q) => refs.get(q).copied().or_else(|| schema.find(None, q)).into_iter().collect(),
        None => refs.values().copied().collect(),
    };
    let mut shape = rels.iter().find_map(|r| {
        let col = r.columns.iter().find(|c| c.name.to_lowercase() == ctx.column.to_lowercase())?;
        schema.json.get(&(r.schema.clone(), r.name.clone(), col.name.clone()))
    })?;
    for key in &ctx.path {
        shape = if key == "#" {
            shape.items.as_deref()?
        } else {
            shape.keys.get(key)?
        };
    }
    Some(shape)
}

fn json_candidates(ctx: &JsonContext, shape: &JsonShape) -> Vec<Candidate> {
    let typed_lc = ctx.typed.to_lowercase();
    let mut out: Vec<(f32, Candidate)> = shape
        .keys
        .iter()
        .filter(|(k, _)| typed_lc.is_empty() || k.to_lowercase().contains(&typed_lc))
        .map(|(k, child)| {
            let presence = shape.presence(k);
            let detail = if presence < 0.995 {
                format!("{} · {:.0}%", child.type_label(), presence * 100.0)
            } else {
                child.type_label()
            };
            let literal = format!("'{}'", k.replace('\'', "''"));
            let literal = if ctx.closing_quote { literal[..literal.len() - 1].to_string() } else { literal };
            let leaf = child.keys.is_empty() && child.items.is_none();
            // Leaves get `->>` so they compare as text (`->'color' = 'green'` is a
            // json parse error); objects and arrays keep `->` to keep navigating.
            let arrow = if leaf || ctx.text_arrow { "->>" } else { "->" };
            let insert = format!("{arrow}{literal}");
            let kind = if leaf { CompletionItemKind::PROPERTY } else { CompletionItemKind::STRUCT };
            let prefix = k.to_lowercase().starts_with(&typed_lc);
            (-presence - if prefix { 1.0 } else { 0.0 }, Candidate { label: k.clone(), insert, kind, detail: Some(detail), rank: 0 })
        })
        .collect();
    out.sort_by(|(a, ca), (b, cb)| a.total_cmp(b).then_with(|| ca.label.cmp(&cb.label)));
    out.into_iter().map(|(_, c)| c).take(150).collect()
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
        trigger: CompletionContext,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Task<Result<CompletionResponse>> {
        let sql = text.to_string();
        let offset = offset.min(sql.len());
        if !sql.is_char_boundary(offset) {
            return Task::ready(Ok(CompletionResponse::Array(vec![])));
        }
        let schema = self.schema.borrow();
        let typed_separator = trigger.trigger_kind == lsp_types::CompletionTriggerKind::TRIGGER_CHARACTER
            && sql[..offset].chars().last().is_some_and(|c| c == ',' || c == '(' || c.is_whitespace());
        let (start, cands) = candidates_with(&sql, offset, &schema, typed_separator);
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
            (Some(c), None) => {
                is_ident_char(c) || matches!(c, '.' | '>' | '\'' | ',' | '(' | ' ')
            }
            // The editor auto-closes quotes, inserting `''` in one edit.
            (Some('\''), Some('\'')) => chars.next().is_none(),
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
                    ..Default::default()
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
        s.schemas.get_mut("public").unwrap().push(Relation {
            schema: "public".into(),
            name: "products".into(),
            kind: RelKind::Table,
            columns: vec![
                ColumnInfo { name: "id".into(), data_type: "integer".into(), ..Default::default() },
                ColumnInfo { name: "attributes".into(), data_type: "jsonb".into(), ..Default::default() },
            ],
            estimated_rows: 0,
        });
        let mut shape = crate::json_shape::JsonShape::default();
        for doc in [
            r#"{"color":"red","weight":1,"dims":{"w":1,"h":2},"variants":[{"size":"S"}]}"#,
            r#"{"color":"blue","weight":2,"dims":{"w":3}}"#,
        ] {
            shape.add(&serde_json::from_str(doc).unwrap());
        }
        s.json.insert(("public".into(), "products".into(), "attributes".into()), shape);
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

    fn json(sql: &str) -> (usize, Vec<(String, String)>) {
        let offset = sql.find('|').unwrap();
        let sql = sql.replace('|', "");
        let (start, c) = candidates(&sql, offset, &schema());
        (start, c.into_iter().map(|c| (c.label, c.insert)).collect())
    }

    #[test]
    fn json_keys_after_arrow() {
        let (start, c) = json("select * from products where attributes->|");
        assert_eq!(start, "select * from products where attributes".len());
        // Keys present in every row come first; scalar leaves switch to `->>`.
        assert_eq!(c[0], ("color".into(), "->>'color'".into()));
        let dims = c.iter().find(|(l, _)| l == "dims").unwrap();
        assert_eq!(dims.1, "->'dims'");
        assert!(c.iter().any(|(l, _)| l == "variants"));
    }

    #[test]
    fn json_keys_inside_auto_closed_quote() {
        let (start, c) = json("select attributes->>'we|' from products");
        assert_eq!(start, "select attributes".len());
        assert_eq!(c, vec![("weight".into(), "->>'weight".into())]);
    }

    #[test]
    fn json_nested_paths_with_alias() {
        let (_, c) = json("select p.attributes->'dims'->| from products p");
        let labels: Vec<_> = c.iter().map(|(l, _)| l.as_str()).collect();
        assert_eq!(labels, vec!["w", "h"]);
        let (_, c) = json("select attributes->'variants'->0->>'|' from products");
        assert_eq!(c, vec![("size".into(), "->>'size".into())]);
    }

    #[test]
    fn plain_strings_are_not_json() {
        assert!(json_context("select * from products where name = 'ab", 39).is_none());
        let (_, c) = json("select * from products where attributes = 'x|'");
        assert!(c.is_empty());
    }

    fn auto_labels(sql: &str) -> Vec<String> {
        let offset = sql.find('|').unwrap();
        let sql = sql.replace('|', "");
        candidates_with(&sql, offset, &schema(), true).1.into_iter().map(|c| c.label).collect()
    }

    #[test]
    fn comma_offers_columns() {
        let l = auto_labels("select id,| from customers");
        assert_eq!(l, vec!["id", "email", "full_name"]);
        let l = auto_labels("select id, | from customers");
        assert_eq!(l, vec!["id", "email", "full_name"]);
    }

    #[test]
    fn space_after_keyword_only() {
        assert!(auto_labels("select * from customers where |").contains(&"email".to_string()));
        let tables = auto_labels("select * from |");
        assert!(tables.contains(&"customers".to_string()));
        assert!(!tables.iter().any(|t| t == "SELECT" || t.ends_with("()")), "only relations after FROM");
        assert!(auto_labels("select * from customers c |").is_empty());
        assert!(auto_labels("select email = |").is_empty());
    }

    #[test]
    fn query_relations_with_aliases() {
        let q = query_relations("select * from orders o join customers on true", &schema());
        let names: Vec<_> = q.iter().map(|q| (q.relation.name.as_str(), q.aliases.clone())).collect();
        assert_eq!(names, vec![("orders", vec!["o".to_string()]), ("customers", vec![])]);
    }

    #[test]
    fn keywords_match_case() {
        let offset = "sel".len();
        let (_, c) = candidates("sel", offset, &schema());
        let select = c.iter().find(|c| c.label == "SELECT").unwrap();
        assert_eq!(select.insert, "select");
    }
}
