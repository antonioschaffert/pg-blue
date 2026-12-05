//! Browsing one table: paged rows with infinite scroll, a WHERE filter and
//! column sorting pushed down to Postgres.

use std::rc::Rc;

use gpui_kit::component::{
    ActiveTheme as _, IconName, Sizable as _,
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

pub struct TableTab {
    db: SharedDb,
    pub schema: String,
    pub name: String,
    estimated_rows: i64,
    /// Field names, needed for SOQL (no `SELECT *`).
    columns: Vec<String>,
    filter: Entity<InputState>,
    table: Entity<TableState<ResultsDelegate>>,
    order: Option<(String, ColumnSort)>,
    loading: bool,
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
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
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
            cx.subscribe(&table, |this, table, ev: &TableEvent, cx| {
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
            order: None,
            loading: false,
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
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let estimate = if self.estimated_rows > 0 {
            format!("~{} rows", group_thousands(self.estimated_rows))
        } else {
            String::new()
        };
        div()
            .size_full()
            .flex()
            .flex_col()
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
                    .child(format!("{estimate}  ·  double-click a cell to copy")),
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
