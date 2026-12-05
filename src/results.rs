//! The virtualised results grid shared by table browsing and the SQL runner.

use std::rc::Rc;

use gpui_kit::component::{
    ActiveTheme as _,
    table::{Column, ColumnSort, TableDelegate, TableState},
};
use gpui_kit::*;
use gpui_kit::prelude::FluentBuilder as _;

use crate::db::ResultSet;

pub type SortHandler = Rc<dyn Fn(String, ColumnSort, &mut App)>;
/// Called with a status message after a row-menu action (e.g. "Copied row as JSON").
pub type StatusHandler = Rc<dyn Fn(String, &mut App)>;
pub type LoadMoreHandler = Rc<dyn Fn(&mut App)>;

/// Row-menu edit actions handled by an editable table tab.
#[derive(Clone, Copy, PartialEq)]
pub enum RowAction {
    EditCell,
    SetNull,
    DeleteRow,
    Revert,
    AddRow,
    /// Filter the table to rows where the selected column equals this cell.
    FilterEquals,
    FilterNotEquals,
}
pub type RowActionHandler = Rc<dyn Fn(RowAction, usize, Option<usize>, &mut App)>;

pub struct ResultsDelegate {
    pub set: ResultSet,
    widths: Vec<Pixels>,
    pub sort: Option<(String, ColumnSort)>,
    pub has_more: bool,
    pub loading_more: bool,
    pub on_sort: Option<SortHandler>,
    pub on_load_more: Option<LoadMoreHandler>,
    pub on_status: Option<StatusHandler>,
    /// Table name for "Copy as INSERT" (None for ad-hoc queries).
    pub insert_target: Option<String>,
    pub dialect: crate::db::Dialect,
    /// Staged edits shown in the grid (editable table tabs only).
    pub edits: crate::grid_edit::Edits,
    pub on_row_action: Option<RowActionHandler>,
    /// Table tabs: filter actions in the row menu.
    pub on_filter: Option<RowActionHandler>,
}

const MAX_CELL_CHARS: usize = 300;

impl ResultsDelegate {
    pub fn new() -> Self {
        Self {
            set: ResultSet::default(),
            widths: Vec::new(),
            sort: None,
            has_more: false,
            loading_more: false,
            on_sort: None,
            on_load_more: None,
            on_status: None,
            insert_target: None,
            dialect: crate::db::Dialect::Postgres,
            edits: Default::default(),
            on_row_action: None,
            on_filter: None,
        }
    }


    pub fn set_result(&mut self, set: ResultSet) {
        self.widths = estimate_widths(&set);
        self.set = set;
    }

    pub fn append_rows(&mut self, rows: Vec<Vec<Option<String>>>) {
        self.set.rows.extend(rows);
    }

    /// The value shown in the grid: a staged edit if there is one.
    pub fn value(&self, row: usize, col: usize) -> Option<&str> {
        if let Some(v) = self.edits.cells.get(&(row, col)) {
            return v.as_deref();
        }
        self.set.rows.get(row)?.get(col)?.as_deref()
    }
}

/// What "Copy …" in the row menu produces.
#[derive(Clone, Copy)]
pub enum CopyKind {
    Value,
    Json,
    Tsv,
    Insert,
    AllTsv,
}

impl CopyKind {
    fn message(self) -> &'static str {
        match self {
            CopyKind::Value => "Copied value",
            CopyKind::Json => "Copied row as JSON",
            CopyKind::Tsv => "Copied row as TSV",
            CopyKind::Insert => "Copied row as INSERT",
            CopyKind::AllTsv => "Copied all rows as TSV",
        }
    }
}

impl ResultsDelegate {
    /// Text for a row-menu copy action.
    pub fn copy_text(&self, row: usize, col: Option<usize>, kind: CopyKind) -> Option<String> {
        let r = self.set.rows.get(row)?;
        Some(match kind {
            CopyKind::Value => r.get(col?)?.clone().unwrap_or_else(|| "NULL".into()),
            CopyKind::Json => row_json(&self.set.columns, r).to_string(),
            CopyKind::Tsv => tsv_line(r),
            CopyKind::Insert => {
                let d = self.dialect;
                let table = self.insert_target.as_deref()?;
                let cols = self.set.columns.iter().map(|c| d.ident(c)).collect::<Vec<_>>().join(", ");
                let vals = r
                    .iter()
                    .map(|v| match v {
                        None => "NULL".to_string(),
                        Some(v) if !v.is_empty() && v.parse::<f64>().is_ok() && !v.starts_with('0') || v == "0" => v.clone(),
                        Some(v) => format!("'{}'", v.replace('\'', "''")),
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("INSERT INTO {table} ({cols}) VALUES ({vals});")
            }
            CopyKind::AllTsv => export_tsv(&self.set),
        })
    }
}

fn tsv_field(v: &Option<String>) -> String {
    match v {
        None => String::new(),
        Some(v) => v.replace(['\t', '\n', '\r'], " "),
    }
}

fn tsv_line(r: &[Option<String>]) -> String {
    r.iter().map(tsv_field).collect::<Vec<_>>().join("\t")
}

/// One row as a JSON object; numbers and booleans stay as text unless they
/// parse cleanly, NULL becomes null.
pub fn row_json(columns: &[String], r: &[Option<String>]) -> serde_json::Value {
    let mut m = serde_json::Map::new();
    for (c, v) in columns.iter().zip(r) {
        m.insert(
            c.clone(),
            match v {
                None => serde_json::Value::Null,
                Some(v) => serde_json::Value::String(v.clone()),
            },
        );
    }
    serde_json::Value::Object(m)
}

pub fn export_tsv(set: &ResultSet) -> String {
    let mut out = set.columns.join("\t");
    for r in &set.rows {
        out.push('\n');
        out.push_str(&tsv_line(r));
    }
    out
}

/// RFC 4180 CSV: fields with commas, quotes or newlines are quoted.
pub fn export_csv(set: &ResultSet) -> String {
    fn field(v: &str) -> String {
        if v.contains([',', '"', '\n', '\r']) { format!("\"{}\"", v.replace('"', "\"\"")) } else { v.to_string() }
    }
    let mut out = set.columns.iter().map(|c| field(c)).collect::<Vec<_>>().join(",");
    for r in &set.rows {
        out.push_str("\r\n");
        out.push_str(&r.iter().map(|v| v.as_deref().map(field).unwrap_or_default()).collect::<Vec<_>>().join(","));
    }
    out.push_str("\r\n");
    out
}

pub fn export_json(set: &ResultSet) -> String {
    let rows: Vec<serde_json::Value> = set.rows.iter().map(|r| row_json(&set.columns, r)).collect();
    serde_json::to_string_pretty(&rows).unwrap_or_default()
}

fn estimate_widths(set: &ResultSet) -> Vec<Pixels> {
    set.columns
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let sample = set
                .rows
                .iter()
                .take(200)
                .map(|r| {
                    r.get(i)
                        .and_then(|v| v.as_deref())
                        .map(|v| v.lines().next().unwrap_or("").chars().count())
                        .unwrap_or(4)
                })
                .max()
                .unwrap_or(0);
            let chars = sample.max(name.chars().count() + 2) as f32;
            px((chars * 7.5 + 24.).clamp(64., 420.))
        })
        .collect()
}

impl TableDelegate for ResultsDelegate {
    fn columns_count(&self, _: &App) -> usize {
        self.set.columns.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.set.rows.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        let name = self.set.columns[col_ix].clone();
        let mut col = Column::new(name.clone(), name.clone())
            .width(self.widths.get(col_ix).copied().unwrap_or(px(120.)));
        if self.on_sort.is_some() {
            col = match &self.sort {
                Some((c, ColumnSort::Ascending)) if *c == name => col.ascending(),
                Some((c, ColumnSort::Descending)) if *c == name => col.descending(),
                _ => col.sortable(),
            };
        }
        col
    }

    fn perform_sort(
        &mut self,
        col_ix: usize,
        sort: ColumnSort,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) {
        let Some(handler) = self.on_sort.clone() else { return };
        let name = self.set.columns[col_ix].clone();
        self.sort = match sort {
            ColumnSort::Default => None,
            s => Some((name.clone(), s)),
        };
        cx.defer(move |cx| handler(name, sort, cx));
    }

    fn context_menu(
        &mut self,
        row_ix: usize,
        menu: gpui_kit::component::menu::PopupMenu,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> gpui_kit::component::menu::PopupMenu {
        use gpui_kit::component::menu::PopupMenuItem;
        let entity = cx.entity().downgrade();
        let selected_col = cx.entity().read(cx).selected_col();
        let action = move |label: &'static str, kind: CopyKind| {
            let entity = entity.clone();
            PopupMenuItem::new(label).on_click(move |_, _, cx| {
                let Some(t) = entity.upgrade() else { return };
                let (text, handler) = {
                    let d = t.read(cx).delegate();
                    (d.copy_text(row_ix, selected_col, kind), d.on_status.clone())
                };
                if let Some(text) = text {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    if let Some(h) = handler {
                        h(kind.message().into(), cx);
                    }
                }
            })
        };
        let mut menu = menu;
        let selected_col = selected_col.or_else(|| cx.entity().read(cx).selected_cell().map(|(_, c)| c));
        if let (Some(handler), Some(_)) = (self.on_filter.clone(), selected_col) {
            let item = |label: &'static str, act: RowAction| {
                let h = handler.clone();
                PopupMenuItem::new(label).on_click(move |_, _, cx| h(act, row_ix, selected_col, cx))
            };
            menu = menu
                .item(item("Filter: column = this value", RowAction::FilterEquals))
                .item(item("Filter: column <> this value", RowAction::FilterNotEquals))
                .separator();
        }
        if let Some(handler) = self.on_row_action.clone() {
            let item = |label: &'static str, act: RowAction| {
                let h = handler.clone();
                PopupMenuItem::new(label).on_click(move |_, _, cx| h(act, row_ix, selected_col, cx))
            };
            if selected_col.is_some() {
                menu = menu.item(item("Edit cell…", RowAction::EditCell)).item(item("Set cell to NULL", RowAction::SetNull));
            }
            let deleted = self.edits.deleted.contains(&row_ix);
            menu = menu
                .item(item(if deleted { "Undo delete" } else { "Delete row" }, if deleted { RowAction::Revert } else { RowAction::DeleteRow }))
                .item(item("Revert row changes", RowAction::Revert))
                .item(item("Add a new row", RowAction::AddRow))
                .separator();
        }
        if selected_col.is_some() {
            menu = menu.item(action("Copy value", CopyKind::Value));
        }
        menu = menu
            .item(action("Copy row as JSON", CopyKind::Json))
            .item(action("Copy row as TSV", CopyKind::Tsv));
        if self.insert_target.is_some() && self.dialect.allows_writes() {
            menu = menu.item(action("Copy row as INSERT", CopyKind::Insert));
        }
        menu.separator()
            .item(action("Copy all rows as TSV (with header)", CopyKind::AllTsv))
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let edited = self.edits.cells.contains_key(&(row_ix, col_ix));
        let deleted = self.edits.deleted.contains(&row_ix);
        let inserted = self.edits.inserted.contains(&row_ix);
        let cell = match self.value(row_ix, col_ix) {
            None if inserted && !edited => div().text_color(theme.muted_foreground.opacity(0.6)).italic().child("default"),
            None => div()
                .text_color(theme.muted_foreground.opacity(0.7))
                .italic()
                .child("NULL"),
            Some(v) => {
                let mut text: String = v
                    .chars()
                    .take(MAX_CELL_CHARS)
                    .map(|c| if c == '\n' || c == '\r' || c == '\t' { ' ' } else { c })
                    .collect();
                if v.chars().count() > MAX_CELL_CHARS {
                    text.push('…');
                }
                div().truncate().child(text)
            }
        };
        // Staged changes: edited cells amber, new rows green, deleted rows struck out.
        let tint = if deleted {
            Some(theme.danger)
        } else if edited {
            Some(gpui_kit::hsla(38. / 360., 0.92, 0.5, 1.))
        } else if inserted {
            Some(theme.success)
        } else {
            None
        };
        match tint {
            Some(c) => div()
                .size_full()
                .mx(px(-6.))
                .px(px(6.))
                .flex()
                .items_center()
                .bg(c.opacity(0.16))
                .when(deleted, |d| d.line_through().opacity(0.6))
                .child(cell),
            None => div().size_full().flex().items_center().child(cell),
        }
    }

    fn cell_text(&self, row_ix: usize, col_ix: usize, _: &App) -> String {
        self.value(row_ix, col_ix).unwrap_or("NULL").to_string()
    }

    fn cell_label(&self, row_ix: usize, col_ix: usize, _: &App) -> Option<SharedString> {
        Some(self.value(row_ix, col_ix).unwrap_or("NULL").to_string().into())
    }

    fn has_more(&self, _: &App) -> bool {
        self.has_more && !self.loading_more && self.on_load_more.is_some()
    }

    fn load_more_threshold(&self) -> usize {
        100
    }

    fn load_more(&mut self, _: &mut Window, cx: &mut Context<TableState<Self>>) {
        if self.loading_more || !self.has_more {
            return;
        }
        let Some(handler) = self.on_load_more.clone() else { return };
        self.loading_more = true;
        cx.defer(move |cx| handler(cx));
    }

    fn render_empty(
        &mut self,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .child("No rows")
    }
}

#[cfg(test)]
mod tests {
    use super::{CopyKind, ResultsDelegate, export_csv, export_json};
    use crate::db::ResultSet;

    fn set() -> ResultSet {
        ResultSet {
            columns: vec!["id".into(), "note".into()],
            rows: vec![vec![Some("1".into()), Some("a, \"b\"\nc".into())], vec![Some("2".into()), None]],
        }
    }

    #[test]
    fn csv_quotes_and_nulls() {
        assert_eq!(export_csv(&set()), "id,note\r\n1,\"a, \"\"b\"\"\nc\"\r\n2,\r\n");
    }

    #[test]
    fn json_rows() {
        let v: serde_json::Value = serde_json::from_str(&export_json(&set())).unwrap();
        assert_eq!(v[1]["note"], serde_json::Value::Null);
        assert_eq!(v[0]["id"], "1");
    }

    #[test]
    fn insert_copy() {
        let mut d = ResultsDelegate::new();
        d.set = set();
        d.insert_target = Some("orders".into());
        assert_eq!(d.copy_text(1, None, CopyKind::Insert).unwrap(), "INSERT INTO orders (id, note) VALUES (2, NULL);");
        assert_eq!(d.copy_text(0, Some(0), CopyKind::Value).unwrap(), "1");
    }
}
