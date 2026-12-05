//! Browsing one table: paged rows with infinite scroll, a WHERE filter and
//! column sorting pushed down to Postgres.

use std::rc::Rc;

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState},
    table::{ColumnSort, DataTable, TableEvent, TableState},
};
use gpui_kit::*;
use gpui_kit::prelude::FluentBuilder as _;

use crate::{
    db::{self, SharedDb},
    results::ResultsDelegate,
};

const PAGE: usize = 500;

gpui_kit::actions!(table_tab, [SaveEdits, CancelEdit]);

pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new(if cfg!(target_os = "macos") { "cmd-s" } else { "ctrl-s" }, SaveEdits, Some("TableTab")),
        KeyBinding::new("escape", CancelEdit, Some("TableTab")),
    ]);
}

pub struct TableTab {
    db: SharedDb,
    pub schema: String,
    pub name: String,
    estimated_rows: i64,
    /// Field names, needed for SOQL (no `SELECT *`).
    columns: Vec<String>,
    filter: Entity<InputState>,
    table: Entity<TableState<ResultsDelegate>>,
    /// Column details and primary key, for editing rows in the grid.
    info: Vec<db::ColumnInfo>,
    keys: Vec<String>,
    /// The cell being edited: (row, col) and its input.
    editing: Option<(usize, usize)>,
    cell_input: Entity<InputState>,
    saving: bool,
    order: Option<(String, ColumnSort)>,
    loading: bool,
    pending_focus: bool,
    /// A condition to AND into the filter (needs a window to set the input).
    pending_filter: Option<String>,
    /// Exact `count(*)` for the current filter, once asked for.
    exact_count: Option<i64>,
    counting: bool,
    status: SharedString,
    error: Option<SharedString>,
    generation: u64,
    _subscriptions: Vec<Subscription>,
    _task: Option<Task<()>>,
}

impl TableTab {
    pub fn new(
        db: SharedDb,
        schema: String,
        name: String,
        estimated_rows: i64,
        columns: Vec<String>,
        info: Vec<db::ColumnInfo>,
        keys: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editable = db.dialect.allows_writes() && !db.read_only && !keys.is_empty();
        let cell_input = cx.new(|cx| InputState::new(window, cx).placeholder("New value (empty text, not NULL)"));
        let filter = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Filter rows, e.g.  status = 'paid' AND total_cents > 1000")
        });
        let weak = cx.entity().downgrade();
        let table = cx.new(|cx| {
            let mut delegate = ResultsDelegate::new();
            let w = weak.clone();
            delegate.on_sort = Some(Rc::new(move |col, sort, cx: &mut App| {
                w.update(cx, |this, cx| this.sort_by(col, sort, cx)).ok();
            }));
            let w = weak.clone();
            delegate.on_load_more = Some(Rc::new(move |cx: &mut App| {
                w.update(cx, |this, cx| this.load_more(cx)).ok();
            }));
            let w = weak.clone();
            delegate.on_status = Some(Rc::new(move |msg, cx: &mut App| {
                w.update(cx, |this, cx| {
                    this.status = msg.into();
                    cx.notify();
                })
                .ok();
            }));
            delegate.dialect = db.dialect;
            {
                let w = weak.clone();
                delegate.on_filter = Some(Rc::new(move |act, row, col, cx: &mut App| {
                    w.update(cx, |this, cx| this.filter_by(act, row, col, cx)).ok();
                }));
            }
            if editable {
                let w = weak.clone();
                delegate.on_row_action = Some(Rc::new(move |act, row, col, cx: &mut App| {
                    w.update(cx, |this, cx| this.row_action(act, row, col, cx)).ok();
                }));
            }
            delegate.insert_target = Some(if db.dialect == db::Dialect::Postgres && schema == "public"
                || db.dialect == db::Dialect::Mysql
            {
                db.dialect.ident(&name)
            } else {
                format!("{}.{}", db.dialect.ident(&schema), db.dialect.ident(&name))
            });
            TableState::new(delegate, window, cx).cell_selectable(true)
        });

        let subscriptions = vec![
            cx.subscribe(&filter, |this, _, ev: &InputEvent, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.reload(cx);
                }
            }),
            cx.subscribe_in(&cell_input, window, |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.commit_cell(false, window, cx);
                }
            }),
            cx.subscribe_in(&table, window, move |this, table, ev: &TableEvent, window, cx| {
                if let (true, TableEvent::DoubleClickedCell(row, col)) = (editable, ev) {
                    this.start_edit(*row, *col, window, cx);
                    return;
                }
                if let TableEvent::DoubleClickedCell(row, col) = ev {
                    let value = table.read(cx).delegate().value(*row, *col).map(str::to_string);
                    let text = value.clone().unwrap_or_else(|| "NULL".into());
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    this.status = "Copied cell to clipboard".into();
                    cx.notify();
                }
            }),
        ];

        let mut this = Self {
            db,
            schema,
            name,
            estimated_rows,
            columns,
            filter,
            table,
            info,
            keys,
            editing: None,
            cell_input,
            saving: false,
            order: None,
            loading: false,
            pending_focus: false,
            pending_filter: None,
            exact_count: None,
            counting: false,
            status: SharedString::default(),
            error: None,
            generation: 0,
            _subscriptions: subscriptions,
            _task: None,
        };
        this.reload(cx);
        this
    }

    pub fn title(&self) -> String {
        if self.schema == "public" || self.db.dialect != db::Dialect::Postgres {
            self.name.clone()
        } else {
            format!("{}.{}", self.schema, self.name)
        }
    }

    fn editable(&self) -> bool {
        self.db.dialect.allows_writes() && !self.db.read_only && !self.keys.is_empty()
    }

    fn target_name(&self) -> String {
        let d = self.db.dialect;
        if d == db::Dialect::Postgres && self.schema == "public" || d == db::Dialect::Mysql {
            d.ident(&self.name)
        } else {
            format!("{}.{}", d.ident(&self.schema), d.ident(&self.name))
        }
    }

    fn pending(&self, cx: &App) -> usize {
        self.table.read(cx).delegate().edits.count()
    }

    fn start_edit(&mut self, row: usize, col: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.table.read(cx).delegate().edits.deleted.contains(&row) {
            return;
        }
        let value = self.table.read(cx).delegate().value(row, col).unwrap_or("").to_string();
        self.editing = Some((row, col));
        self.cell_input.update(cx, |i, cx| {
            i.set_value(value, window, cx);
            i.focus(window, cx);
            i.select_all(window, cx);
        });
        cx.notify();
    }

    /// Stages the edited value (or NULL) for the cell being edited.
    fn commit_cell(&mut self, null: bool, _window: &mut Window, cx: &mut Context<Self>) {
        let Some((row, col)) = self.editing.take() else { return };
        let value = if null { None } else { Some(self.cell_input.read(cx).value().to_string()) };
        self.stage(row, col, value, cx);
    }

    fn stage(&mut self, row: usize, col: usize, value: Option<String>, cx: &mut Context<Self>) {
        self.table.update(cx, |t, cx| {
            let d = t.delegate_mut();
            let original = d.set.rows.get(row).and_then(|r| r.get(col)).cloned().flatten();
            if value == original && !d.edits.inserted.contains(&row) {
                d.edits.cells.remove(&(row, col));
            } else {
                d.edits.cells.insert((row, col), value);
            }
            cx.notify();
        });
        cx.notify();
    }

    fn row_action(&mut self, act: crate::results::RowAction, row: usize, col: Option<usize>, cx: &mut Context<Self>) {
        use crate::results::RowAction;
        match act {
            RowAction::EditCell => {
                if let Some(col) = col {
                    // Needs a window for focus: defer through the next frame.
                    self.editing = Some((row, col));
                    self.pending_focus = true;
                }
            }
            RowAction::SetNull => {
                if let Some(col) = col {
                    self.stage(row, col, None, cx);
                }
            }
            RowAction::DeleteRow => self.table.update(cx, |t, cx| {
                let d = t.delegate_mut();
                if d.edits.inserted.remove(&row) {
                    d.edits.cells.retain(|(r, _), _| *r != row);
                }
                d.edits.deleted.insert(row);
                cx.notify();
            }),
            RowAction::Revert => self.table.update(cx, |t, cx| {
                let d = t.delegate_mut();
                d.edits.deleted.remove(&row);
                d.edits.cells.retain(|(r, _), _| *r != row);
                cx.notify();
            }),
            RowAction::AddRow => self.add_row(cx),
            RowAction::FilterEquals | RowAction::FilterNotEquals => {}
        }
        cx.notify();
    }

    /// Adds `col = value` (or `<>`, `IS NULL`) to the WHERE filter and reloads.
    fn filter_by(&mut self, act: crate::results::RowAction, row: usize, col: Option<usize>, cx: &mut Context<Self>) {
        let Some(col) = col else { return };
        let (name, value) = {
            let d = self.table.read(cx).delegate();
            let Some(name) = d.set.columns.get(col).cloned() else { return };
            (name, d.set.rows.get(row).and_then(|r| r.get(col)).cloned().flatten())
        };
        let eq = act == crate::results::RowAction::FilterEquals;
        let ident = self.db.dialect.ident(&name);
        let info = self.info.iter().find(|c| c.name == name);
        let cond = match &value {
            None => format!("{ident} IS {}NULL", if eq { "" } else { "NOT " }),
            v => format!("{ident} {} {}", if eq { "=" } else { "<>" }, crate::grid_edit::literal(v, info, self.db.dialect)),
        };
        self.pending_filter = Some(cond);
        cx.notify();
    }

    fn add_row(&mut self, cx: &mut Context<Self>) {
        let row = self.table.update(cx, |t, cx| {
            let d = t.delegate_mut();
            let n = d.set.columns.len();
            d.set.rows.push(vec![None; n]);
            let row = d.set.rows.len() - 1;
            d.edits.inserted.insert(row);
            t.refresh(cx);
            t.scroll_to_row(row, cx);
            cx.notify();
            row
        });
        self.status = format!("New row {} added: double-click its cells to fill them in, then Save", row + 1).into();
        cx.notify();
    }

    fn discard(&mut self, cx: &mut Context<Self>) {
        self.editing = None;
        self.table.update(cx, |t, cx| {
            let d = t.delegate_mut();
            let inserted: Vec<usize> = d.edits.inserted.iter().copied().collect();
            for r in inserted.into_iter().rev() {
                if r < d.set.rows.len() {
                    d.set.rows.remove(r);
                }
            }
            d.edits = Default::default();
            t.refresh(cx);
            cx.notify();
        });
        self.status = "Discarded changes".into();
        cx.notify();
    }

    fn save_sql(&self, cx: &App) -> Result<Vec<String>, String> {
        let d = self.table.read(cx).delegate();
        let target = crate::grid_edit::Target {
            table: self.target_name(),
            columns: &d.set.columns,
            info: &self.info,
            keys: &self.keys,
            dialect: self.db.dialect,
        };
        target.statements(&d.set.rows, &d.edits)
    }

    fn review_sql(&mut self, cx: &mut Context<Self>) {
        match self.save_sql(cx) {
            Ok(stmts) => {
                let sql = crate::grid_edit::transaction(&stmts, self.db.dialect);
                cx.write_to_clipboard(ClipboardItem::new_string(sql));
                self.status = format!("Copied the {} statements to the clipboard", stmts.len()).into();
            }
            Err(e) => self.error = Some(e.into()),
        }
        cx.notify();
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let stmts = match self.save_sql(cx) {
            Ok(s) if s.is_empty() => return,
            Ok(s) => s,
            Err(e) => {
                self.error = Some(e.into());
                cx.notify();
                return;
            }
        };
        let preview: String = stmts.iter().take(8).map(|s| format!("{s};")).collect::<Vec<_>>().join("\n");
        let more = if stmts.len() > 8 { format!("\n… and {} more", stmts.len() - 8) } else { String::new() };
        let prod = crate::style::is_production(&self.db.env, &self.db.label);
        let deletes = stmts.iter().filter(|s| s.starts_with("DELETE")).count();
        let title = format!(
            "Save {} change{} to {}{}?",
            stmts.len(),
            if stmts.len() == 1 { "" } else { "s" },
            self.title(),
            if prod { format!(" on PRODUCTION ({})", self.db.label) } else { String::new() }
        );
        let answer = window.prompt(
            if prod || deletes > 0 { PromptLevel::Critical } else { PromptLevel::Warning },
            &title,
            Some(&format!("Runs in one transaction: all or nothing.\n\n{preview}{more}")),
            &[PromptButton::ok("Save"), PromptButton::cancel("Cancel")],
            cx,
        );
        let sql = crate::grid_edit::transaction(&stmts, self.db.dialect);
        let db = self.db.clone();
        let n = stmts.len();
        cx.spawn(async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            this.update(cx, |this, cx| {
                this.saving = true;
                cx.notify();
            })
            .ok();
            let result = db::spawn(async move {
                let r = db.run(&sql).await;
                if r.is_err() {
                    // Leave no half-open transaction behind.
                    let _ = db.run("ROLLBACK").await;
                }
                r
            })
            .await;
            this.update(cx, |this, cx| {
                this.saving = false;
                match result {
                    Ok(Ok(_)) => {
                        this.table.update(cx, |t, _| t.delegate_mut().edits = Default::default());
                        this.reload(cx);
                        this.status = format!("Saved {n} change{}", if n == 1 { "" } else { "s" }).into();
                    }
                    Ok(Err(err)) => this.error = Some(format!("Nothing was saved: {}", format_error(&err)).into()),
                    Err(err) => this.error = Some(err.to_string().into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn where_clause(&self, cx: &App) -> String {
        let filter = self.filter.read(cx).value();
        let filter = filter.trim();
        if filter.is_empty() { String::new() } else { format!(" WHERE {filter}") }
    }

    fn count_rows(&mut self, cx: &mut Context<Self>) {
        if self.counting {
            return;
        }
        let d = self.db.dialect;
        let from = if d == db::Dialect::Soql {
            self.name.clone()
        } else {
            format!("{}.{}", d.quote(&self.schema), d.quote(&self.name))
        };
        let sql = if d == db::Dialect::Soql {
            format!("SELECT COUNT() FROM {from}{}", self.where_clause(cx))
        } else {
            format!("SELECT count(*) FROM {from}{}", self.where_clause(cx))
        };
        self.counting = true;
        cx.notify();
        let db = self.db.clone();
        let handle = db::spawn(async move { db.run(&sql).await });
        cx.spawn(async move |this, cx| {
            let result = handle.await;
            this.update(cx, |this, cx| {
                this.counting = false;
                match result {
                    Ok(Ok(out)) => {
                        let n = out
                            .result
                            .and_then(|r| r.rows.first().and_then(|r| r.first().cloned().flatten()))
                            .or_else(|| out.summary.split_whitespace().next().map(str::to_string))
                            .and_then(|v| v.parse().ok());
                        this.exact_count = n;
                    }
                    Ok(Err(err)) => this.error = Some(format_error(&err).into()),
                    Err(err) => this.error = Some(err.to_string().into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn sql(&self, offset: usize, cx: &App) -> String {
        let d = self.db.dialect;
        let mut sql = if d == db::Dialect::Soql {
            // SOQL has no SELECT *: list the fields (FIELDS(ALL) caps at 200 rows).
            let fields = if self.columns.is_empty() { "FIELDS(STANDARD)".to_string() } else { self.columns.join(", ") };
            format!("SELECT {fields} FROM {}", self.name)
        } else {
            format!("SELECT * FROM {}.{}", d.quote(&self.schema), d.quote(&self.name))
        };
        let filter = self.filter.read(cx).value();
        let filter = filter.trim();
        if !filter.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(filter);
        }
        if let Some((col, sort)) = &self.order {
            let dir = if *sort == ColumnSort::Descending { "DESC" } else { "ASC" };
            sql.push_str(&format!(" ORDER BY {} {dir}", d.quote(col)));
        } else if d.needs_order_for_paging() {
            sql.push_str(" ORDER BY (SELECT NULL)");
        }
        sql.push_str(&d.limit_offset(PAGE + 1, offset));
        sql
    }

    fn sort_by(&mut self, col: String, sort: ColumnSort, cx: &mut Context<Self>) {
        self.order = match sort {
            ColumnSort::Default => None,
            s => Some((col, s)),
        };
        self.reload(cx);
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.editing = None;
        self.exact_count = None;
        self.table.update(cx, |t, _| t.delegate_mut().edits = Default::default());
        self.fetch(0, cx);
    }

    fn load_more(&mut self, cx: &mut Context<Self>) {
        let offset = self.table.read(cx).delegate().set.rows.len();
        self.fetch(offset, cx);
    }

    fn fetch(&mut self, offset: usize, cx: &mut Context<Self>) {
        let sql = self.sql(offset, cx);
        let db = self.db.clone();
        self.generation += 1;
        let generation = self.generation;
        self.loading = true;
        self.error = None;
        cx.notify();

        let handle = db::spawn(async move { db.run(&sql).await });
        self._task = Some(cx.spawn(async move |this, cx| {
            let result = handle.await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.loading = false;
                let outcome = match result {
                    Ok(Ok(o)) => o,
                    Ok(Err(err)) => {
                        this.error = Some(format_error(&err).into());
                        this.table.update(cx, |t, cx| {
                            t.delegate_mut().loading_more = false;
                            cx.notify();
                        });
                        cx.notify();
                        return;
                    }
                    Err(err) => {
                        this.error = Some(err.to_string().into());
                        cx.notify();
                        return;
                    }
                };
                let mut set = outcome.result.unwrap_or_default();
                let has_more = set.rows.len() > PAGE;
                set.rows.truncate(PAGE);
                let elapsed = outcome.elapsed;
                this.table.update(cx, |t, cx| {
                    let d = t.delegate_mut();
                    d.has_more = has_more;
                    d.loading_more = false;
                    if offset == 0 {
                        d.set_result(set);
                        t.refresh(cx);
                        t.scroll_to_row(0, cx);
                    } else {
                        d.append_rows(set.rows);
                    }
                    cx.notify();
                });
                let shown = this.table.read(cx).delegate().set.rows.len();
                this.status = format!(
                    "{shown}{} rows loaded · {} ms",
                    if has_more { "+" } else { "" },
                    elapsed.as_millis()
                )
                .into();
                cx.notify();
            })
            .ok();
        }));
    }
}

/// Like `format_error`, plus "at line N, col M" and the offending line with a
/// caret when Postgres reports a position inside `sql`.
pub fn format_error_in(err: &anyhow::Error, sql: &str) -> String {
    let base = format_error(err);
    let pos = err
        .downcast_ref::<tokio_postgres::Error>()
        .and_then(|e| e.as_db_error())
        .and_then(|e| match e.position() {
            Some(tokio_postgres::error::ErrorPosition::Original(p)) => Some(*p as usize),
            _ => None,
        });
    match pos.and_then(|p| locate(sql, p)) {
        Some((line, col, text)) => {
            let caret = format!("{}^", " ".repeat(col.saturating_sub(1)));
            format!("{base}\nat line {line}, col {col}:\n  {text}\n  {caret}")
        }
        None => base,
    }
}

/// 1-based (line, column, line text) for a 1-based character position.
fn locate(sql: &str, pos: usize) -> Option<(usize, usize, String)> {
    let mut seen = 0;
    for (i, line) in sql.split('\n').enumerate() {
        let len = line.chars().count() + 1;
        if pos <= seen + len {
            return Some((i + 1, pos - seen, line.to_string()));
        }
        seen += len;
    }
    None
}

#[cfg(test)]
mod tests {
    #[test]
    fn locate_positions() {
        assert_eq!(super::locate("select 1\nfrom nope", 15), Some((2, 6, "from nope".into())));
        assert_eq!(super::locate("select x", 8), Some((1, 8, "select x".into())));
    }
}

pub fn format_error(err: &anyhow::Error) -> String {
    if let Some(db_err) = err
        .downcast_ref::<tokio_postgres::Error>()
        .and_then(|e| e.as_db_error())
    {
        let mut msg = format!("{}: {}", db_err.severity(), db_err.message());
        if let Some(detail) = db_err.detail() {
            msg.push_str(&format!("\n{detail}"));
        }
        if let Some(hint) = db_err.hint() {
            msg.push_str(&format!("\nHint: {hint}"));
        }
        return msg;
    }
    format!("{err:#}")
}

impl Render for TableTab {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.pending_focus {
            self.pending_focus = false;
            if let Some((r, c)) = self.editing {
                self.start_edit(r, c, window, cx);
            }
        }
        if let Some(cond) = self.pending_filter.take() {
            let current = self.filter.read(cx).value().trim().to_string();
            let next = if current.is_empty() { cond } else { format!("({current}) AND {cond}") };
            self.filter.update(cx, |f, cx| f.set_value(next, window, cx));
            self.reload(cx);
        }
        let pending = self.pending(cx);
        let editable = self.editable();
        let edit_bar = self.editing.map(|(r, c)| {
            let col = self.table.read(cx).delegate().set.columns.get(c).cloned().unwrap_or_default();
            let ty = self.info.iter().find(|i| i.name == col).map(|i| i.data_type.clone()).unwrap_or_default();
            (r, col, ty)
        });
        let theme = cx.theme();
        let filtered = !self.filter.read(cx).value().trim().is_empty();
        let estimate = match self.exact_count {
            Some(n) => format!("{} rows{}", group_thousands(n), if filtered { " match" } else { "" }),
            None if self.estimated_rows > 0 && !filtered => format!("~{} rows", group_thousands(self.estimated_rows)),
            None => String::new(),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .key_context("TableTab")
            .on_action(cx.listener(|this, _: &SaveEdits, window, cx| this.save(window, cx)))
            .on_action(cx.listener(|this, _: &CancelEdit, _, cx| {
                this.editing = None;
                cx.notify();
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .text_xs()
                            .font_family("Menlo")
                            .text_color(theme.muted_foreground)
                            .child("WHERE"),
                    )
                    .child(div().flex_1().child(Input::new(&self.filter).small()))
                    .child(
                        Button::new("apply")
                            .small()
                            .primary()
                            .label("Apply")
                            .on_click(cx.listener(|this, _, _, cx| this.reload(cx))),
                    )
                    .when(editable, |el| {
                        el.child(
                            Button::new("add-row")
                                .small()
                                .ghost()
                                .icon(IconName::Plus)
                                .tooltip("Add a row")
                                .on_click(cx.listener(|this, _, _, cx| this.add_row(cx))),
                        )
                    })
                    .child(
                        Button::new("refresh")
                            .small()
                            .ghost()
                            .icon(IconName::RefreshCw)
                            .tooltip("Reload")
                            .loading(self.loading)
                            .on_click(cx.listener(|this, _, _, cx| this.reload(cx))),
                    ),
            )
            .when_some(edit_bar, |el, (row, col, ty)| {
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .px_3()
                        .py_1p5()
                        .border_b_1()
                        .border_color(theme.border)
                        .bg(crate::style::brand().opacity(0.08))
                        .child(
                            div()
                                .text_xs()
                                .font_family("Menlo")
                                .text_color(theme.muted_foreground)
                                .child(format!("row {} · {col} {ty}", row + 1)),
                        )
                        .child(div().flex_1().child(Input::new(&self.cell_input).small()))
                        .child(
                            Button::new("cell-set")
                                .small()
                                .primary()
                                .label("Set")
                                .tooltip("Stage this value (Enter)")
                                .on_click(cx.listener(|this, _, window, cx| this.commit_cell(false, window, cx))),
                        )
                        .child(
                            Button::new("cell-null")
                                .small()
                                .ghost()
                                .label("NULL")
                                .on_click(cx.listener(|this, _, window, cx| this.commit_cell(true, window, cx))),
                        )
                        .child(
                            Button::new("cell-cancel")
                                .small()
                                .ghost()
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.editing = None;
                                    cx.notify();
                                })),
                        ),
                )
            })
            .when(pending > 0, |el| {
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .px_3()
                        .py_1p5()
                        .border_b_1()
                        .border_color(theme.border)
                        .bg(gpui_kit::hsla(38. / 360., 0.92, 0.5, 0.12))
                        .child(Icon::new(IconName::TriangleAlert).small())
                        .child(div().text_sm().child(format!(
                            "{pending} unsaved change{} (amber = edited, green = new, struck out = deleted) · ⌘S saves",
                            if pending == 1 { "" } else { "s" }
                        )))
                        .child(div().flex_1())
                        .child(
                            Button::new("review-edits")
                                .small()
                                .ghost()
                                .label("Copy SQL")
                                .on_click(cx.listener(|this, _, _, cx| this.review_sql(cx))),
                        )
                        .child(
                            Button::new("discard-edits")
                                .small()
                                .ghost()
                                .label("Discard")
                                .on_click(cx.listener(|this, _, _, cx| this.discard(cx))),
                        )
                        .child(
                            Button::new("save-edits")
                                .small()
                                .primary()
                                .label("Save changes")
                                .loading(self.saving)
                                .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
                        ),
                )
            })
            .when_some(self.error.clone(), |el, err| {
                el.child(
                    div()
                        .px_3()
                        .py_2()
                        .text_sm()
                        .text_color(theme.danger)
                        .bg(theme.danger.opacity(0.08))
                        .child(err),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .child(DataTable::new(&self.table).stripe(true).small())
                    .when(self.loading, |el| {
                        el.child(
                            div()
                                .absolute()
                                .inset_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .bg(theme.background.opacity(0.55))
                                .child(crate::style::logo_spinner("table-spinner", 64.)),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .justify_between()
                    .px_3()
                    .py_1()
                    .text_xs()
                    .border_t_1()
                    .border_color(theme.border)
                    .text_color(theme.muted_foreground)
                    .child(if self.loading {
                        SharedString::from("Loading…")
                    } else {
                        self.status.clone()
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .when(self.exact_count.is_none(), |el| {
                                el.child(
                                    Button::new("count-rows")
                                        .xsmall()
                                        .ghost()
                                        .label(if self.counting { "Counting…" } else { "Count rows" })
                                        .tooltip("Exact count(*) for the current filter")
                                        .on_click(cx.listener(|this, _, _, cx| this.count_rows(cx))),
                                )
                            })
                            .child(format!(
                        "{estimate}  ·  {}",
                        if editable {
                            "double-click a cell to edit · right-click a row for more"
                        } else if !self.db.dialect.allows_writes() || self.db.read_only {
                            "read-only · double-click a cell to copy"
                        } else {
                            "no primary key, so not editable · double-click a cell to copy"
                        }
                    ))),
            )
    }
}

pub fn group_thousands(n: i64) -> String {
    let s = n.abs().to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    if n < 0 { format!("-{out}") } else { out }
}
