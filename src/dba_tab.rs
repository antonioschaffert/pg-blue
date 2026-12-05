//! The Postgres DBA tab: server overview (version, uptime, sizes), roles,
//! sessions, locks, table maintenance (VACUUM / ANALYZE / REINDEX buttons),
//! indexes, extensions, settings and replication. Every action asks first.

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, StyledExt as _,
    button::{Button, ButtonVariants as _},
    menu::{DropdownMenu as _, PopupMenuItem},
    table::{DataTable, TableState},
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::{
    db::{self, SharedDb},
    results::ResultsDelegate,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Overview,
    Databases,
    Roles,
    Sessions,
    Locks,
    Tables,
    Indexes,
    Extensions,
    Settings,
    Replication,
}

impl Section {
    pub const ALL: [Section; 10] = [
        Section::Overview,
        Section::Databases,
        Section::Roles,
        Section::Sessions,
        Section::Locks,
        Section::Tables,
        Section::Indexes,
        Section::Extensions,
        Section::Settings,
        Section::Replication,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Section::Overview => "Overview",
            Section::Databases => "Databases",
            Section::Roles => "Roles & users",
            Section::Sessions => "Sessions",
            Section::Locks => "Locks",
            Section::Tables => "Tables & maintenance",
            Section::Indexes => "Indexes",
            Section::Extensions => "Extensions",
            Section::Settings => "Settings",
            Section::Replication => "Replication",
        }
    }

    pub fn sql(self) -> &'static str {
        match self {
            Section::Overview => OVERVIEW_SQL,
            Section::Databases => "SELECT d.datname AS database, pg_get_userbyid(d.datdba) AS owner,
       pg_size_pretty(pg_database_size(d.datname)) AS size,
       pg_encoding_to_char(d.encoding) AS encoding, d.datcollate AS collation,
       s.numbackends AS connections, d.datallowconn AS allow_connections, d.datconnlimit AS conn_limit,
       age(d.datfrozenxid) AS xid_age,
       round(100.0 * s.blks_hit / greatest(s.blks_hit + s.blks_read, 1), 2) AS cache_hit_pct,
       s.deadlocks, s.temp_files, pg_size_pretty(s.temp_bytes) AS temp_bytes
FROM pg_database d LEFT JOIN pg_stat_database s ON s.datid = d.oid
WHERE NOT d.datistemplate
ORDER BY pg_database_size(d.datname) DESC",
            Section::Roles => "SELECT r.rolname AS role, r.rolcanlogin AS can_login, r.rolsuper AS superuser,
       r.rolcreatedb AS create_db, r.rolcreaterole AS create_role, r.rolreplication AS replication,
       r.rolbypassrls AS bypass_rls, r.rolinherit AS inherit,
       CASE WHEN r.rolconnlimit < 0 THEN 'unlimited' ELSE r.rolconnlimit::text END AS conn_limit,
       r.rolvaliduntil AS password_expires,
       (SELECT string_agg(g.rolname, ', ' ORDER BY g.rolname) FROM pg_auth_members m
          JOIN pg_roles g ON g.oid = m.roleid WHERE m.member = r.oid) AS member_of,
       (SELECT count(*) FROM pg_stat_activity a WHERE a.usename = r.rolname) AS sessions
FROM pg_roles r
WHERE r.rolname !~ '^pg_'
ORDER BY r.rolcanlogin DESC, r.rolname",
            Section::Sessions => "SELECT pid, usename AS user, datname AS database, application_name AS app,
       client_addr, state, backend_type,
       date_trunc('second', now() - backend_start) AS connected_for,
       date_trunc('second', now() - xact_start) AS in_transaction_for,
       date_trunc('second', now() - query_start) AS query_running_for,
       wait_event_type, wait_event, pg_blocking_pids(pid) AS blocked_by,
       left(query, 300) AS query
FROM pg_stat_activity
WHERE pid <> pg_backend_pid()
ORDER BY (state = 'active') DESC, query_start NULLS LAST",
            Section::Locks => "SELECT l.pid, a.usename AS user, l.locktype, l.mode, l.granted,
       coalesce(l.relation::regclass::text, l.transactionid::text, l.virtualxid) AS object,
       pg_blocking_pids(l.pid) AS blocked_by,
       date_trunc('second', now() - a.query_start) AS running_for, left(a.query, 200) AS query
FROM pg_locks l LEFT JOIN pg_stat_activity a ON a.pid = l.pid
WHERE l.pid <> pg_backend_pid() AND (l.locktype = 'relation' OR NOT l.granted)
ORDER BY l.granted, l.pid",
            Section::Tables => "SELECT n.nspname AS schema, c.relname AS table,
       pg_size_pretty(pg_total_relation_size(c.oid)) AS total_size,
       pg_size_pretty(pg_relation_size(c.oid)) AS heap,
       pg_size_pretty(pg_indexes_size(c.oid)) AS indexes,
       s.n_live_tup AS live_rows, s.n_dead_tup AS dead_rows,
       round(100.0 * s.n_dead_tup / greatest(s.n_live_tup + s.n_dead_tup, 1), 1) AS dead_pct,
       greatest(s.last_vacuum, s.last_autovacuum) AS last_vacuum,
       greatest(s.last_analyze, s.last_autoanalyze) AS last_analyze,
       s.vacuum_count + s.autovacuum_count AS vacuums, s.seq_scan, s.idx_scan,
       age(c.relfrozenxid) AS xid_age
FROM pg_class c
JOIN pg_namespace n ON n.oid = c.relnamespace
LEFT JOIN pg_stat_user_tables s ON s.relid = c.oid
WHERE c.relkind IN ('r', 'm', 'p') AND n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname !~ '^pg_toast'
ORDER BY pg_total_relation_size(c.oid) DESC",
            Section::Indexes => "SELECT s.schemaname AS schema, s.relname AS table, s.indexrelname AS index,
       pg_size_pretty(pg_relation_size(s.indexrelid)) AS size, s.idx_scan AS scans,
       s.idx_tup_read AS tuples_read, i.indisunique AS unique, i.indisprimary AS primary,
       i.indisvalid AS valid, pg_get_indexdef(s.indexrelid) AS definition
FROM pg_stat_user_indexes s JOIN pg_index i ON i.indexrelid = s.indexrelid
ORDER BY pg_relation_size(s.indexrelid) DESC",
            Section::Extensions => "SELECT e.extname AS extension, e.extversion AS installed,
       a.default_version AS available, n.nspname AS schema,
       (e.extversion IS DISTINCT FROM a.default_version) AS update_available, a.comment
FROM pg_extension e
JOIN pg_namespace n ON n.oid = e.extnamespace
LEFT JOIN pg_available_extensions a ON a.name = e.extname
ORDER BY e.extname",
            Section::Settings => "SELECT name, setting, unit, category, source, pending_restart, short_desc
FROM pg_settings
WHERE source NOT IN ('default', 'override') OR name IN (
  'shared_buffers', 'work_mem', 'maintenance_work_mem', 'effective_cache_size', 'max_connections',
  'random_page_cost', 'statement_timeout', 'idle_in_transaction_session_timeout', 'autovacuum',
  'wal_level', 'max_wal_size', 'checkpoint_timeout', 'log_min_duration_statement')
ORDER BY category, name",
            Section::Replication => "SELECT 'replica' AS kind, application_name AS name, client_addr::text AS address, state,
       sync_state, pg_size_pretty(pg_wal_lsn_diff(pg_current_wal_lsn(), replay_lsn)) AS lag,
       replay_lag::text AS replay_lag
FROM pg_stat_replication
UNION ALL
SELECT 'slot', slot_name, slot_type, CASE WHEN active THEN 'active' ELSE 'inactive' END, database,
       pg_size_pretty(pg_wal_lsn_diff(pg_current_wal_lsn(), restart_lsn)), NULL
FROM pg_replication_slots
UNION ALL
SELECT 'this server', CASE WHEN pg_is_in_recovery() THEN 'standby (read replica)' ELSE 'primary' END,
       NULL, NULL, NULL, NULL, NULL",
        }
    }

    fn hint(self) -> &'static str {
        match self {
            Section::Overview => "The server at a glance.",
            Section::Databases => "Every database on this server. xid_age near 2 billion needs a VACUUM FREEZE.",
            Section::Roles => "Login users and group roles, with their attributes and memberships.",
            Section::Sessions => "Select a session, then cancel its query or end it.",
            Section::Locks => "Relation locks and waiting locks. Rows with granted = false are waiting.",
            Section::Tables => "Select a table, then run maintenance on it. VACUUM FULL and REINDEX lock the table.",
            Section::Indexes => "Indexes with 0 scans (that aren't unique) are candidates to drop. Select one to REINDEX it.",
            Section::Extensions => "Installed extensions. Select one with an update available to update it.",
            Section::Settings => "Settings changed from their defaults, plus the ones worth knowing.",
            Section::Replication => "Replicas, replication slots, and whether this server is a primary.",
        }
    }
}

const OVERVIEW_SQL: &str = "SELECT 'Version' AS item, split_part(version(), ',', 1) AS value
UNION ALL SELECT 'Server version number', current_setting('server_version_num')
UNION ALL SELECT 'Started', to_char(pg_postmaster_start_time(), 'YYYY-MM-DD HH24:MI:SS TZ')
UNION ALL SELECT 'Uptime', date_trunc('second', now() - pg_postmaster_start_time())::text
UNION ALL SELECT 'Role', CASE WHEN pg_is_in_recovery() THEN 'Standby (read replica)' ELSE 'Primary' END
UNION ALL SELECT 'Connected as', current_user || CASE WHEN (SELECT rolsuper FROM pg_roles WHERE rolname = current_user) THEN ' (superuser)' ELSE '' END
UNION ALL SELECT 'Current database', current_database() || ' · ' || pg_size_pretty(pg_database_size(current_database()))
UNION ALL SELECT 'All databases', count(*)::text || ' · ' || pg_size_pretty(sum(pg_database_size(datname))) FROM pg_database WHERE NOT datistemplate
UNION ALL SELECT 'Connections', (SELECT count(*) FROM pg_stat_activity)::text || ' of ' || current_setting('max_connections')
UNION ALL SELECT 'Active queries', (SELECT count(*) FROM pg_stat_activity WHERE state = 'active' AND pid <> pg_backend_pid())::text
UNION ALL SELECT 'Idle in transaction', (SELECT count(*) FROM pg_stat_activity WHERE state LIKE 'idle in transaction%')::text
UNION ALL SELECT 'Waiting on locks', (SELECT count(*) FROM pg_stat_activity WHERE cardinality(pg_blocking_pids(pid)) > 0)::text
UNION ALL SELECT 'Cache hit ratio', coalesce(round(100.0 * sum(blks_hit) / nullif(sum(blks_hit) + sum(blks_read), 0), 2)::text || '%', 'n/a') FROM pg_stat_database
UNION ALL SELECT 'Shared buffers', current_setting('shared_buffers')
UNION ALL SELECT 'Work mem', current_setting('work_mem')
UNION ALL SELECT 'Autovacuum', current_setting('autovacuum')
UNION ALL SELECT 'WAL level', current_setting('wal_level')
UNION ALL SELECT 'Data directory', coalesce(current_setting('data_directory', true), '(needs superuser)')
UNION ALL SELECT 'Timezone', current_setting('TimeZone')
UNION ALL SELECT 'Extensions', coalesce((SELECT string_agg(extname || ' ' || extversion, ', ' ORDER BY extname) FROM pg_extension), '')";

/// An action button: what it runs, and how to describe it.
struct Action {
    label: &'static str,
    tooltip: &'static str,
    /// SQL for the selected row; `None` if the row lacks what it needs.
    build: fn(&Row) -> Option<String>,
    /// Runs without a selection.
    global: bool,
    /// Locks or kills something: confirm as Critical.
    heavy: bool,
}

/// The selected row as (column, value) pairs.
struct Row(Vec<(String, Option<String>)>);

impl Row {
    fn get(&self, col: &str) -> Option<&str> {
        self.0.iter().find(|(c, _)| c == col).and_then(|(_, v)| v.as_deref())
    }

    fn table(&self) -> Option<String> {
        let d = db::Dialect::Postgres;
        Some(format!("{}.{}", d.ident(self.get("schema")?), d.ident(self.get("table")?)))
    }
}

fn actions(section: Section) -> &'static [Action] {
    match section {
        Section::Sessions => &[
            Action {
                label: "Cancel query",
                tooltip: "pg_cancel_backend: stops the running query, keeps the session",
                build: |r| Some(format!("SELECT pg_cancel_backend({})", r.get("pid")?.parse::<i32>().ok()?)),
                global: false,
                heavy: false,
            },
            Action {
                label: "Terminate session",
                tooltip: "pg_terminate_backend: ends the connection (its open transaction rolls back)",
                build: |r| Some(format!("SELECT pg_terminate_backend({})", r.get("pid")?.parse::<i32>().ok()?)),
                global: false,
                heavy: true,
            },
            Action {
                label: "End idle-in-transaction sessions",
                tooltip: "Terminates every session idle inside a transaction for more than 5 minutes",
                build: |_| Some("SELECT pid, usename, pg_terminate_backend(pid) AS terminated FROM pg_stat_activity WHERE state LIKE 'idle in transaction%' AND state_change < now() - interval '5 minutes' AND pid <> pg_backend_pid()".into()),
                global: true,
                heavy: true,
            },
        ],
        Section::Locks => &[Action {
            label: "Terminate session",
            tooltip: "Ends the session holding or waiting for this lock",
            build: |r| Some(format!("SELECT pg_terminate_backend({})", r.get("pid")?.parse::<i32>().ok()?)),
            global: false,
            heavy: true,
        }],
        Section::Tables => &[
            Action {
                label: "VACUUM",
                tooltip: "Reclaims dead rows for reuse. Doesn't block reads or writes",
                build: |r| Some(format!("VACUUM (VERBOSE) {}", r.table()?)),
                global: false,
                heavy: false,
            },
            Action {
                label: "VACUUM ANALYZE",
                tooltip: "VACUUM, then refresh the planner's statistics",
                build: |r| Some(format!("VACUUM (VERBOSE, ANALYZE) {}", r.table()?)),
                global: false,
                heavy: false,
            },
            Action {
                label: "ANALYZE",
                tooltip: "Refreshes the planner's statistics only (fast)",
                build: |r| Some(format!("ANALYZE VERBOSE {}", r.table()?)),
                global: false,
                heavy: false,
            },
            Action {
                label: "VACUUM FREEZE",
                tooltip: "Freezes old row versions (lowers xid_age). Doesn't block reads or writes",
                build: |r| Some(format!("VACUUM (VERBOSE, FREEZE) {}", r.table()?)),
                global: false,
                heavy: false,
            },
            Action {
                label: "VACUUM FULL",
                tooltip: "Rewrites the table to return space to the OS. LOCKS the table for the whole run",
                build: |r| Some(format!("VACUUM (VERBOSE, FULL, ANALYZE) {}", r.table()?)),
                global: false,
                heavy: true,
            },
            Action {
                label: "REINDEX",
                tooltip: "Rebuilds every index on the table, without blocking writes (CONCURRENTLY)",
                build: |r| Some(format!("REINDEX TABLE CONCURRENTLY {}", r.table()?)),
                global: false,
                heavy: true,
            },
            Action {
                label: "VACUUM ANALYZE database",
                tooltip: "VACUUM and ANALYZE every table in this database",
                build: |_| Some("VACUUM (ANALYZE)".into()),
                global: true,
                heavy: false,
            },
        ],
        Section::Indexes => &[Action {
            label: "REINDEX",
            tooltip: "Rebuilds the index without blocking writes (CONCURRENTLY)",
            build: |r| {
                let d = db::Dialect::Postgres;
                Some(format!("REINDEX INDEX CONCURRENTLY {}.{}", d.ident(r.get("schema")?), d.ident(r.get("index")?)))
            },
            global: false,
            heavy: true,
        }],
        Section::Extensions => &[Action {
            label: "Update extension",
            tooltip: "ALTER EXTENSION … UPDATE to the newest available version",
            build: |r| Some(format!("ALTER EXTENSION {} UPDATE", db::Dialect::Postgres.ident(r.get("extension")?))),
            global: false,
            heavy: false,
        }],
        Section::Settings => &[Action {
            label: "Reload configuration",
            tooltip: "pg_reload_conf(): applies postgresql.conf changes that don't need a restart",
            build: |_| Some("SELECT pg_reload_conf()".into()),
            global: true,
            heavy: false,
        }],
        Section::Databases | Section::Overview => &[Action {
            label: "Reset statistics",
            tooltip: "pg_stat_reset(): zeroes this database's usage counters (scans, dead rows…)",
            build: |_| Some("SELECT pg_stat_reset()".into()),
            global: true,
            heavy: true,
        }],
        Section::Roles | Section::Replication => &[],
    }
}

/// Asks the workspace to open SQL in a new query tab.
pub struct OpenSql {
    pub title: String,
    pub sql: String,
}

impl EventEmitter<OpenSql> for DbaTab {}

pub struct DbaTab {
    db: SharedDb,
    section: Section,
    table: Entity<TableState<ResultsDelegate>>,
    loading: bool,
    running: bool,
    status: SharedString,
    error: Option<SharedString>,
    /// Output of the last action (VACUUM VERBOSE notices, function results).
    output: Option<String>,
    generation: u64,
    _task: Option<Task<()>>,
}

impl DbaTab {
    pub fn new(db: SharedDb, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let table = cx.new(|cx| TableState::new(ResultsDelegate::new(), window, cx).cell_selectable(true));
        let mut this = Self {
            db,
            section: Section::Overview,
            table,
            loading: false,
            running: false,
            status: SharedString::default(),
            error: None,
            output: None,
            generation: 0,
            _task: None,
        };
        this.load(cx);
        this
    }

    pub fn title(&self) -> String {
        "DBA".into()
    }

    fn select(&mut self, section: Section, cx: &mut Context<Self>) {
        self.section = section;
        self.output = None;
        self.load(cx);
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        let sql = self.section.sql();
        let db = self.db.clone();
        self.generation += 1;
        let generation = self.generation;
        self.loading = true;
        self.error = None;
        cx.notify();
        let handle = db::spawn(async move { db.run(sql).await });
        self._task = Some(cx.spawn(async move |this, cx| {
            let result = handle.await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.loading = false;
                match result {
                    Ok(Ok(out)) => {
                        let set = out.result.unwrap_or_default();
                        this.status = format!("{} rows · {} ms", set.rows.len(), out.elapsed.as_millis()).into();
                        this.table.update(cx, |t, cx| {
                            t.delegate_mut().set_result(set);
                            t.refresh(cx);
                            cx.notify();
                        });
                    }
                    Ok(Err(err)) => this.error = Some(crate::table_tab::format_error(&err).into()),
                    Err(err) => this.error = Some(err.to_string().into()),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn selected_row(&self, cx: &App) -> Option<Row> {
        let t = self.table.read(cx);
        let ix = t.selected_row().or_else(|| t.selected_cell().map(|(r, _)| r))?;
        let set = &t.delegate().set;
        let row = set.rows.get(ix)?;
        Some(Row(set.columns.iter().cloned().zip(row.iter().cloned()).collect()))
    }

    fn run_action(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(action) = actions(self.section).get(ix) else { return };
        if self.running {
            return;
        }
        let row = self.selected_row(cx).unwrap_or(Row(Vec::new()));
        let Some(sql) = (action.build)(&row) else {
            self.status = format!("Select a row first, then {}", action.label).into();
            cx.notify();
            return;
        };
        let prod = crate::style::is_production(&self.db.env, &self.db.label);
        let answer = window.prompt(
            if action.heavy || prod { PromptLevel::Critical } else { PromptLevel::Warning },
            &format!("{} on {}{}?", action.label, self.db.label, if prod { " (PRODUCTION)" } else { "" }),
            Some(&format!("{}\n\n{sql}", action.tooltip)),
            &[PromptButton::ok(action.label), PromptButton::cancel("Cancel")],
            cx,
        );
        let db = self.db.clone();
        let label = action.label;
        cx.spawn(async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            this.update(cx, |this, cx| {
                this.running = true;
                this.status = format!("{label}…").into();
                cx.notify();
            })
            .ok();
            let s = sql.clone();
            let result = db::spawn(async move { db.run(&s).await }).await;
            this.update(cx, |this, cx| {
                this.running = false;
                match result {
                    Ok(Ok(out)) => {
                        let mut text = format!("{sql};\n-- {} in {} ms\n", out.summary, out.elapsed.as_millis());
                        if let Some(set) = &out.result {
                            text.push_str(&crate::results::export_tsv(set));
                        }
                        for n in &out.notices {
                            text.push_str(n);
                            text.push('\n');
                        }
                        this.output = Some(text);
                        this.status = format!("{label}: done in {} ms", out.elapsed.as_millis()).into();
                        this.load(cx);
                    }
                    Ok(Err(err)) => this.error = Some(format!("{label} failed: {}", crate::table_tab::format_error(&err)).into()),
                    Err(err) => this.error = Some(err.to_string().into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

impl Render for DbaTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let brand = crate::style::brand();
        let section = self.section;
        let writes_ok = !self.db.read_only;
        let nav = div()
            .id("dba-nav")
            .w(px(190.))
            .h_full()
            .flex_shrink_0()
            .border_r_1()
            .border_color(theme.border)
            .py_2()
            .flex()
            .flex_col()
            .gap_0p5()
            .children(Section::ALL.iter().map(|s| {
                let s = *s;
                let active = s == section;
                div()
                    .id(SharedString::from(format!("dba-{}", s.title())))
                    .mx_2()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .text_sm()
                    .cursor_pointer()
                    .when(active, |d| d.bg(brand.opacity(0.16)).font_semibold())
                    .hover(|d| d.bg(theme.muted.opacity(0.5)))
                    .child(s.title())
                    .on_click(cx.listener(move |this, _, _, cx| this.select(s, cx)))
            }));

        let buttons = actions(section).iter().enumerate().map(|(i, a)| {
            let mut b = Button::new(("dba-action", i))
                .small()
                .label(a.label)
                .tooltip(if a.global { a.tooltip.to_string() } else { format!("Selected row: {}", a.tooltip) })
                .disabled(!writes_ok || self.running)
                .on_click(cx.listener(move |this, _, window, cx| this.run_action(i, window, cx)));
            b = if a.heavy { b.danger() } else { b.outline() };
            b
        });

        let header = div()
            .flex()
            .flex_col()
            .gap_1()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().text_base().font_semibold().child(section.title()))
                    .child(div().text_xs().text_color(theme.muted_foreground).child(section.hint()))
                    .child(div().flex_1())
                    .child({
                        let this = cx.entity().downgrade();
                        Button::new("dba-templates")
                            .small()
                            .ghost()
                            .icon(IconName::Plus)
                            .label("Templates")
                            .tooltip("Users, roles, grants, databases, extensions, settings: opens as editable SQL")
                            .dropdown_menu(move |mut menu, _, _| {
                                let ts = crate::manage::server_templates();
                                for (i, t) in ts.into_iter().enumerate() {
                                    if t.danger && i > 0 {
                                        menu = menu.separator();
                                    }
                                    let this = this.clone();
                                    let (title, sql) = (t.label.trim_end_matches('…').to_string(), t.sql);
                                    menu = menu.item(
                                        PopupMenuItem::new(t.label)
                                            .when(t.danger, |i| i.icon(IconName::TriangleAlert))
                                            .on_click(move |_, _, cx| {
                                                let (title, sql) = (title.clone(), format!("{sql}\n"));
                                                this.update(cx, |_, cx| cx.emit(OpenSql { title, sql })).ok();
                                            }),
                                    );
                                }
                                menu
                            })
                    })
                    .child(
                        Button::new("dba-reload")
                            .small()
                            .ghost()
                            .icon(IconName::RefreshCw)
                            .tooltip("Reload")
                            .loading(self.loading)
                            .on_click(cx.listener(|this, _, _, cx| this.load(cx))),
                    ),
            )
            .when(!actions(section).is_empty(), |el| {
                el.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_1p5()
                        .children(buttons)
                        .when(!writes_ok, |el| {
                            el.child(
                                div().text_xs().text_color(theme.muted_foreground).child("Read-only connection: actions are off"),
                            )
                        }),
                )
            });

        div()
            .size_full()
            .flex()
            .child(nav)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .child(header)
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
                            .when(self.loading || self.running, |el| {
                                el.child(
                                    div()
                                        .absolute()
                                        .inset_0()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .bg(theme.background.opacity(0.55))
                                        .child(crate::style::logo_spinner("dba-spinner", 64.)),
                                )
                            }),
                    )
                    .when_some(self.output.clone(), |el, out| {
                        el.child(
                            div()
                                .id("dba-output")
                                .max_h(px(180.))
                                .overflow_y_scroll()
                                .px_3()
                                .py_2()
                                .border_t_1()
                                .border_color(theme.border)
                                .bg(theme.muted.opacity(0.25))
                                .text_xs()
                                .font_family("Menlo")
                                .child(
                                    div()
                                        .flex()
                                        .justify_between()
                                        .child(div().font_semibold().child("Last action output"))
                                        .child(
                                            Button::new("dba-output-close")
                                                .xsmall()
                                                .ghost()
                                                .label("Hide")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.output = None;
                                                    cx.notify();
                                                })),
                                        ),
                                )
                                .children(out.lines().map(|l| div().child(l.to_string())).collect::<Vec<_>>()),
                        )
                    })
                    .child(
                        div()
                            .px_3()
                            .py_1()
                            .text_xs()
                            .border_t_1()
                            .border_color(theme.border)
                            .text_color(theme.muted_foreground)
                            .child(if self.loading { SharedString::from("Loading…") } else { self.status.clone() }),
                    ),
            )
    }
}

#[cfg(test)]
mod live {
    /// Every DBA section query runs, and maintenance SQL builds for a table:
    /// `PGBLUE_LIVE_PG=postgres://you@localhost:5432/shop cargo test dba_live -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn dba_live() {
        let url = std::env::var("PGBLUE_LIVE_PG").expect("PGBLUE_LIVE_PG");
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let db = crate::db::Db::connect(crate::config::ConnectionConfig { url, ..Default::default() }).await.unwrap();
            for s in super::Section::ALL {
                let out = db.run(s.sql()).await.unwrap_or_else(|e| panic!("{}: {e:#}", s.title()));
                println!("OK {} ({})", s.title(), out.summary);
            }
            let row = super::Row(vec![("schema".into(), Some("public".into())), ("table".into(), Some("orders".into()))]);
            for a in super::actions(super::Section::Tables).iter().filter(|a| !a.heavy) {
                let sql = (a.build)(&row).unwrap();
                let out = db.run(&sql).await.unwrap_or_else(|e| panic!("{sql}: {e:#}"));
                println!("OK {sql} ({} notices)", out.notices.len());
            }
        });
    }
}
