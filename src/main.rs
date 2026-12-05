/// A key binding on the platform modifier: Cmd on macOS, Ctrl on Windows/Linux.
#[cfg(target_os = "macos")]
macro_rules! key {
    ($k:literal) => {
        concat!("cmd-", $k)
    };
}
#[cfg(not(target_os = "macos"))]
macro_rules! key {
    ($k:literal) => {
        concat!("ctrl-", $k)
    };
}

mod completion;
mod config;
mod connect;
mod db;
mod dba_tab;
mod explain;
mod favorites;
mod format_sql;
mod grid_edit;
mod history;
mod json_shape;
mod manage;
mod pg_health;
mod query_tab;
mod results;
mod saved_queries;
mod schema_cache;
mod secrets;
mod style;
mod suggest;
mod table_tab;
mod workspace;

use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::*;

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, StyledExt as _,
    button::{Button, ButtonVariants as _},
};
use gpui_kit::prelude::FluentBuilder as _;

use crate::{
    config::ConnectionConfig,
    connect::{ConnectEvent, ConnectView},
    workspace::{Workspace, WorkspaceEvent},
};

gpui_kit::actions!(pg_blue, [Quit, NewWindow, NewConnection, CloseConnection]);

/// Switch to the n-th connection tab (Cmd+1..9).
#[derive(Clone, PartialEq, serde::Deserialize, gpui_kit::Action)]
#[action(namespace = pg_blue, no_json)]
struct SwitchConnection(usize);

/// One open database: its workspace (sidebar + tabs of tables and queries).
struct Connection {
    workspace: Entity<Workspace>,
    _subscription: Subscription,
}

/// The window: a strip of connection tabs on top, and below it either the
/// active connection's workspace or the connect screen (the "+" tab).
struct PgBlue {
    connections: Vec<Connection>,
    /// Index into `connections`, or `None` for the connect screen.
    active: Option<usize>,
    connect: Entity<ConnectView>,
    _connect_sub: Subscription,
}

impl PgBlue {
    fn new(auto_connect: Vec<(ConnectionConfig, bool)>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let connect = cx.new(|cx| ConnectView::new(window, cx));
        let _connect_sub = cx.subscribe_in(&connect, window, |this, _, ev: &ConnectEvent, window, cx| match ev {
            ConnectEvent::Connected(db) => this.add_connection(db.clone(), window, cx),
        });
        let this = Self { connections: Vec::new(), active: None, connect, _connect_sub };
        // Each auto-connect gets its own tab as it comes up.
        for (cfg, save) in auto_connect {
            let db_cfg = cfg.clone();
            let handle = crate::db::spawn(async move { crate::db::Db::connect(db_cfg).await });
            cx.spawn_in(window, async move |this, cx| {
                match handle.await {
                    Ok(Ok(db)) => {
                        if save {
                            let _ = config::remember(&cfg);
                        }
                        this.update_in(cx, |this, window, cx| this.add_connection(std::sync::Arc::new(db), window, cx))
                            .ok();
                    }
                    Ok(Err(err)) => eprintln!("could not connect to {}: {err:#}", cfg.display_name()),
                    Err(err) => eprintln!("could not connect to {}: {err}", cfg.display_name()),
                }
            })
            .detach();
        }
        this
    }

    fn add_connection(&mut self, db: crate::db::SharedDb, window: &mut Window, cx: &mut Context<Self>) {
        // Opening a connection that's already open just switches to it.
        if let Some(ix) = self.connections.iter().position(|c| c.workspace.read(cx).label() == db.label) {
            self.activate(Some(ix), window, cx);
            return;
        }
        let ws = cx.new(|cx| Workspace::new(db, window, cx));
        let id = ws.entity_id();
        let _subscription = cx.subscribe_in(&ws, window, move |this, _, ev: &WorkspaceEvent, window, cx| match ev {
            WorkspaceEvent::Disconnect => {
                if let Some(ix) = this.connections.iter().position(|c| c.workspace.entity_id() == id) {
                    this.confirm_close(ix, window, cx);
                }
            }
        });
        self.connections.push(Connection { workspace: ws, _subscription });
        self.activate(Some(self.connections.len() - 1), window, cx);
    }

    /// Asks before closing a connection tab; closes it on "Close".
    fn confirm_close(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(conn) = self.connections.get(ix) else { return };
        let ws = conn.workspace.clone();
        let label = ws.read(cx).label().to_string();
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("Close the connection to \u{201c}{label}\u{201d}?"),
            Some("Your query tabs are saved and reopen the next time you connect."),
            &[PromptButton::ok("Close"), PromptButton::cancel("Cancel")],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            this.update_in(cx, |this, window, cx| {
                // Look the tab up again: others may have closed meanwhile.
                if let Some(ix) = this.connections.iter().position(|c| c.workspace == ws) {
                    this.close_connection(ix, window, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn close_connection(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix >= self.connections.len() {
            return;
        }
        let conn = self.connections.remove(ix);
        conn.workspace.update(cx, |ws, cx| ws.save_queries_now(cx));
        let next = match self.active {
            _ if self.connections.is_empty() => None,
            Some(a) if a > ix => Some(a - 1),
            Some(a) if a == ix => Some(ix.min(self.connections.len() - 1)),
            other => other,
        };
        self.activate(next, window, cx);
    }

    fn activate(&mut self, ix: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        self.active = ix.filter(|i| *i < self.connections.len());
        let title = match self.active {
            Some(i) => {
                let ws = self.connections[i].workspace.read(cx);
                let label = ws.label().to_string();
                let env = ws.badge().map(|b| format!("[{}] ", b.label)).unwrap_or_default();
                format!("{env}pg-blue — {label}")
            }
            None => "pg-blue".to_string(),
        };
        window.set_window_title(&title);
        cx.notify();
    }

    fn on_new_connection(&mut self, _: &NewConnection, window: &mut Window, cx: &mut Context<Self>) {
        self.activate(None, window, cx);
    }

    fn on_close_connection(&mut self, _: &CloseConnection, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ix) = self.active {
            self.confirm_close(ix, window, cx);
        }
    }

    fn on_switch_connection(&mut self, action: &SwitchConnection, window: &mut Window, cx: &mut Context<Self>) {
        if action.0 < self.connections.len() {
            self.activate(Some(action.0), window, cx);
        }
    }

    fn render_connection_tabs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let dark = theme.is_dark();
        let tab = |id: ElementId, active: bool| {
            div()
                .id(id)
                .relative()
                .flex()
                .items_center()
                .gap_1p5()
                .h_full()
                .pl_3()
                .pr_1()
                .text_sm()
                .cursor_pointer()
                .border_r_1()
                .border_color(theme.border)
                .when(active, |s| {
                    s.bg(crate::style::active_tab(dark)).text_color(theme.foreground).child(
                        div().absolute().left_0().right_0().bottom_0().h(px(2.)).bg(crate::style::active_tab_line(dark)),
                    )
                })
                .when(!active, |s| s.text_color(theme.muted_foreground).hover(|s| s.bg(crate::style::row_hover(dark))))
        };
        div()
            .id("connection-tabs")
            .flex()
            .items_center()
            .h(px(34.))
            .flex_shrink_0()
            .bg(crate::style::tab_bar(dark))
            .border_b_1()
            .border_color(theme.border)
            .overflow_x_scroll()
            .children(self.connections.iter().enumerate().map(|(ix, c)| {
                let label = c.workspace.read(cx).label().to_string();
                let env = c.workspace.read(cx).badge();
                tab(("conn", ix).into(), self.active == Some(ix))
                    .on_click(cx.listener(move |this, _, window, cx| this.activate(Some(ix), window, cx)))
                    .child(match env {
                        Some(b) => div()
                            .px_1()
                            .rounded_sm()
                            .text_xs()
                            .font_bold()
                            .text_color(gpui_kit::white())
                            .bg(b.color)
                            .child(b.label)
                            .into_any_element(),
                        None => img(crate::style::logo()).size(px(16.)).rounded_sm().into_any_element(),
                    })
                    .child(div().max_w(px(220.)).truncate().child(label))
                    .child(
                        Button::new(("close-conn", ix))
                            .xsmall()
                            .ghost()
                            .icon(IconName::Close)
                            .tooltip("Disconnect")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.confirm_close(ix, window, cx);
                            })),
                    )
            }))
            .child(
                tab("conn-new".into(), self.active.is_none())
                    .pr_3()
                    .on_click(cx.listener(|this, _, window, cx| this.activate(None, window, cx)))
                    .child(Icon::new(IconName::Plus).xsmall())
                    .child(if self.connections.is_empty() { "Connect" } else { "New connection" }),
            )
    }
}

impl Render for PgBlue {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body: AnyElement = match self.active {
            Some(ix) => self.connections[ix].workspace.clone().into_any_element(),
            None => self.connect.clone().into_any_element(),
        };
        div()
            .key_context("PgBlue")
            .on_action(cx.listener(Self::on_new_connection))
            .on_action(cx.listener(Self::on_close_connection))
            .on_action(cx.listener(Self::on_switch_connection))
            .size_full()
            .flex()
            .flex_col()
            .when(!self.connections.is_empty(), |el| el.child(self.render_connection_tabs(cx)))
            .child(div().flex_1().min_h_0().child(body))
    }
}

/// `pg-blue --add-connection NAME URL` saves a connection (unless one with
/// that name exists) and exits. Used by dev/onboard.sh for the sample DB.
fn add_connection_cli() -> Option<i32> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) != Some("--add-connection") {
        return None;
    }
    let (Some(name), Some(url)) = (args.get(2), args.get(3)) else {
        eprintln!("usage: pg-blue --add-connection NAME URL");
        return Some(2);
    };
    let kind = config::DbKind::from_url(url).unwrap_or_default();
    let cfg = ConnectionConfig { name: name.clone(), url: url.clone(), kind, ..Default::default() };
    match config::add_if_missing(&cfg) {
        Ok(true) => println!("saved connection '{name}'"),
        Ok(false) => println!("connection '{name}' already saved"),
        Err(err) => {
            eprintln!("could not save connection: {err:#}");
            return Some(1);
        }
    }
    Some(0)
}

/// Connections to open at launch, one window each:
/// `--connect NAME` (repeatable) picks saved connections by name, and
/// `PGBLUE_URL` (+ optional `PGBLUE_NAME` to save it) connects to a URL.
fn launch_connections() -> Vec<(ConnectionConfig, bool)> {
    let mut out = Vec::new();
    let args: Vec<String> = std::env::args().collect();
    let saved = config::load();
    for pair in args.windows(2).filter(|w| w[0] == "--connect") {
        match saved.iter().find(|c| c.display_name() == pair[1]) {
            Some(c) => out.push((c.clone(), false)),
            None => eprintln!("no saved connection named '{}'", pair[1]),
        }
    }
    if let Ok(url) = std::env::var("PGBLUE_URL") {
        let name = std::env::var("PGBLUE_NAME").unwrap_or_default();
        let save = !name.trim().is_empty();
        let kind = config::DbKind::from_url(&url).unwrap_or_default();
        out.push((ConnectionConfig { name, url, kind, ..Default::default() }, save));
    }
    out
}

/// Opens a pg-blue window. Each window is its own connection, so several
/// databases (e.g. dev and qa) can be open side by side.
fn open_app_window(auto_connect: Vec<(ConnectionConfig, bool)>, offset: f32, cx: &mut App) {
    let mut bounds = Bounds::centered(None, size(px(1280.), px(820.)), cx);
    bounds.origin.x += px(offset);
    bounds.origin.y += px(offset);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some("pg-blue".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    gpui_kit::open_window(options, cx, move |window, cx| {
        Theme::change(
            match window.appearance() {
                WindowAppearance::Dark | WindowAppearance::VibrantDark => ThemeMode::Dark,
                _ => ThemeMode::Light,
            },
            Some(window),
            cx,
        );
        cx.new(|cx| PgBlue::new(auto_connect, window, cx))
    })
    .expect("failed to open window");
}

/// `pg-blue --exec-sql URL FILE` runs a SQL file against URL, splitting on
/// lines that are just `GO` (the SQL Server batch separator), and exits.
/// Used by dev/envs.sh to seed SQL Server, which ships no client tools here.
fn exec_sql_cli() -> Option<i32> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) != Some("--exec-sql") {
        return None;
    }
    let (Some(url), Some(file)) = (args.get(2), args.get(3)) else {
        eprintln!("usage: pg-blue --exec-sql URL FILE");
        return Some(2);
    };
    let sql = match std::fs::read_to_string(file) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("could not read {file}: {err}");
            return Some(1);
        }
    };
    let kind = config::DbKind::from_url(url).unwrap_or_default();
    let cfg = ConnectionConfig { url: url.clone(), kind, ..Default::default() };
    let result = db::spawn(async move {
        let db = db::Db::connect(cfg).await?;
        let mut batch = String::new();
        for line in sql.lines().chain(std::iter::once("GO")) {
            if line.trim().eq_ignore_ascii_case("go") {
                if !batch.trim().is_empty() {
                    db.run(&batch).await?;
                }
                batch.clear();
            } else {
                batch.push_str(line);
                batch.push('\n');
            }
        }
        anyhow::Ok(())
    });
    match futures::executor::block_on(result) {
        Ok(Ok(())) => Some(0),
        Ok(Err(err)) => {
            eprintln!("{err:#}");
            Some(1)
        }
        Err(err) => {
            eprintln!("{err}");
            Some(1)
        }
    }
}

fn main() {
    if let Some(code) = add_connection_cli() {
        std::process::exit(code);
    }
    if let Some(code) = exec_sql_cli() {
        std::process::exit(code);
    }
    let launch = launch_connections();
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            workspace::init(cx);
            query_tab::init(cx);
            table_tab::init(cx);

            cx.bind_keys([
                KeyBinding::new(key!("q"), Quit, None),
                KeyBinding::new(key!("shift-n"), NewWindow, None),
                KeyBinding::new(key!("n"), NewConnection, Some("PgBlue")),
                KeyBinding::new(key!("shift-w"), CloseConnection, Some("PgBlue")),
            ]);
            // KeyBinding wants &'static str keystrokes.
            #[cfg(target_os = "macos")]
            const SWITCH_KEYS: [&str; 9] = ["cmd-1", "cmd-2", "cmd-3", "cmd-4", "cmd-5", "cmd-6", "cmd-7", "cmd-8", "cmd-9"];
            #[cfg(not(target_os = "macos"))]
            const SWITCH_KEYS: [&str; 9] = ["ctrl-1", "ctrl-2", "ctrl-3", "ctrl-4", "ctrl-5", "ctrl-6", "ctrl-7", "ctrl-8", "ctrl-9"];
            cx.bind_keys(
                SWITCH_KEYS
                    .iter()
                    .enumerate()
                    .map(|(i, key)| KeyBinding::new(key, SwitchConnection(i), Some("PgBlue"))),
            );
            cx.on_action(|_: &Quit, cx| cx.quit());
            cx.on_action(|_: &NewWindow, cx| {
                // Cascade new windows so they don't stack exactly.
                let n = cx.windows().len() as f32;
                open_app_window(Vec::new(), 28. * (n % 8.), cx);
            });
            cx.set_menus(vec![
                Menu {
                    name: "pg-blue".into(),
                    items: vec![MenuItem::action("Quit pg-blue", Quit)],
                    disabled: false,
                },
                Menu {
                    name: "File".into(),
                    items: vec![
                        MenuItem::action("New Connection", NewConnection),
                        MenuItem::action("Close Connection", CloseConnection),
                        MenuItem::separator(),
                        MenuItem::action("New Window", NewWindow),
                    ],
                    disabled: false,
                },
            ]);
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();

            // All launch connections open as tabs in one window.
            open_app_window(launch, 0., cx);
            cx.activate(true);
        });
}
