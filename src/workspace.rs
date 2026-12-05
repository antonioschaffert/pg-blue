//! The connected window: schema sidebar with instant filtering on the left,
//! tabs of table browsers and SQL editors on the right.

use std::{cell::RefCell, collections::HashSet, rc::Rc};

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _,
    menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem},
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
    query_tab::{QueryEdited, QueryTab},
    saved_queries::{self, SavedQuery},
    suggest::SuggestionCache,
    table_tab::{TableTab, format_error},
};

gpui_kit::actions!(
    workspace,
    [NewQuery, CloseTab, FocusFilter, NextTab, PrevTab, ReloadSchema]
);

const CONTEXT: &str = "Workspace";
/// Sidebar heading for starred relations (not a real schema name).
const STARRED: &str = "★ Starred";

pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new(key!("t"), NewQuery, Some(CONTEXT)),
        KeyBinding::new(key!("w"), CloseTab, Some(CONTEXT)),
        KeyBinding::new(key!("p"), FocusFilter, Some(CONTEXT)),
        KeyBinding::new(key!("k"), FocusFilter, Some(CONTEXT)),
        KeyBinding::new("ctrl-tab", NextTab, Some(CONTEXT)),
        KeyBinding::new("ctrl-shift-tab", PrevTab, Some(CONTEXT)),
        KeyBinding::new(key!("shift-r"), ReloadSchema, Some(CONTEXT)),
        // gpui-kit ships ShowCompletions unbound; open the menu on demand.
        KeyBinding::new(
            "ctrl-space",
            gpui_kit::component::input::ShowCompletions,
            Some("Input && mode == editor"),
        ),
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
    Dba(Entity<crate::dba_tab::DbaTab>),
}

impl Tab {
    fn title(&self, cx: &App) -> String {
        match self {
            Tab::Table(t) => t.read(cx).title(),
            Tab::Query(q) => q.read(cx).title.clone(),
            Tab::Dba(d) => d.read(cx).title(),
        }
    }
}

#[derive(Clone)]
enum SidebarRow {
    Schema { name: String, count: usize, collapsed: bool },
    Relation { schema: String, name: String, kind: RelKind, rows: i64, expanded: bool, starred: bool },
    /// A column under an expanded relation.
    Column { name: String, data_type: String, pk: bool, fk: Option<String>, not_null: bool, comment: Option<String> },
}

pub struct Workspace {
    db: SharedDb,
    schema: SharedSchema,
    schema_loading: bool,
    schema_error: Option<SharedString>,
    /// When the shown schema came from the on-disk cache: its age, until the
    /// live schema replaces it.
    schema_cached_at: Option<u64>,
    filter: Entity<InputState>,
    collapsed: HashSet<String>,
    /// Relations expanded to show their columns, as (schema, name).
    expanded: HashSet<(String, String)>,
    rows: Rc<Vec<SidebarRow>>,
    selected_row: Option<usize>,
    list_scroll: UniformListScrollHandle,
    tabs: Vec<Tab>,
    active: usize,
    query_counter: usize,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
    _task: Option<Task<()>>,
    _json_task: Option<Task<()>>,
    suggestions: Rc<RefCell<SuggestionCache>>,
    /// Pending debounced autosave of the query tabs.
    _save_task: Option<Task<()>>,
    /// Subscriptions to each query tab's edits, kept alive with the tab.
    _query_subs: Vec<Subscription>,
    /// Objects being described on demand (Salesforce), so each goes once.
    describing: HashSet<String>,
    _describe_tasks: Vec<Task<()>>,
    _schema_cache_task: Option<Task<()>>,
    /// Starred (schema, relation) pairs, pinned at the top of the sidebar.
    favorites: std::collections::BTreeSet<(String, String)>,
}

impl Workspace {
    pub fn new(db: SharedDb, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let label = db.label.clone();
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
            schema_cached_at: None,
            filter,
            collapsed: HashSet::new(),
            expanded: HashSet::new(),
            rows: Rc::new(Vec::new()),
            selected_row: None,
            list_scroll: UniformListScrollHandle::new(),
            tabs: Vec::new(),
            active: 0,
            query_counter: 0,
            focus_handle: cx.focus_handle(),
            _subscriptions: subscriptions,
            _task: None,
            _json_task: None,
            suggestions: Rc::new(RefCell::new(SuggestionCache::open(&label))),
            _save_task: None,
            _query_subs: Vec::new(),
            describing: HashSet::new(),
            _describe_tasks: Vec::new(),
            _schema_cache_task: None,
            favorites: crate::favorites::load(&label),
        };
        // Show the last known schema right away; the live one replaces it.
        if let Some((cached, saved_at)) = crate::schema_cache::load(&label) {
            if cached.dialect == this.db.dialect {
                this.collapse_if_many(&cached);
                *this.schema.borrow_mut() = cached;
                this.schema_cached_at = Some(saved_at);
                this.rebuild_rows(cx);
            }
        }
        this.reload_schema(cx);
        // Reopen the query tabs saved for this connection, or start a fresh one.
        let saved = saved_queries::load(&label);
        if saved.tabs.is_empty() {
            this.new_query(window, cx);
        } else {
            for q in saved.tabs {
                this.open_query(Some(q.title), q.sql, window, cx);
            }
            this.active = 0;
        }
        this
    }

    pub fn label(&self) -> &str {
        &self.db.label
    }

    /// The connection's badge (picked on the connect form, or guessed from its name).
    pub fn badge(&self) -> Option<crate::style::Badge> {
        crate::style::badge_for(&self.db.env, &self.db.label)
    }

    /// Saves every query tab for this connection, ~0.5s after the last change.
    fn schedule_save(&mut self, cx: &mut Context<Self>) {
        self._save_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(std::time::Duration::from_millis(500)).await;
            this.update(cx, |this, cx| this.save_queries_now(cx)).ok();
        }));
    }

    /// Writes the query tabs to disk immediately (also used when closing).
    pub fn save_queries_now(&mut self, cx: &App) {
        let tabs: Vec<SavedQuery> = self
            .tabs
            .iter()
            .filter_map(|t| match t {
                Tab::Query(q) => {
                    let q = q.read(cx);
                    Some(SavedQuery { title: q.title.clone(), sql: q.sql(cx) })
                }
                Tab::Table(_) | Tab::Dba(_) => None,
            })
            .collect();
        if let Err(err) = saved_queries::save(&self.db.label, tabs) {
            eprintln!("could not save queries: {err}");
        }
    }

    /// Samples json/jsonb columns in the background for key completion.
    fn load_json_shapes(&mut self, columns: Vec<db::JsonColumn>, cx: &mut Context<Self>) {
        if columns.is_empty() {
            self._json_task = None;
            return;
        }
        let db = self.db.clone();
        let handle = db::spawn(async move { db.load_json_shapes(columns).await });
        self._json_task = Some(cx.spawn(async move |this, cx| {
            let Ok(shapes) = handle.await else { return };
            this.update(cx, |this, _| this.schema.borrow_mut().json = shapes).ok();
        }));
    }

    /// Collapse everything but the default schema when there are many.
    fn collapse_if_many(&mut self, schema: &Schema) {
        if self.schema.borrow().schemas.is_empty() && schema.schemas.len() > 3 {
            let default = schema.default_schema().to_string();
            self.collapsed = schema.schemas.keys().filter(|s| **s != default).cloned().collect();
        }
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
                    Ok(Ok(mut schema)) => {
                        this.collapse_if_many(&schema);
                        // Keep fields already described on demand (Salesforce)
                        // when the fresh listing doesn't include them.
                        {
                            let old = this.schema.borrow();
                            for rels in schema.schemas.values_mut() {
                                for r in rels.iter_mut().filter(|r| r.columns.is_empty()) {
                                    if let Some(o) = old.find(Some(&r.schema), &r.name) {
                                        r.columns = o.columns.clone();
                                    }
                                }
                            }
                            for (k, v) in &old.sf_parents {
                                schema.sf_parents.entry(k.clone()).or_insert_with(|| v.clone());
                            }
                            for (k, v) in &old.sf_children {
                                schema.sf_children.entry(k.clone()).or_insert_with(|| v.clone());
                            }
                        }
                        crate::schema_cache::save(&this.db.label, &schema);
                        this.schema_cached_at = None;
                        let json_columns = schema.json_columns();
                        let json = std::mem::take(&mut this.schema.borrow_mut().json);
                        *this.schema.borrow_mut() = schema;
                        this.schema.borrow_mut().json = json;
                        this.load_json_shapes(json_columns, cx);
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

    /// Stars or unstars a relation.
    fn toggle_favorite(&mut self, schema: String, name: String, cx: &mut Context<Self>) {
        let key = (schema, name);
        if !self.favorites.remove(&key) {
            self.favorites.insert(key);
        }
        crate::favorites::save(&self.db.label, &self.favorites);
        self.rebuild_rows(cx);
        cx.notify();
    }

    fn rebuild_rows(&mut self, cx: &App) {
        let query = self.filter.read(cx).value().trim().to_lowercase();
        let schema = self.schema.borrow();
        let mut rows = Vec::new();
        // Starred relations first, under their own heading.
        let starred: Vec<&crate::db::Relation> = self
            .favorites
            .iter()
            .filter_map(|(s, n)| schema.find(Some(s), n))
            .filter(|r| query.is_empty() || fuzzy_match(&r.name.to_lowercase(), &query))
            .collect();
        if !starred.is_empty() {
            let collapsed = query.is_empty() && self.collapsed.contains(STARRED);
            rows.push(SidebarRow::Schema { name: STARRED.into(), count: starred.len(), collapsed });
            if !collapsed {
                for r in starred {
                    rows.push(SidebarRow::Relation {
                        schema: r.schema.clone(),
                        name: r.name.clone(),
                        kind: r.kind,
                        rows: r.estimated_rows,
                        expanded: false,
                        starred: true,
                    });
                }
            }
        }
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
                    let key = (r.schema.clone(), r.name.clone());
                    let expanded = self.expanded.contains(&key);
                    rows.push(SidebarRow::Relation {
                        schema: r.schema.clone(),
                        name: r.name.clone(),
                        kind: r.kind,
                        rows: r.estimated_rows,
                        expanded,
                        starred: self.favorites.contains(&key),
                    });
                    if expanded {
                        let pk = schema.primary_keys.get(&key);
                        for c in &r.columns {
                            let fk = schema
                                .foreign_keys
                                .iter()
                                .find(|f| {
                                    f.from_schema == r.schema
                                        && f.from_table == r.name
                                        && f.from_columns.iter().any(|fc| fc == &c.name)
                                })
                                .map(|f| f.to_table.clone());
                            rows.push(SidebarRow::Column {
                                name: c.name.clone(),
                                data_type: c.data_type.clone(),
                                pk: pk.is_some_and(|pk| pk.contains(&c.name)),
                                fk,
                                not_null: c.not_null,
                                comment: c.comment.clone().or_else(|| {
                                    schema.enums.get(&c.data_type).map(|v| format!("one of: {}", v.join(", ")))
                                }),
                            });
                        }
                    }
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
            SidebarRow::Column { name, .. } => {
                cx.write_to_clipboard(ClipboardItem::new_string(name));
            }
        }
        cx.notify();
    }

    /// Loads the fields of an object the driver listed without describing
    /// (Salesforce does this for most objects). No-op once columns are known.
    pub fn ensure_described(&mut self, name: &str, cx: &mut Context<Self>) {
        let needs = self.schema.borrow().find(None, name).is_some_and(|r| r.columns.is_empty());
        if !needs || !self.describing.insert(name.to_lowercase()) {
            return;
        }
        let db = self.db.clone();
        let n = name.to_string();
        let handle = db::spawn(async move { db.describe(&n).await });
        self._describe_tasks.push(cx.spawn(async move |this, cx| {
            let Ok(Some(Ok((rel, extra)))) = handle.await else { return };
            this.update(cx, |this, cx| {
                {
                    let mut schema = this.schema.borrow_mut();
                    if let Some(slot) = schema
                        .schemas
                        .get_mut(&rel.schema)
                        .and_then(|rs| rs.iter_mut().find(|r| r.name == rel.name))
                    {
                        slot.columns = rel.columns;
                    }
                    schema.foreign_keys.retain(|f| f.from_table != rel.name);
                    schema.foreign_keys.extend(extra.foreign_keys);
                    schema.primary_keys.extend(extra.primary_keys);
                    schema.sf_parents.extend(extra.sf_parents);
                    schema.sf_children.extend(extra.sf_children);
                }
                this.schedule_schema_cache(cx);
                this.rebuild_rows(cx);
                cx.notify();
            })
            .ok();
        }));
    }

    /// Saves the schema cache shortly after on-demand describes settle.
    fn schedule_schema_cache(&mut self, cx: &mut Context<Self>) {
        self._schema_cache_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(std::time::Duration::from_secs(2)).await;
            this.update(cx, |this, _| {
                if !this.schema_loading {
                    crate::schema_cache::save(&this.db.label, &this.schema.borrow());
                }
            })
            .ok();
        }));
    }

    /// Describes objects a query mentions (FROM targets and relationship
    /// paths), so completion has their fields.
    fn describe_query_objects(&mut self, sql: &str, cx: &mut Context<Self>) {
        if self.db.dialect != db::Dialect::Soql {
            return;
        }
        let names: Vec<String> = {
            let schema = self.schema.borrow();
            crate::completion::soql_objects(sql, &schema)
        };
        for n in names {
            self.ensure_described(&n, cx);
        }
    }

    /// Shows or hides a relation's columns in the sidebar.
    fn toggle_expanded(&mut self, schema: String, name: String, cx: &mut Context<Self>) {
        self.ensure_described(&name, cx);
        let key = (schema, name);
        if !self.expanded.remove(&key) {
            self.expanded.insert(key);
        }
        self.rebuild_rows(cx);
        cx.notify();
    }

    /// Right/Left arrow on the selected relation expands/collapses it.
    fn set_selected_expanded(&mut self, expand: bool, cx: &mut Context<Self>) {
        let Some(SidebarRow::Relation { schema, name, expanded, .. }) =
            self.selected_row.and_then(|ix| self.rows.get(ix)).cloned()
        else {
            return;
        };
        if expanded != expand {
            self.toggle_expanded(schema, name, cx);
        }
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
            self.ensure_described(&name, cx);
            let db = self.db.clone();
            let (columns, info, keys) = {
                let sch = self.schema.borrow();
                let rel = sch.find(Some(&schema), &name);
                let info: Vec<db::ColumnInfo> = rel.map(|r| r.columns.clone()).unwrap_or_default();
                let keys = sch.primary_keys.get(&(schema.clone(), name.clone())).cloned().unwrap_or_default();
                // Only tables are edited (not views).
                let keys = if rel.is_some_and(|r| r.kind == db::RelKind::Table) { keys } else { Vec::new() };
                (info.iter().map(|c| c.name.clone()).collect(), info, keys)
            };
            let tab = cx.new(|cx| TableTab::new(db, schema, name, rows, columns, info, keys, window, cx));
            self.tabs.push(Tab::Table(tab));
            self.active = self.tabs.len() - 1;
        }
        cx.notify();
    }

    fn open_dba(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ix) = self.tabs.iter().position(|t| matches!(t, Tab::Dba(_))) {
            self.active = ix;
        } else {
            let db = self.db.clone();
            let tab = cx.new(|cx| crate::dba_tab::DbaTab::new(db, window, cx));
            self._query_subs.push(cx.subscribe_in(&tab, window, |this, _, ev: &crate::dba_tab::OpenSql, window, cx| {
                this.open_query(Some(ev.title.clone()), ev.sql.clone(), window, cx);
            }));
            self.tabs.push(Tab::Dba(tab));
            self.active = self.tabs.len() - 1;
        }
        cx.notify();
    }

    fn new_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let initial = match (self.query_counter, self.db.dialect) {
            (0, db::Dialect::Soql) => "SELECT Id, Name FROM Account ORDER BY CreatedDate DESC LIMIT 20\n",
            (0, _) => "select now();\n",
            _ => "",
        };
        self.open_query(None, initial.to_string(), window, cx);
    }

    /// Opens a query tab with schema-built suggestions for a table, served from
    /// the on-disk cache when the table hasn't changed since they were built.
    fn suggest_queries(
        &mut self,
        schema_name: &str,
        name: &str,
        regenerate: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (suggestions, cached) = {
            let schema = self.schema.borrow();
            let Some(rel) = schema.find(Some(schema_name), name) else { return };
            if rel.columns.is_empty() && self.db.dialect == db::Dialect::Soql {
                drop(schema);
                self.ensure_described(name, cx);
                let header = format!("-- Loading the fields of {name}… right-click \u{2192} Suggest queries again in a moment.\n");
                self.open_query(Some(format!("{name} · suggestions")), header, window, cx);
                return;
            }
            let mut cache = self.suggestions.borrow_mut();
            if regenerate {
                cache.forget(rel);
            }
            cache.get(rel, &schema)
        };
        let header = format!(
            "-- Suggested queries for {schema_name}.{name}{}\n-- Put the cursor in one and press Cmd+Enter.\n\n",
            if cached { " (cached)" } else { "" }
        );
        let body = suggestions
            .iter()
            .map(|s| format!("-- {}\n{}", s.title, s.sql))
            .collect::<Vec<_>>()
            .join("\n\n");
        self.open_query(Some(format!("{name} · suggestions")), format!("{header}{body}\n"), window, cx);
    }

    /// Opens a query tab with the relation's CREATE script (Postgres).
    fn show_ddl(&mut self, schema: String, name: String, window: &mut Window, cx: &mut Context<Self>) {
        let db = self.db.clone();
        let (s, n) = (schema.clone(), name.clone());
        let handle = db::spawn(async move { db.ddl(&s, &n).await });
        cx.spawn_in(window, async move |this, cx| {
            let text = match handle.await {
                Ok(Some(Ok(ddl))) => ddl,
                Ok(Some(Err(err))) => format!("-- Couldn't read the definition of {schema}.{name}: {err:#}\n"),
                _ => return,
            };
            this.update_in(cx, |this, window, cx| this.open_query(Some(format!("{name} · DDL")), text, window, cx))
                .ok();
        })
        .detach();
    }

    /// Opens a tab with one write template (INSERT / UPDATE / DELETE) for a table.
    fn write_template(&mut self, schema_name: &str, name: &str, kind: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.db.dialect.allows_writes() {
            return;
        }
        let found = {
            let schema = self.schema.borrow();
            let Some(rel) = schema.find(Some(schema_name), name) else { return };
            crate::suggest::suggest(rel, &schema).into_iter().find(|s| s.title.starts_with(kind))
        };
        let (title, sql) = match found {
            Some(s) => (format!("{} {name}", kind.to_uppercase()), format!("-- {}\n{}\n", s.title, s.sql)),
            None => (
                format!("{} {name}", kind.to_uppercase()),
                format!("-- No {kind} template for {schema_name}.{name}: it's a view, or has no primary key / id column.\n"),
            ),
        };
        self.open_query(Some(title), sql, window, cx);
    }

    /// Opens a new query tab, optionally titled, with `sql` in the editor.
    fn open_query(&mut self, title: Option<String>, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        self.query_counter += 1;
        let title = title.unwrap_or_else(|| format!("Query {}", self.query_counter));
        let initial = sql.as_str();
        let db = self.db.clone();
        let schema = self.schema.clone();
        let tab = cx.new(|cx| QueryTab::new(db, schema, title, initial, window, cx));
        self._query_subs.push(cx.subscribe(&tab, |this, tab, _: &QueryEdited, cx| {
            this.schedule_save(cx);
            let sql = tab.read(cx).sql(cx);
            this.describe_query_objects(&sql, cx);
        }));
        let sql_now = tab.read(cx).sql(cx);
        self.describe_query_objects(&sql_now, cx);
        let focus = tab.read(cx).editor_focus(cx);
        window.focus(&focus, cx);
        self.tabs.push(Tab::Query(tab));
        self.active = self.tabs.len() - 1;
        self.schedule_save(cx);
        cx.notify();
    }

    fn close_tab(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix >= self.tabs.len() {
            return;
        }
        let was_query = matches!(self.tabs.remove(ix), Tab::Query(_));
        if self.active >= self.tabs.len() {
            self.active = self.tabs.len().saturating_sub(1);
        } else if self.active > ix {
            self.active -= 1;
        }
        if was_query {
            // Closing a query tab removes it from the saved set.
            self.save_queries_now(cx);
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
        self.suggestions.borrow_mut().clear();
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
        let writes = self.db.dialect.allows_writes() && !self.db.read_only;
        let is_pg = self.db.dialect == db::Dialect::Postgres;
        let shared_schema = self.schema.clone();
        let theme = cx.theme().clone();
        let rows = self.rows.clone();
        let selected = self.selected_row;
        let (n_tables, n_schemas) = {
            let s = self.schema.borrow();
            (s.relations().count(), s.schemas.len())
        };

        let workspace = cx.entity().downgrade();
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
                                )
                                .into_any_element(),
                            SidebarRow::Column { name, data_type, pk, fk, not_null, comment } => {
                                let badge = |text: &'static str, color: Hsla| {
                                    div()
                                        .px_1()
                                        .rounded_sm()
                                        .text_size(px(9.))
                                        .font_bold()
                                        .text_color(color)
                                        .bg(color.opacity(0.15))
                                        .child(text)
                                };
                                base.h(px(22.))
                                    .pl(px(46.))
                                    .text_xs()
                                    .font_family("Menlo")
                                    .tooltip({
                                        let tip = format!(
                                            "{name}  {data_type}{}{}{}\nClick to copy the name",
                                            if *not_null { "  NOT NULL" } else { "" },
                                            fk.as_ref().map(|t| format!("  → {t}")).unwrap_or_default(),
                                            comment.as_ref().map(|c| format!("\n{c}")).unwrap_or_default()
                                        );
                                        move |window, cx| gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
                                    })
                                    .child(div().flex_1().min_w_0().truncate().child(name.clone()))
                                    .when(*pk, |el| el.child(badge("PK", theme.yellow)))
                                    .when(fk.is_some(), |el| el.child(badge("FK", theme.cyan)))
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .max_w(px(110.))
                                            .truncate()
                                            .text_color(theme.muted_foreground.opacity(0.75))
                                            .child(short_type(data_type)),
                                    )
                                    .into_any_element()
                            }
                            SidebarRow::Relation { name, kind, rows, schema: rel_schema, expanded, starred } => base
                                .pl_1()
                                .child({
                                    let (s, n) = (rel_schema.clone(), name.clone());
                                    div()
                                        .id(("expand", ix))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .size(px(18.))
                                        .rounded_sm()
                                        .hover(|s| s.bg(theme.sidebar_border))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.toggle_expanded(s.clone(), n.clone(), cx);
                                        }))
                                        .child(
                                            Icon::new(if *expanded { IconName::ChevronDown } else { IconName::ChevronRight })
                                                .xsmall()
                                                .text_color(theme.muted_foreground),
                                        )
                                })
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
                                .when(*starred, |el| {
                                    el.child(Icon::new(IconName::Star).xsmall().text_color(theme.yellow))
                                })
                                .when(*rows > 0, |el| {
                                    el.child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground.opacity(0.6))
                                            .child(short_count(*rows)),
                                    )
                                })
                                .context_menu({
                                    let workspace = workspace.clone();
                                    let writes = writes;
                                    let is_starred = *starred;
                                    let is_pg = is_pg;
                                    let (rel_schema, name) = (rel_schema.clone(), name.clone());
                                    let shared_schema = shared_schema.clone();
                                    move |menu: PopupMenu, window, cx| {
                                        let manage = if writes {
                                            let sch = shared_schema.borrow();
                                            sch.find(Some(&rel_schema), &name)
                                                .map(|r| crate::manage::templates(r, &sch))
                                                .unwrap_or_default()
                                                .into_iter()
                                                .map(|t| (t.label, t.sql, t.danger))
                                                .collect::<Vec<_>>()
                                        } else {
                                            Vec::new()
                                        };
                                        let manage = Rc::new(manage);
                                        let (ws1, ws2, ws3) = (workspace.clone(), workspace.clone(), workspace.clone());
                                        let (s1, n1) = (rel_schema.clone(), name.clone());
                                        let (s2, n2) = (rel_schema.clone(), name.clone());
                                        let (s3, n3) = (rel_schema.clone(), name.clone());
                                        let write = |label: &'static str, kind: &'static str| {
                                            let ws = workspace.clone();
                                            let (s, n) = (rel_schema.clone(), name.clone());
                                            PopupMenuItem::new(label).on_click(move |_, window, cx| {
                                                ws.update(cx, |ws, cx| ws.write_template(&s, &n, kind, window, cx)).ok();
                                            })
                                        };
                                        menu.item(
                                            PopupMenuItem::new("Suggest queries")
                                                .icon(IconName::Search)
                                                .on_click(move |_, window, cx| {
                                                    ws1.update(cx, |ws, cx| ws.suggest_queries(&s1, &n1, false, window, cx)).ok();
                                                }),
                                        )
                                        // Salesforce is read-only: no write templates.
                                        .when(writes, |m| {
                                            m.item(write("New INSERT", "Insert"))
                                                .item(write("New UPDATE", "Update"))
                                                .item(write("New DELETE", "Delete"))
                                        })
                                        .when(!manage.is_empty(), |m| {
                                            let manage = manage.clone();
                                            let ws = workspace.clone();
                                            let n = name.clone();
                                            m.submenu("Manage (ALTER, index, drop…)", window, cx, move |mut sub, _, _| {
                                                for (i, (label, sql, danger)) in manage.iter().enumerate() {
                                                    if *danger && i > 0 && !manage[i - 1].2 {
                                                        sub = sub.separator();
                                                    }
                                                    let ws = ws.clone();
                                                    let (sql, title) = (sql.clone(), format!("{} {}", label.trim_end_matches('…'), n));
                                                    sub = sub.item(
                                                        PopupMenuItem::new(*label)
                                                            .when(*danger, |i| i.icon(IconName::TriangleAlert))
                                                            .on_click(move |_, window, cx| {
                                                                ws.update(cx, |ws, cx| ws.open_query(Some(title.clone()), format!("{sql}\n"), window, cx)).ok();
                                                            }),
                                                    );
                                                }
                                                sub
                                            })
                                        })
                                        .separator()
                                        .item(
                                            PopupMenuItem::new("Rebuild suggestions (skip cache)")
                                                .icon(IconName::RefreshCw)
                                                .on_click(move |_, window, cx| {
                                                    ws2.update(cx, |ws, cx| ws.suggest_queries(&s2, &n2, true, window, cx)).ok();
                                                }),
                                        )
                                        .separator()
                                        .when(is_pg, |m| {
                                            let ws = workspace.clone();
                                            let (s, n) = (rel_schema.clone(), name.clone());
                                            m.item(
                                                PopupMenuItem::new("Show definition (DDL)")
                                                    .icon(IconName::BookOpen)
                                                    .on_click(move |_, window, cx| {
                                                        ws.update(cx, |ws, cx| ws.show_ddl(s.clone(), n.clone(), window, cx)).ok();
                                                    }),
                                            )
                                        })
                                        .item({
                                            let ws = workspace.clone();
                                            let (s, n) = (rel_schema.clone(), name.clone());
                                            PopupMenuItem::new(if is_starred { "Unstar" } else { "Star (pin to top)" })
                                                .icon(IconName::Star)
                                                .on_click(move |_, _, cx| {
                                                    ws.update(cx, |ws, cx| ws.toggle_favorite(s.clone(), n.clone(), cx)).ok();
                                                })
                                        })
                                        .item(
                                            PopupMenuItem::new("Open table")
                                                .icon(IconName::LayoutDashboard)
                                                .on_click(move |_, window, cx| {
                                                    ws3.update(cx, |ws, cx| ws.open_table(s3.clone(), n3.clone(), 0, window, cx)).ok();
                                                }),
                                        )
                                    }
                                })
                                .into_any_element(),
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
                        img(crate::style::logo()).size(px(22.)).rounded_md().mr_1(),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .min_w_0()
                                    .when_some(self.badge(), |el, b| {
                                        el.child(
                                            div()
                                                .px_1p5()
                                                .rounded_sm()
                                                .text_xs()
                                                .font_bold()
                                                .text_color(gpui_kit::white())
                                                .bg(b.color)
                                                .child(b.label),
                                        )
                                    })
                                    .child(div().text_sm().font_semibold().truncate().child(self.db.label.clone())),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(match (self.schema_loading, self.schema_cached_at) {
                                        (true, Some(at)) => format!(
                                            "{n_tables} relations · cached {} · refreshing…",
                                            crate::schema_cache::age(at)
                                        ),
                                        (true, None) if n_tables == 0 => "Loading schema…".to_string(),
                                        (true, None) => format!("{n_tables} relations · refreshing…"),
                                        _ => format!("{n_tables} relations · {n_schemas} schemas"),
                                    }),
                            ),
                    )
                    .when(self.db.dialect == db::Dialect::Postgres, |el| {
                        el.child(
                            Button::new("pg-dba")
                                .xsmall()
                                .ghost()
                                .icon(IconName::Settings)
                                .tooltip("DBA: version, roles, sessions, locks, VACUUM / ANALYZE / REINDEX")
                                .on_click(cx.listener(|this, _, window, cx| this.open_dba(window, cx))),
                        )
                        .child(
                            Button::new("pg-health")
                                .xsmall()
                                .ghost()
                                .icon(IconName::ChartPie)
                                .tooltip("Activity & health: running queries, locks, bloat, indexes")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_query(Some("Activity & health".into()), crate::pg_health::script(), window, cx)
                                })),
                        )
                    })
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
                            "right" if this.filter.read(cx).value().is_empty() => this.set_selected_expanded(true, cx),
                            "left" if this.filter.read(cx).value().is_empty() => this.set_selected_expanded(false, cx),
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
            .when(self.schema_loading && self.rows.is_empty(), |el| {
                el.child(
                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap_3()
                        .child(crate::style::logo_spinner("schema-spinner", 56.))
                        .child(div().text_xs().text_color(theme.muted_foreground).child("Loading schema…")),
                )
            })
            .when(!(self.schema_loading && self.rows.is_empty()), |el| el.child(list))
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
            .bg(crate::style::tab_bar(theme.is_dark()))
            .border_b_1()
            .border_color(theme.border)
            .overflow_x_scroll()
            .children(self.tabs.iter().enumerate().map(|(ix, tab)| {
                let active = ix == self.active;
                let icon = match tab {
                    Tab::Table(_) => IconName::LayoutDashboard,
                    Tab::Query(_) => IconName::SquareTerminal,
                    Tab::Dba(_) => IconName::Settings,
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
                    .relative()
                    .when(active, |s| {
                        s.bg(crate::style::active_tab(theme.is_dark()))
                            .text_color(theme.tab_active_foreground)
                            .child(
                                div()
                                    .absolute()
                                    .left_0()
                                    .right_0()
                                    .bottom_0()
                                    .h(px(2.))
                                    .bg(crate::style::active_tab_line(theme.is_dark())),
                            )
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
            Some(Tab::Dba(d)) => d.clone().into_any_element(),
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

/// Shortens long Postgres type names for the narrow sidebar.
fn short_type(t: &str) -> String {
    t.replace("timestamp with time zone", "timestamptz")
        .replace("timestamp without time zone", "timestamp")
        .replace("character varying", "varchar")
        .replace("double precision", "float8")
}

fn short_count(n: i64) -> String {
    match n {
        n if n >= 1_000_000_000 => format!("{:.1}B", n as f64 / 1e9),
        n if n >= 1_000_000 => format!("{:.1}M", n as f64 / 1e6),
        n if n >= 1_000 => format!("{:.1}k", n as f64 / 1e3),
        n => n.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::short_type;

    #[test]
    fn short_types() {
        assert_eq!(short_type("timestamp with time zone"), "timestamptz");
        assert_eq!(short_type("character varying(255)"), "varchar(255)");
        assert_eq!(short_type("integer"), "integer");
    }
}
