//! The SQL runner: an editor with schema-aware completion over a results grid.
//! Cmd/Ctrl+Enter runs the selection, or the statement under the cursor.

use std::rc::Rc;

use gpui_kit::component::{
    ActiveTheme as _, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{Editor, EditorState, InputEvent},
    resizable::{resizable_panel, v_resizable},
    table::{DataTable, TableEvent, TableState},
};
use gpui_kit::*;
use gpui_kit::prelude::FluentBuilder as _;

use crate::{
    completion::{SharedSchema, SqlCompletion},
    db::{self, SharedDb},
    results::ResultsDelegate,
    table_tab::format_error,
};

pub struct QueryTab {
    db: SharedDb,
    pub title: String,
    editor: Entity<EditorState>,
    table: Entity<TableState<ResultsDelegate>>,
    running: bool,
    status: SharedString,
    error: Option<SharedString>,
    last_sql: Option<String>,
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
            e.lsp_mut().completion_provider = Some(Rc::new(SqlCompletion { schema }));
            e
        });
        let table = cx.new(|cx| TableState::new(ResultsDelegate::new(), window, cx).cell_selectable(true));

        let subscriptions = vec![
            cx.subscribe_in(&editor, window, |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { secondary: true, .. } = ev {
                    this.run(window, cx);
                }
            }),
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

        Self {
            db,
            title,
            editor,
            table,
            running: false,
            status: "Cmd+Enter runs the statement under the cursor (or the selection)".into(),
            error: None,
            last_sql: None,
            _subscriptions: subscriptions,
            _task: None,
        }
    }

    pub fn editor_focus(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }

    pub fn run(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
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
        self.execute(sql, cx);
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
                match result {
                    Ok(Ok(outcome)) => {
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
                        this.error = Some(format_error(&err).into());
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
        let theme = cx.theme();
        let toolbar = div()
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py_1p5()
            .border_b_1()
            .border_color(theme.border)
            .child(
                Button::new("run")
                    .small()
                    .primary()
                    .icon(IconName::Play)
                    .label("Run")
                    .tooltip("Run statement (Cmd+Enter)")
                    .loading(self.running)
                    .on_click(cx.listener(|this, _, window, cx| this.run(window, cx))),
            )
            .when(self.running, |el| {
                el.child(
                    Button::new("cancel")
                        .small()
                        .ghost()
                        .label("Cancel")
                        .on_click(cx.listener(|this, _, _, cx| this.cancel(cx))),
                )
            })
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("Ctrl+Space or just type for completions"),
            );

        let results = div()
            .size_full()
            .flex()
            .flex_col()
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
                    .child(DataTable::new(&self.table).stripe(true).small()),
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
            .child(toolbar)
            .child(
                div().flex_1().min_h_0().child(
                    v_resizable("query-split")
                        .child(
                            resizable_panel()
                                .size(px(260.))
                                .child(Editor::new(&self.editor).bordered(false).h_full()),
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
