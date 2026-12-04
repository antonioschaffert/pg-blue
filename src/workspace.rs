//! The connected window: schema sidebar with instant filtering on the left,
//! tabs of table browsers and SQL editors on the right.

use std::{cell::RefCell, collections::HashSet, rc::Rc};

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState},
    resizable::{h_resizable, resizable_panel},
};
use gpui_kit::*;
use gpui_kit::component::StyledExt as _;
use gpui_kit::prelude::FluentBuilder as _;

use crate::{
    completion::SharedSchema,
    db::{self, RelKind, Schema, SharedDb},
    query_tab::QueryTab,
    table_tab::{TableTab, format_error},
};

gpui_kit::actions!(
    workspace,
    [NewQuery, CloseTab, FocusFilter, NextTab, PrevTab, ReloadSchema]
);

const CONTEXT: &str = "Workspace";

pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new(key!("t"), NewQuery, Some(CONTEXT)),
        KeyBinding::new(key!("w"), CloseTab, Some(CONTEXT)),
        KeyBinding::new(key!("p"), FocusFilter, Some(CONTEXT)),
        KeyBinding::new(key!("k"), FocusFilter, Some(CONTEXT)),
        KeyBinding::new("ctrl-tab", NextTab, Some(CONTEXT)),
        KeyBinding::new("ctrl-shift-tab", PrevTab, Some(CONTEXT)),
        KeyBinding::new(key!("shift-r"), ReloadSchema, Some(CONTEXT)),
    ]);
}

pub enum WorkspaceEvent {
    Disconnect,
}

impl EventEmitter<WorkspaceEvent> for Workspace {}

#[derive(Clone)]
enum Tab {
    Table(Entity<TableTab>),
    Query(Entity<QueryTab>),
}

impl Tab {
    fn title(&self, cx: &App) -> String {
        match self {
            Tab::Table(t) => t.read(cx).title(),
            Tab::Query(q) => q.read(cx).title.clone(),
        }
    }
}

#[derive(Clone)]
enum SidebarRow {
    Schema { name: String, count: usize, collapsed: bool },
    Relation { schema: String, name: String, kind: RelKind, rows: i64 },
}

pub struct Workspace {
    db: SharedDb,
    schema: SharedSchema,
    schema_loading: bool,
    schema_error: Option<SharedString>,
    filter: Entity<InputState>,
    collapsed: HashSet<String>,
    rows: Rc<Vec<SidebarRow>>,
    selected_row: Option<usize>,
    list_scroll: UniformListScrollHandle,
    tabs: Vec<Tab>,
    active: usize,
    query_counter: usize,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
    _task: Option<Task<()>>,
}

impl Workspace {
    pub fn new(db: SharedDb, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Jump to table…  (Cmd+P)"));
        let subscriptions = vec![cx.subscribe_in(
            &filter,
            window,
            |this, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::Change => {
                    this.rebuild_rows(cx);
                    this.selected_row = this.first_relation_row();
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    if let Some(ix) = this.selected_row.or_else(|| this.first_relation_row()) {
                        this.activate_row(ix, window, cx);
                    }
                }
                _ => {}
            },
        )];

        let mut this = Self {
            db,
            schema: Rc::new(RefCell::new(Schema::default())),
            schema_loading: false,
            schema_error: None,
            filter,
            collapsed: HashSet::new(),
            rows: Rc::new(Vec::new()),
            selected_row: None,
            list_scroll: UniformListScrollHandle::new(),
            tabs: Vec::new(),
            active: 0,
            query_counter: 0,
            focus_handle: cx.focus_handle(),
            _subscriptions: subscriptions,
            _task: None,
        };
        this.reload_schema(cx);
        this.new_query(window, cx);
        this
    }

    fn reload_schema(&mut self, cx: &mut Context<Self>) {
        self.schema_loading = true;
        self.schema_error = None;
        cx.notify();
        let db = self.db.clone();
        let handle = db::spawn(async move { db.load_schema().await });
        self._task = Some(cx.spawn(async move |this, cx| {
            let result = handle.await;
            this.update(cx, |this, cx| {
                this.schema_loading = false;
                match result {
                    Ok(Ok(schema)) => {
                        // Collapse everything but `public` on first load when
                        // there are many schemas.
                        if this.schema.borrow().schemas.is_empty() && schema.schemas.len() > 3 {
                            this.collapsed = schema
                                .schemas
                                .keys()
                                .filter(|s| *s != "public")
                                .cloned()
                                .collect();
                        }
                        *this.schema.borrow_mut() = schema;
                    }
                    Ok(Err(err)) => this.schema_error = Some(format_error(&err).into()),
                    Err(err) => this.schema_error = Some(err.to_string().into()),
                }
                this.rebuild_rows(cx);
                cx.notify();
            })
            .ok();
        }));
    }

    fn rebuild_rows(&mut self, cx: &App) {
        let query = self.filter.read(cx).value().trim().to_lowercase();
        let schema = self.schema.borrow();
        let mut rows = Vec::new();
        for (name, rels) in &schema.schemas {
            let matching: Vec<_> = rels
                .iter()
                .filter(|r| {
                    query.is_empty()
                        || fuzzy_match(&r.name.to_lowercase(), &query)
                        || fuzzy_match(&format!("{}.{}", r.schema, r.name).to_lowercase(), &query)
                })
                .collect();
            if matching.is_empty() && !query.is_empty() {
                continue;
            }
            // A filter always expands matching schemas.
            let collapsed = query.is_empty() && self.collapsed.contains(name);
            rows.push(SidebarRow::Schema {
                name: name.clone(),
                count: matching.len(),
                collapsed,
            });
            if !collapsed {
                let mut matching = matching;
                if !query.is_empty() {
                    // Prefix matches first, then shorter names.
                    matching.sort_by_key(|r| {
                        let n = r.name.to_lowercase();
                        (!n.starts_with(&query), !n.contains(&query), n.len())
                    });
                }
                for r in matching {
                    rows.push(SidebarRow::Relation {
                        schema: r.schema.clone(),
                        name: r.name.clone(),
                        kind: r.kind,
                        rows: r.estimated_rows,
                    });
                }
            }
        }
        self.rows = Rc::new(rows);
    }

    fn first_relation_row(&self) -> Option<usize> {
        self.rows
            .iter()
            .position(|r| matches!(r, SidebarRow::Relation { .. }))
    }

    fn activate_row(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.rows.get(ix).cloned() else { return };
        self.selected_row = Some(ix);
        match row {
            SidebarRow::Schema { name, .. } => {
                if !self.collapsed.remove(&name) {
                    self.collapsed.insert(name);
                }
                self.rebuild_rows(cx);
            }
            SidebarRow::Relation { schema, name, rows, .. } => {
                self.open_table(schema, name, rows, window, cx);
            }
        }
        cx.notify();
    }

    fn open_table(
        &mut self,
        schema: String,
        name: String,
        rows: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(ix) = self.tabs.iter().position(|t| match t {
            Tab::Table(t) => {
                let t = t.read(cx);
                t.schema == schema && t.name == name
            }
            _ => false,
        }) {
            self.active = ix;
        } else {
            let db = self.db.clone();
            let tab = cx.new(|cx| TableTab::new(db, schema, name, rows, window, cx));
            self.tabs.push(Tab::Table(tab));
            self.active = self.tabs.len() - 1;
        }
        cx.notify();
    }

    fn new_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.query_counter += 1;
        let title = format!("Query {}", self.query_counter);
        let initial = if self.query_counter == 1 { "select now();\n" } else { "" };
        let db = self.db.clone();
        let schema = self.schema.clone();
        let tab = cx.new(|cx| QueryTab::new(db, schema, title, initial, window, cx));
        let focus = tab.read(cx).editor_focus(cx);
        window.focus(&focus, cx);
        self.tabs.push(Tab::Query(tab));
        self.active = self.tabs.len() - 1;
        cx.notify();
    }

    fn close_tab(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix >= self.tabs.len() {
            return;
        }
        self.tabs.remove(ix);
        if self.active >= self.tabs.len() {
            self.active = self.tabs.len().saturating_sub(1);
        } else if self.active > ix {
            self.active -= 1;
        }
        cx.notify();
    }

    fn on_new_query(&mut self, _: &NewQuery, window: &mut Window, cx: &mut Context<Self>) {
        self.new_query(window, cx);
    }

    fn on_close_tab(&mut self, _: &CloseTab, _: &mut Window, cx: &mut Context<Self>) {
        self.close_tab(self.active, cx);
    }

    fn on_focus_filter(&mut self, _: &FocusFilter, window: &mut Window, cx: &mut Context<Self>) {
        self.filter.update(cx, |f, cx| {
            f.focus(window, cx);
            f.select_all(window, cx);
        });
    }

    fn on_next_tab(&mut self, _: &NextTab, _: &mut Window, cx: &mut Context<Self>) {
        if !self.tabs.is_empty() {
            self.active = (self.active + 1) % self.tabs.len();
            cx.notify();
        }
    }

    fn on_prev_tab(&mut self, _: &PrevTab, _: &mut Window, cx: &mut Context<Self>) {
        if !self.tabs.is_empty() {
            self.active = (self.active + self.tabs.len() - 1) % self.tabs.len();
            cx.notify();
        }
    }

    fn on_reload_schema(&mut self, _: &ReloadSchema, _: &mut Window, cx: &mut Context<Self>) {
        self.reload_schema(cx);
    }

    /// Up/Down in the filter box move the highlighted table.
    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let rels: Vec<usize> = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, r)| matches!(r, SidebarRow::Relation { .. }))
            .map(|(i, _)| i)
            .collect();
        if rels.is_empty() {
            return;
        }
        let pos = self
            .selected_row
            .and_then(|s| rels.iter().position(|r| *r == s))
            .map(|p| (p as isize + delta).clamp(0, rels.len() as isize - 1) as usize)
            .unwrap_or(0);
        self.selected_row = Some(rels[pos]);
        self.list_scroll
            .scroll_to_item(rels[pos], ScrollStrategy::Center);
        cx.notify();
    }

    fn render_sidebar(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let rows = self.rows.clone();
        let selected = self.selected_row;
        let (n_tables, n_schemas) = {
            let s = self.schema.borrow();
            (s.relations().count(), s.schemas.len())
        };

        let list = uniform_list(
            "relations",
            rows.len(),
            cx.processor(move |_this, range: std::ops::Range<usize>, _window, cx| {
                let theme = cx.theme();
                range
                    .map(|ix| {
                        let row = &rows[ix];
                        let is_selected = selected == Some(ix);
                        let base = div()
                            .id(ix)
                            .h(px(24.))
                            .w_full()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .px_2()
                            .rounded_md()
                            .text_sm()
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.sidebar_accent))
                            .when(is_selected, |s| {
                                s.bg(theme.sidebar_accent)
                                    .text_color(theme.sidebar_accent_foreground)
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.activate_row(ix, window, cx);
                            }));
                        match row {
                            SidebarRow::Schema { name, count, collapsed } => base
                                .mt_1()
                                .child(
                                    Icon::new(if *collapsed {
                                        IconName::ChevronRight
                                    } else {
                                        IconName::ChevronDown
                                    })
                                    .xsmall()
                                    .text_color(theme.muted_foreground),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .font_semibold()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(name.to_uppercase()),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground.opacity(0.7))
                                        .child(count.to_string()),
                                ),
                            SidebarRow::Relation { name, kind, rows, .. } => base
                                .pl_6()
                                .child(
                                    Icon::new(match kind {
                                        RelKind::Table => IconName::LayoutDashboard,
                                        RelKind::View | RelKind::MaterializedView => IconName::Eye,
                                        RelKind::Foreign => IconName::Globe,
                                    })
                                    .xsmall()
                                    .text_color(match kind {
                                        RelKind::Table => theme.blue,
                                        _ => theme.magenta,
                                    }),
                                )
                                .child(div().flex_1().truncate().child(name.clone()))
                                .when(*rows > 0, |el| {
                                    el.child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground.opacity(0.6))
                                            .child(short_count(*rows)),
                                    )
                                }),
                        }
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.list_scroll)
        .flex_1()
        .px_1();

        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.sidebar)
            .text_color(theme.sidebar_foreground)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .pt_2()
                    .child(
                        Icon::new(IconName::HardDrive)
                            .small()
                            .text_color(theme.primary),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(div().text_sm().font_semibold().truncate().child(self.db.label.clone()))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(format!("{n_tables} relations · {n_schemas} schemas")),
                            ),
                    )
                    .child(
                        Button::new("reload-schema")
                            .xsmall()
                            .ghost()
                            .icon(IconName::RefreshCw)
                            .tooltip("Reload schema (Cmd+Shift+R)")
                            .loading(self.schema_loading)
                            .on_click(cx.listener(|this, _, _, cx| this.reload_schema(cx))),
                    )
                    .child(
                        Button::new("disconnect")
                            .xsmall()
                            .ghost()
                            .icon(IconName::Close)
                            .tooltip("Disconnect")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(WorkspaceEvent::Disconnect))),
                    ),
            )
            .child(
                div()
                    .p_2()
                    .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                        match ev.keystroke.key.as_str() {
                            "down" => this.move_selection(1, cx),
                            "up" => this.move_selection(-1, cx),
                            _ => return,
                        }
                        cx.stop_propagation();
                    }))
                    .child(
                        Input::new(&self.filter)
                            .small()
                            .prefix(Icon::new(IconName::Search).xsmall().text_color(theme.muted_foreground))
                            .cleanable(true),
                    ),
            )
            .when_some(self.schema_error.clone(), |el, err| {
                el.child(div().px_3().py_2().text_xs().text_color(theme.danger).child(err))
            })
            .child(list)
            .child(
                div()
                    .p_2()
                    .border_t_1()
                    .border_color(theme.sidebar_border)
                    .child(
                        Button::new("new-query")
                            .small()
                            .ghost()
                            .w_full()
                            .icon(IconName::SquareTerminal)
                            .label("New query  ⌘T")
                            .on_click(cx.listener(|this, _, window, cx| this.new_query(window, cx))),
                    ),
            )
    }

    fn render_tab_bar(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        div()
            .id("tab-bar")
            .flex()
            .items_center()
            .h(px(34.))
            .bg(theme.tab_bar)
            .border_b_1()
            .border_color(theme.border)
            .overflow_x_scroll()
            .children(self.tabs.iter().enumerate().map(|(ix, tab)| {
                let active = ix == self.active;
                let icon = match tab {
                    Tab::Table(_) => IconName::LayoutDashboard,
                    Tab::Query(_) => IconName::SquareTerminal,
                };
                div()
                    .id(("tab", ix))
                    .group("tab")
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .h_full()
                    .pl_3()
                    .pr_1()
                    .text_sm()
                    .border_r_1()
                    .border_color(theme.border)
                    .cursor_pointer()
                    .when(active, |s| {
                        s.bg(theme.tab_active)
                            .text_color(theme.tab_active_foreground)
                            .border_b_2()
                            .border_color(theme.primary)
                    })
                    .when(!active, |s| s.text_color(theme.tab_foreground).hover(|s| s.bg(theme.tab_active.opacity(0.5))))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.active = ix;
                        cx.notify();
                    }))
                    .child(Icon::new(icon).xsmall().text_color(theme.muted_foreground))
                    .child(div().max_w(px(220.)).truncate().child(tab.title(cx)))
                    .child(
                        Button::new(("close", ix))
                            .xsmall()
                            .ghost()
                            .icon(IconName::Close)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.close_tab(ix, cx);
                            })),
                    )
            }))
            .child(
                div().px_1().child(
                    Button::new("add-tab")
                        .xsmall()
                        .ghost()
                        .icon(IconName::Plus)
                        .tooltip("New query (Cmd+T)")
                        .on_click(cx.listener(|this, _, window, cx| this.new_query(window, cx))),
                ),
            )
    }
}

impl Focusable for Workspace {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for Workspace {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let content: AnyElement = match self.tabs.get(self.active) {
            Some(Tab::Table(t)) => t.clone().into_any_element(),
            Some(Tab::Query(q)) => q.clone().into_any_element(),
            None => div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_2()
                .text_color(theme.muted_foreground)
                .child("Pick a table on the left, or press Cmd+T for a new query.")
                .into_any_element(),
        };

        div()
            .key_context(CONTEXT)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::on_new_query))
            .on_action(cx.listener(Self::on_close_tab))
            .on_action(cx.listener(Self::on_focus_filter))
            .on_action(cx.listener(Self::on_next_tab))
            .on_action(cx.listener(Self::on_prev_tab))
            .on_action(cx.listener(Self::on_reload_schema))
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(
                h_resizable("workspace-split")
                    .child(
                        resizable_panel()
                            .size(px(270.))
                            .size_range(px(180.)..px(520.))
                            .child(self.render_sidebar(cx)),
                    )
                    .child(
                        resizable_panel().child(
                            div()
                                .size_full()
                                .flex()
                                .flex_col()
                                .child(self.render_tab_bar(cx))
                                .child(div().flex_1().min_h_0().child(content)),
                        ),
                    ),
            )
    }
}

/// Subsequence match, so "ordit" finds "order_items".
fn fuzzy_match(haystack: &str, needle: &str) -> bool {
    if haystack.contains(needle) {
        return true;
    }
    let mut chars = haystack.chars();
    needle.chars().all(|n| chars.any(|h| h == n))
}

fn short_count(n: i64) -> String {
    match n {
        n if n >= 1_000_000_000 => format!("{:.1}B", n as f64 / 1e9),
        n if n >= 1_000_000 => format!("{:.1}M", n as f64 / 1e6),
        n if n >= 1_000 => format!("{:.1}k", n as f64 / 1e3),
        n => n.to_string(),
    }
}
