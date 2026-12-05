//! The SQL runner: an editor with schema-aware completion over a results grid.
//! Cmd/Ctrl+Enter runs the selection, or the statement under the cursor.

use std::rc::Rc;

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, StyledExt as _,
    button::{Button, ButtonVariants as _},
    input::{Editor, EditorState, Enter, IndentInline, InputEvent},
    menu::{DropdownMenu as _, PopupMenuItem},
    resizable::{h_resizable, resizable_panel, v_resizable},
    table::{DataTable, TableEvent, TableState},
};
use gpui_kit::*;
use gpui_kit::prelude::FluentBuilder as _;

use crate::{
    completion::{QueryRelation, SharedSchema, SqlCompletion, query_relations, quoted_ident, word_at},
    db::{self, SharedDb},
    results::ResultsDelegate,
};

gpui_kit::actions!(query_tab, [FormatSql, ExportCsv, Explain, ExplainAnalyze]);

const CONTEXT: &str = "QueryTab";

pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new(key!("shift-f"), FormatSql, Some(CONTEXT)),
        KeyBinding::new(key!("shift-e"), ExportCsv, Some(CONTEXT)),
        KeyBinding::new(key!("e"), Explain, Some(CONTEXT)),
        KeyBinding::new(key!("alt-e"), ExplainAnalyze, Some(CONTEXT)),
    ]);
}

/// Emitted when the SQL text changes, so the workspace can autosave it.
pub struct QueryEdited;

impl EventEmitter<QueryEdited> for QueryTab {}

pub struct QueryTab {
    db: SharedDb,
    schema: SharedSchema,
    /// Tables in the statement under the cursor, for the right-hand pane.
    query_tables: Vec<QueryRelation>,
    /// Identifier being typed, used to highlight matching columns.
    typing: String,
    pub title: String,
    editor: Entity<EditorState>,
    table: Entity<TableState<ResultsDelegate>>,
    running: bool,
    status: SharedString,
    error: Option<SharedString>,
    last_sql: Option<String>,
    /// Recent statements for this connection (newest first), shared with the history menu.
    history: Vec<crate::history::Entry>,
    /// Server notices from the last run (RAISE NOTICE, warnings).
    notices: Vec<String>,
    /// Postgres transaction state after the last run.
    txn: db::TxnState,
    /// The last EXPLAIN, shown instead of the grid until another query runs.
    plan: Option<crate::explain::Plan>,
    _subscriptions: Vec<Subscription>,
    _task: Option<Task<()>>,
}

impl QueryTab {
    pub fn new(
        db: SharedDb,
        schema: SharedSchema,
        title: String,
        initial_sql: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor = cx.new(|cx| {
            let mut e = EditorState::new(window, cx)
                .language("sql")
                .line_number(true)
                .default_value(initial_sql.to_string());
            e.lsp_mut().completion_provider = Some(Rc::new(SqlCompletion { schema: schema.clone() }));
            e
        });
        let table = cx.new(|cx| TableState::new(ResultsDelegate::new(), window, cx).cell_selectable(true));

        let subscriptions = vec![
            cx.subscribe_in(&editor, window, |this, _, ev: &InputEvent, window, cx| {
                match ev {
                    InputEvent::PressEnter { secondary: true, .. } => this.run(window, cx),
                    InputEvent::Change => {
                        this.refresh_query_tables(cx);
                        cx.emit(QueryEdited);
                    }
                    _ => {}
                }
            }),
            // Cursor moves change which statement is "current".
            cx.observe(&editor, |this, _, cx| this.refresh_query_tables(cx)),
            cx.subscribe(&table, |this, table, ev: &TableEvent, cx| {
                if let TableEvent::DoubleClickedCell(row, col) = ev {
                    let text = table
                        .read(cx)
                        .delegate()
                        .value(*row, *col)
                        .unwrap_or("NULL")
                        .to_string();
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    this.status = "Copied cell to clipboard".into();
                    cx.notify();
                }
            }),
        ];

        let mut this = Self {
            db,
            schema,
            query_tables: Vec::new(),
            typing: String::new(),
            title,
            editor,
            table,
            running: false,
            status: "Cmd+Enter runs the statement under the cursor (or the selection)".into(),
            error: None,
            last_sql: None,
            history: Vec::new(),
            notices: Vec::new(),
            txn: db::TxnState::Idle,
            plan: None,
            _subscriptions: subscriptions,
            _task: None,
        };
        this.history = crate::history::load(&this.db.label);
        let weak = cx.entity().downgrade();
        this.table.update(cx, |t, _| {
            let d = t.delegate_mut();
            d.dialect = this.db.dialect;
            d.on_status = Some(Rc::new(move |msg, cx: &mut App| {
                weak.update(cx, |this, cx| {
                    this.status = msg.into();
                    cx.notify();
                })
                .ok();
            }));
        });
        this.refresh_query_tables(cx);
        this
    }

    /// Recomputes the tables pane from the statement under the cursor.
    fn refresh_query_tables(&mut self, cx: &mut Context<Self>) {
        let (text, cursor) = {
            let e = self.editor.read(cx);
            (e.value().to_string(), e.cursor().min(e.value().len()))
        };
        let typing = if text.is_char_boundary(cursor) { word_at(&text, cursor).to_lowercase() } else { String::new() };
        let stmt = statement_at(&text, cursor);
        let tables = query_relations(stmt, &self.schema.borrow());
        let changed = typing != self.typing
            || tables.len() != self.query_tables.len()
            || tables.iter().zip(&self.query_tables).any(|(a, b)| {
                a.relation.name != b.relation.name
                    || a.relation.schema != b.relation.schema
                    || a.aliases != b.aliases
                    || a.relation.columns.len() != b.relation.columns.len()
            });
        if changed {
            self.typing = typing;
            self.query_tables = tables;
            cx.notify();
        }
    }

    /// Inserts a column at the cursor, replacing the identifier being typed.
    fn insert_column(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        let dialect = self.schema.borrow().dialect;
        self.editor.update(cx, |e, cx| {
            let text = e.value().to_string();
            let cursor = e.cursor().min(text.len());
            let typed = word_at(&text, cursor).len();
            if typed > 0 {
                e.set_selected_range(cursor - typed..cursor, cx);
            }
            e.replace(crate::completion::with_dialect(dialect, || quoted_ident(&name)), window, cx);
            e.focus(window, cx);
        });
    }

    fn render_tables_pane(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let typing = self.typing.clone();
        let mut list = div()
            .id("query-tables")
            .size_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .py_1();
        if self.query_tables.is_empty() {
            list = list.child(
                div()
                    .px_3()
                    .py_2()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("Tables in the current statement show up here."),
            );
        }
        for (t_ix, q) in self.query_tables.iter().enumerate() {
            let r = &q.relation;
            let title = self.schema.borrow().display_name(&r.schema, &r.name);
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .px_3()
                    .pt_2()
                    .pb_1()
                    .child(Icon::new(IconName::LayoutDashboard).xsmall().text_color(theme.blue))
                    .child(div().text_sm().font_semibold().truncate().child(title))
                    .when(!q.aliases.is_empty(), |el| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(format!("as {}", q.aliases.join(", "))),
                        )
                    }),
            );
            // Columns matching the word being typed float to the top.
            let mut cols: Vec<_> = r.columns.iter().collect();
            let matches = |n: &str| !typing.is_empty() && n.to_lowercase().contains(&typing);
            cols.sort_by_key(|c| !matches(&c.name));
            for (c_ix, c) in cols.into_iter().enumerate() {
                let hit = matches(&c.name);
                let name = c.name.clone();
                list = list.child(
                    div()
                        .id(("col", t_ix * 10_000 + c_ix))
                        .flex()
                        .items_center()
                        .gap_2()
                        .pl_7()
                        .pr_3()
                        .py_0p5()
                        .text_xs()
                        .font_family("Menlo")
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.accent))
                        .when(hit, |s| s.bg(theme.accent).text_color(theme.accent_foreground))
                        .when(!typing.is_empty() && !hit, |s| s.opacity(0.55))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.insert_column(name.clone(), window, cx)
                        }))
                        .child(div().flex_1().truncate().child(c.name.clone()))
                        .child(
                            div()
                                .text_color(theme.muted_foreground)
                                .truncate()
                                .child(c.data_type.clone()),
                        ),
                );
            }
        }
        div()
            .size_full()
            .flex()
            .flex_col()
            .border_l_1()
            .border_color(theme.border)
            .child(
                div()
                    .px_3()
                    .py_1()
                    .text_xs()
                    .font_semibold()
                    .text_color(theme.muted_foreground)
                    .border_b_1()
                    .border_color(theme.border)
                    .bg(crate::style::pane_header(theme.is_dark()))
                    .child("TABLES IN QUERY"),
            )
            .child(div().flex_1().min_h_0().child(list))
            .into_any_element()
    }

    /// Current SQL in the editor.
    pub fn sql(&self, cx: &App) -> String {
        self.editor.read(cx).value().to_string()
    }

    pub fn editor_focus(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }

    pub fn run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.running {
            return;
        }
        let (text, selection, cursor) = {
            let e = self.editor.read(cx);
            (e.value().to_string(), e.selected_text().to_string(), e.cursor())
        };
        let sql = if !selection.trim().is_empty() {
            selection
        } else {
            statement_at(&text, cursor).to_string()
        };
        if sql.trim().is_empty() {
            return;
        }
        // Destructive guard (any connection): DROP, TRUNCATE, UPDATE/DELETE
        // without WHERE, ALTER … DROP, VACUUM FULL…
        if let Some(why) = crate::history::destructive(&sql) {
            let prod = crate::style::is_production(&self.db.env, &self.db.label);
            let preview: String = sql.trim().lines().take(6).collect::<Vec<_>>().join("\n");
            let answer = window.prompt(
                PromptLevel::Critical,
                &if prod {
                    format!("Destructive statement on PRODUCTION ({})", self.db.label)
                } else {
                    format!("Destructive statement on {}", self.db.label)
                },
                Some(&format!("{why}\n\n{preview}")),
                &[PromptButton::ok("Run it"), PromptButton::cancel("Cancel")],
                cx,
            );
            cx.spawn(async move |this, cx| {
                if answer.await == Ok(0) {
                    this.update(cx, |this, cx| this.execute(sql, cx)).ok();
                }
            })
            .detach();
            return;
        }
        // Production guard: confirm writes on connections badged (or named) prod.
        if crate::style::is_production(&self.db.env, &self.db.label) && crate::history::is_write(&sql) {
            let preview: String = sql.trim().lines().take(6).collect::<Vec<_>>().join("\n");
            let answer = window.prompt(
                PromptLevel::Warning,
                &format!("Run this write on production ({})?", self.db.label),
                Some(&preview),
                &[PromptButton::ok("Run on production"), PromptButton::cancel("Cancel")],
                cx,
            );
            cx.spawn(async move |this, cx| {
                if answer.await == Ok(0) {
                    this.update(cx, |this, cx| this.execute(sql, cx)).ok();
                }
            })
            .detach();
            return;
        }
        self.execute(sql, cx);
    }

    /// The selection, or the statement under the cursor.
    fn current_sql(&self, cx: &App) -> String {
        let e = self.editor.read(cx);
        let selection = e.selected_text().to_string();
        if !selection.trim().is_empty() {
            selection
        } else {
            statement_at(&e.value().to_string(), e.cursor()).to_string()
        }
    }

    /// EXPLAIN the current statement and show the plan. With `analyze` the
    /// statement really runs: writes are wrapped in BEGIN ... ROLLBACK.
    fn explain(&mut self, analyze: bool, cx: &mut Context<Self>) {
        if self.running || self.db.dialect != db::Dialect::Postgres {
            if self.db.dialect != db::Dialect::Postgres {
                self.status = "Visual EXPLAIN is available on PostgreSQL connections".into();
                cx.notify();
            }
            return;
        }
        let sql = self.current_sql(cx);
        if sql.trim().is_empty() {
            return;
        }
        let write = crate::history::is_write(&sql);
        let explain = crate::explain::explain_sql(&sql, analyze);
        // ANALYZE executes the statement; never let a write stick.
        let batch = if analyze && write { format!("BEGIN; {explain}; ROLLBACK;") } else { explain };
        self.running = true;
        self.error = None;
        self.status = if analyze { "Running EXPLAIN ANALYZE…".into() } else { "Planning…".into() };
        cx.notify();
        let db = self.db.clone();
        let handle = db::spawn(async move { db.run(&batch).await });
        self._task = Some(cx.spawn(async move |this, cx| {
            let result = handle.await;
            this.update(cx, |this, cx| {
                this.running = false;
                match result {
                    Ok(Ok(outcome)) => {
                        this.txn = outcome.txn;
                        let json = outcome
                            .result
                            .as_ref()
                            .map(|r| r.rows.iter().filter_map(|row| row.first().cloned().flatten()).collect::<Vec<_>>().join("\n"))
                            .unwrap_or_default();
                        match crate::explain::parse(&json) {
                            Some(plan) => {
                                this.status = match (plan.execution_ms, plan.planning_ms) {
                                    (Some(e), Some(p)) => format!(
                                        "Plan · executed in {e:.1} ms (planning {p:.1} ms){}",
                                        if write { " · rolled back" } else { "" }
                                    ),
                                    _ => format!("Plan · estimated cost {:.0} · Opt+Cmd+E runs EXPLAIN ANALYZE", plan.total_cost),
                                }
                                .into();
                                this.plan = Some(plan);
                            }
                            None => this.status = "Couldn't read the plan".into(),
                        }
                    }
                    Ok(Err(err)) => {
                        this.error = Some(crate::table_tab::format_error_in(&err, &sql).into());
                        this.status = "EXPLAIN failed".into();
                    }
                    Err(err) => this.error = Some(err.to_string().into()),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Ends an open transaction (Postgres).
    fn end_txn(&mut self, commit: bool, cx: &mut Context<Self>) {
        self.execute(if commit { "COMMIT".into() } else { "ROLLBACK".into() }, cx);
    }

    fn render_plan(&self, plan: &crate::explain::Plan, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let bar_color = crate::style::brand();
        div()
            .id("plan")
            .size_full()
            .overflow_y_scroll()
            .p_2()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .pb_1()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(if plan.analyzed { "EXPLAIN ANALYZE: bars show each step's share of the execution time" } else { "EXPLAIN: bars show each step's share of the estimated cost" })
                    .child(div().flex_1())
                    .child(
                        Button::new("close-plan")
                            .xsmall()
                            .ghost()
                            .label("Back to results")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.plan = None;
                                cx.notify();
                            })),
                    ),
            )
            .children(plan.nodes.iter().enumerate().map(|(i, n)| {
                let hot = n.share >= 0.3;
                div()
                    .id(("plan-node", i))
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .pl(px(8. + n.depth as f32 * 18.))
                    .pr_2()
                    .py_1()
                    .rounded_md()
                    .border_l_2()
                    .border_color(if hot { theme.danger } else { bar_color.opacity(0.5) })
                    .bg(if hot { theme.danger.opacity(0.06) } else { gpui_kit::transparent_black() })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().text_sm().font_semibold().child(n.label.clone()))
                            .child(div().flex_1())
                            .child(div().text_xs().text_color(theme.muted_foreground).child(match n.rows_actual {
                                Some(a) => format!("{} rows (est. {})", crate::explain::fmt_rows(a), crate::explain::fmt_rows(n.rows_estimated)),
                                None => format!("est. {} rows", crate::explain::fmt_rows(n.rows_estimated)),
                            }))
                            .child(
                                div()
                                    .w(px(120.))
                                    .h(px(8.))
                                    .rounded_full()
                                    .bg(theme.muted.opacity(0.4))
                                    .child(
                                        div()
                                            .h_full()
                                            .rounded_full()
                                            .w(px(120. * n.share.max(0.01) as f32))
                                            .bg(if hot { theme.danger } else { bar_color }),
                                    ),
                            )
                            .child(div().w(px(70.)).text_xs().text_right().child(if plan.analyzed {
                                format!("{:.1} ms", n.self_value)
                            } else {
                                format!("{:.0}%", n.share * 100.)
                            })),
                    )
                    .children(n.details.iter().map(|d| {
                        div().text_xs().font_family("Menlo").text_color(theme.muted_foreground).child(d.clone())
                    }))
                    .children(n.warnings.iter().map(|w| {
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_xs()
                            .text_color(theme.warning)
                            .child(Icon::new(IconName::TriangleAlert).xsmall())
                            .child(w.clone())
                    }))
            }))
            .into_any_element()
    }

    /// Formats the selection, or the whole editor, with `format_sql`.
    fn format_sql(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (text, selection) = {
            let e = self.editor.read(cx);
            (e.value().to_string(), e.selected_text().to_string())
        };
        let formatted = if selection.trim().is_empty() {
            crate::format_sql::format(&text)
        } else {
            text.replacen(&selection, &crate::format_sql::format(&selection), 1)
        };
        if formatted != text {
            self.editor.update(cx, |e, cx| e.set_value(formatted, window, cx));
            cx.emit(QueryEdited);
            self.status = "Formatted".into();
        } else {
            self.status = "Already formatted (SQL with comments is left as written)".into();
        }
        cx.notify();
    }

    /// Puts a statement from history into the editor (replacing the text) and runs it.
    pub fn load_sql(&mut self, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |e, cx| e.set_value(sql, window, cx));
        cx.emit(QueryEdited);
        cx.notify();
    }

    /// Exports the current result to a CSV or JSON file chosen in a save dialog.
    fn export(&mut self, json: bool, cx: &mut Context<Self>) {
        let set = self.table.read(cx).delegate().set.clone();
        if set.columns.is_empty() {
            self.status = "Nothing to export: run a query first".into();
            cx.notify();
            return;
        }
        let name = format!("{}.{}", self.title.replace(['/', ':', ' '], "_"), if json { "json" } else { "csv" });
        let dir = dirs::download_dir().or_else(dirs::home_dir).unwrap_or_else(|| std::path::PathBuf::from("."));
        let chosen = cx.prompt_for_new_path(&dir, Some(&name));
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(path))) = chosen.await else { return };
            let body = if json { crate::results::export_json(&set) } else { crate::results::export_csv(&set) };
            let msg = match std::fs::write(&path, body) {
                Ok(()) => format!("Exported {} rows to {}", set.rows.len(), path.display()),
                Err(err) => format!("Export failed: {err}"),
            };
            this.update(cx, |this, cx| {
                this.status = msg.into();
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn execute(&mut self, sql: String, cx: &mut Context<Self>) {
        self.running = true;
        self.error = None;
        self.status = "Running…".into();
        self.last_sql = Some(sql.clone());
        cx.notify();

        let db = self.db.clone();
        let handle = db::spawn(async move { db.run(&sql).await });
        self._task = Some(cx.spawn(async move |this, cx| {
            let result = handle.await;
            this.update(cx, |this, cx| {
                this.running = false;
                let label = this.db.label.clone();
                let sql = this.last_sql.clone().unwrap_or_default();
                match result {
                    Ok(Ok(mut outcome)) => {
                        this.history = crate::history::record(
                            &label,
                            &sql,
                            true,
                            &format!("{} · {} ms", outcome.summary, outcome.elapsed.as_millis()),
                        );
                        this.notices = std::mem::take(&mut outcome.notices);
                        this.txn = outcome.txn;
                        this.plan = None;
                        let ms = outcome.elapsed.as_millis();
                        let has_result = outcome.result.is_some();
                        this.table.update(cx, |t, cx| {
                            t.delegate_mut().set_result(outcome.result.unwrap_or_default());
                            t.refresh(cx);
                            t.scroll_to_row(0, cx);
                            cx.notify();
                        });
                        this.status = if has_result {
                            format!("{} · {ms} ms", outcome.summary)
                        } else {
                            format!("{} · {ms} ms", if outcome.summary.is_empty() { "OK".into() } else { outcome.summary })
                        }
                        .into();
                    }
                    Ok(Err(err)) => {
                        let msg = crate::table_tab::format_error_in(&err, &sql);
                        this.history = crate::history::record(&label, &sql, false, &msg);
                        if this.txn == db::TxnState::Open {
                            this.txn = db::TxnState::Failed;
                        }
                        this.error = Some(msg.into());
                        this.status = "Query failed".into();
                    }
                    Err(err) => {
                        this.error = Some(err.to_string().into());
                        this.status = "Query failed".into();
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if !self.running {
            return;
        }
        let db = self.db.clone();
        db::spawn(async move {
            let _ = db.cancel().await;
        });
        self.status = "Cancelling…".into();
        cx.notify();
    }
}

/// Returns the `;`-separated statement containing `cursor`, ignoring
/// semicolons inside strings, quoted identifiers, comments and dollar quotes.
pub fn statement_at(sql: &str, cursor: usize) -> &str {
    let bytes = sql.as_bytes();
    let mut bounds = vec![0usize];
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' | b'"' => {
                let q = bytes[i];
                i += 1;
                while i < bytes.len() && bytes[i] != q {
                    i += 1;
                }
            }
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i += 1;
            }
            b'$' => {
                // $tag$ ... $tag$
                let rest = &sql[i + 1..];
                if let Some(end) = rest.find('$') {
                    let tag = &rest[..end];
                    if tag.chars().all(|c| c.is_alphanumeric() || c == '_') {
                        let delim = format!("${tag}$");
                        let body_start = i + delim.len();
                        if let Some(close) = sql.get(body_start..).and_then(|s| s.find(&delim)) {
                            i = body_start + close + delim.len() - 1;
                        }
                    }
                }
            }
            b';' => bounds.push(i + 1),
            _ => {}
        }
        i += 1;
    }
    bounds.push(sql.len());

    let cursor = cursor.min(sql.len());
    // Statement whose range contains the cursor; a cursor right after a `;`
    // (end of line) belongs to the statement before it when the rest is blank.
    for w in bounds.windows(2) {
        let (start, end) = (w[0], w[1]);
        if cursor >= start && cursor <= end {
            let stmt = sql[start..end].trim().trim_end_matches(';').trim();
            if stmt.is_empty() && start > 0 {
                let prev = bounds.iter().rev().find(|b| **b < start).copied().unwrap_or(0);
                return sql[prev..start].trim().trim_end_matches(';').trim();
            }
            return stmt;
        }
    }
    sql.trim()
}

impl Render for QueryTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tables_pane = self.render_tables_pane(cx);
        let danger = if self.db.dialect.allows_writes() { crate::history::destructive(&self.current_sql(cx)) } else { None };
        let theme = cx.theme();
        let dark = theme.is_dark();
        let toolbar = div()
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py_1p5()
            .border_b_1()
            .border_color(theme.border)
            .bg(crate::style::toolbar(dark))
            .child(
                div()
                    .id("run")
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .px_3()
                    .py_1()
                    .rounded_md()
                    .text_sm()
                    .font_semibold()
                    .text_color(gpui_kit::white())
                    .border_1()
                    .border_color(crate::style::primary_border())
                    .shadow_sm()
                    .bg(crate::style::primary_button(false))
                    .hover(|s| s.bg(crate::style::primary_button(true)))
                    .cursor_pointer()
                    .when(self.running, |s| s.opacity(0.6))
                    .tooltip(|window, cx| gpui_kit::component::tooltip::Tooltip::new("Run statement (Cmd+Enter)").build(window, cx))
                    .on_click(cx.listener(|this, _, window, cx| this.run(window, cx)))
                    .child(
                        Icon::new(if self.running { IconName::LoaderCircle } else { IconName::Play })
                            .xsmall()
                            .text_color(gpui_kit::white()),
                    )
                    .child(if self.running { "Running" } else { "Run" }),
            )
            .when_some(danger, |el, why| {
                let first = why.lines().next().unwrap_or("").to_string();
                el.child(
                    div()
                        .id("danger-badge")
                        .flex()
                        .items_center()
                        .gap_1()
                        .px_2()
                        .py_0p5()
                        .rounded_md()
                        .text_xs()
                        .font_semibold()
                        .text_color(cx.theme().danger)
                        .bg(cx.theme().danger.opacity(0.12))
                        .child(Icon::new(IconName::TriangleAlert).xsmall())
                        .child("Destructive")
                        .tooltip(move |window, cx| gpui_kit::component::tooltip::Tooltip::new(first.clone()).build(window, cx)),
                )
            })
            .when(self.running, |el| {
                el.child(
                    Button::new("cancel")
                        .small()
                        .ghost()
                        .label("Cancel")
                        .on_click(cx.listener(|this, _, _, cx| this.cancel(cx))),
                )
            })
            .child({
                let this = cx.entity().downgrade();
                let entries = self.history.clone();
                let label = self.db.label.clone();
                Button::new("history")
                    .small()
                    .ghost()
                    .icon(IconName::Inbox)
                    .label(format!("History ({})", entries.len()))
                    .tooltip("Recent statements on this connection")
                    .dropdown_menu(move |menu, _, _| {
                        let mut menu = menu.scrollable(true).max_h(px(420.));
                        if entries.is_empty() {
                            return menu.item(PopupMenuItem::new("Statements you run show up here").disabled(true));
                        }
                        for e in entries.iter().take(40) {
                            let one_line: String = e.sql.split_whitespace().collect::<Vec<_>>().join(" ");
                            let short: String = one_line.chars().take(70).collect();
                            let short = if one_line.chars().count() > 70 { format!("{short}…") } else { short };
                            let mark = if e.ok { "✓" } else { "✗" };
                            let (this, sql) = (this.clone(), e.sql.clone());
                            menu = menu.item(
                                PopupMenuItem::new(format!("{mark} {short}   ·  {}", crate::schema_cache::age(e.at)))
                                    .on_click(move |_, window, cx| {
                                        this.update(cx, |q, cx| q.load_sql(sql.clone(), window, cx)).ok();
                                    }),
                            );
                        }
                        let (this, label) = (this.clone(), label.clone());
                        menu.separator().item(PopupMenuItem::new("Clear history").on_click(move |_, _, cx| {
                            crate::history::clear(&label);
                            this.update(cx, |q, cx| {
                                q.history.clear();
                                cx.notify();
                            })
                            .ok();
                        }))
                    })
            })
            .when(self.db.dialect == db::Dialect::Postgres, |el| {
                let this = cx.entity().downgrade();
                el.child(
                    Button::new("explain")
                        .small()
                        .ghost()
                        .icon(IconName::ChartPie)
                        .label("Explain")
                        .tooltip("Show the query plan (Cmd+E) · Opt+Cmd+E runs EXPLAIN ANALYZE")
                        .dropdown_menu(move |menu, _, _| {
                            let (a, b) = (this.clone(), this.clone());
                            menu.item(PopupMenuItem::new("Explain (plan only)  ⌘E").on_click(move |_, _, cx| {
                                a.update(cx, |q, cx| q.explain(false, cx)).ok();
                            }))
                            .item(PopupMenuItem::new("Explain Analyze (runs it; writes roll back)  ⌥⌘E").on_click(
                                move |_, _, cx| {
                                    b.update(cx, |q, cx| q.explain(true, cx)).ok();
                                },
                            ))
                        }),
                )
            })
            .child(
                Button::new("format")
                    .small()
                    .ghost()
                    .icon(IconName::ALargeSmall)
                    .label("Format")
                    .tooltip("Format SQL (Shift+Cmd+F)")
                    .on_click(cx.listener(|this, _, window, cx| this.format_sql(window, cx))),
            )
            .child({
                let this = cx.entity().downgrade();
                Button::new("export")
                    .small()
                    .ghost()
                    .icon(IconName::ArrowDown)
                    .label("Export")
                    .tooltip("Save the results as CSV or JSON")
                    .dropdown_menu(move |menu, _, _| {
                        let (a, b) = (this.clone(), this.clone());
                        menu.item(PopupMenuItem::new("Export as CSV…  ⇧⌘E").on_click(move |_, _, cx| {
                            a.update(cx, |q, cx| q.export(false, cx)).ok();
                        }))
                        .item(PopupMenuItem::new("Export as JSON…").on_click(move |_, _, cx| {
                            b.update(cx, |q, cx| q.export(true, cx)).ok();
                        }))
                    })
            })
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("Ctrl+Space suggestions · Tab accepts · right-click a row to copy"),
            );

        let plan_view = self.plan.as_ref().map(|p| self.render_plan(p, cx));
        let theme = cx.theme();
        let results = div()
            .size_full()
            .flex()
            .flex_col()
            .when(self.txn != db::TxnState::Idle, |el| {
                let failed = self.txn == db::TxnState::Failed;
                let color = if failed { theme.danger } else { theme.warning };
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .px_3()
                        .py_1()
                        .text_sm()
                        .bg(color.opacity(0.12))
                        .border_b_1()
                        .border_color(color.opacity(0.4))
                        .child(Icon::new(IconName::TriangleAlert).xsmall().text_color(color))
                        .child(if failed {
                            "Transaction failed: nothing else will run until you roll back"
                        } else {
                            "Transaction open: changes aren't visible to others until you commit"
                        })
                        .child(div().flex_1())
                        .when(!failed, |el| {
                            el.child(
                                Button::new("commit")
                                    .xsmall()
                                    .label("Commit")
                                    .on_click(cx.listener(|this, _, _, cx| this.end_txn(true, cx))),
                            )
                        })
                        .child(
                            Button::new("rollback")
                                .xsmall()
                                .ghost()
                                .label("Roll back")
                                .on_click(cx.listener(|this, _, _, cx| this.end_txn(false, cx))),
                        ),
                )
            })
            .when(!self.notices.is_empty(), |el| {
                el.child(
                    div()
                        .id("notices")
                        .max_h(px(90.))
                        .overflow_y_scroll()
                        .px_3()
                        .py_1()
                        .text_xs()
                        .font_family("Menlo")
                        .bg(crate::style::brand().opacity(0.07))
                        .border_b_1()
                        .border_color(theme.border)
                        .children(self.notices.iter().map(|n| div().child(n.clone()))),
                )
            })
            .when_some(self.error.clone(), |el, err| {
                el.child(
                    div()
                        .px_3()
                        .py_2()
                        .text_sm()
                        .font_family("Menlo")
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
                    .when_some(plan_view, |el, plan| el.child(plan))
                    .when(self.plan.is_none(), |el| el.child(DataTable::new(&self.table).stripe(true).small()))
                    .when(self.running, |el| {
                        el.child(
                            div()
                                .absolute()
                                .inset_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .bg(theme.background.opacity(0.55))
                                .child(crate::style::logo_spinner("query-spinner", 64.)),
                        )
                    }),
            )
            .child(
                div()
                    .px_3()
                    .py_1()
                    .text_xs()
                    .border_t_1()
                    .border_color(theme.border)
                    .text_color(theme.muted_foreground)
                    .child(self.status.clone()),
            );

        div()
            .size_full()
            .flex()
            .flex_col()
            .key_context(CONTEXT)
            .on_action(cx.listener(|this, _: &FormatSql, window, cx| this.format_sql(window, cx)))
            .on_action(cx.listener(|this, _: &ExportCsv, _, cx| this.export(false, cx)))
            .on_action(cx.listener(|this, _: &Explain, _, cx| this.explain(false, cx)))
            .on_action(cx.listener(|this, _: &ExplainAnalyze, _, cx| this.explain(true, cx)))
            .child(toolbar)
            .child(
                div().flex_1().min_h_0().child(
                    v_resizable("query-split")
                        .child(
                            resizable_panel()
                                .size(px(260.))
                                .child(h_resizable("editor-split")
                                    .child(resizable_panel().child(
                                    div()
                                        .size_full()
                                        // Tab accepts the highlighted completion, like Enter.
                                        .capture_action({
                                            let editor = self.editor.clone();
                                            move |_: &IndentInline, window, cx| {
                                                let accepted = editor.update(cx, |e, cx| {
                                                    e.completion_menu_state().open
                                                        && e.route_overlay_action(
                                                            Box::new(Enter { secondary: false, shift: false }),
                                                            window,
                                                            cx,
                                                        )
                                                });
                                                if accepted {
                                                    cx.stop_propagation();
                                                }
                                            }
                                        })
                                        .child(Editor::new(&self.editor).bordered(false).h_full()),
                                    ))
                                    .child(
                                        resizable_panel()
                                            .size(px(280.))
                                            .size_range(px(160.)..px(600.))
                                            .child(tables_pane),
                                    ),
                                ),
                        )
                        .child(resizable_panel().child(results)),
                ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::statement_at;

    #[test]
    fn picks_statement_under_cursor() {
        let sql = "select 1;\nselect 2;\nselect 3";
        assert_eq!(statement_at(sql, 0), "select 1");
        assert_eq!(statement_at(sql, 12), "select 2");
        assert_eq!(statement_at(sql, sql.len()), "select 3");
    }

    #[test]
    fn cursor_after_semicolon_uses_previous() {
        let sql = "select 1;\n";
        assert_eq!(statement_at(sql, sql.len()), "select 1");
    }

    #[test]
    fn ignores_semicolons_in_strings_and_dollar_quotes() {
        let sql = "select ';' as a; select $$x;y$$";
        assert_eq!(statement_at(sql, 3), "select ';' as a");
        assert_eq!(statement_at(sql, sql.len() - 2), "select $$x;y$$");
    }
}
