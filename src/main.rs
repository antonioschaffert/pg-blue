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
mod query_tab;
mod results;
mod table_tab;
mod workspace;

use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::*;

use crate::{
    config::ConnectionConfig,
    connect::{ConnectEvent, ConnectView},
    workspace::{Workspace, WorkspaceEvent},
};

gpui_kit::actions!(pg_blue, [Quit]);

enum Screen {
    Connect(Entity<ConnectView>),
    Workspace(Entity<Workspace>),
}

struct PgBlue {
    screen: Screen,
    _subscription: Option<Subscription>,
}

impl PgBlue {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            screen: Screen::Connect(cx.new(|cx| ConnectView::new(window, cx))),
            _subscription: None,
        };
        this.show_connect(window, cx);
        // PGBLUE_URL=postgres://... connects immediately at launch.
        if let Ok(url) = std::env::var("PGBLUE_URL") {
            if let Screen::Connect(view) = &this.screen {
                view.update(cx, |v, cx| {
                    v.connect_with(
                        ConnectionConfig {
                            url,
                            ..Default::default()
                        },
                        false,
                        cx,
                    )
                });
            }
        }
        this
    }

    fn show_connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let view = match &self.screen {
            Screen::Connect(v) => v.clone(),
            Screen::Workspace(_) => cx.new(|cx| ConnectView::new(window, cx)),
        };
        self._subscription = Some(cx.subscribe_in(
            &view,
            window,
            |this, _, ev: &ConnectEvent, window, cx| match ev {
                ConnectEvent::Connected(db) => {
                    let db = db.clone();
                    window.set_window_title(&format!("pg-blue — {}", db.label));
                    let ws = cx.new(|cx| Workspace::new(db, window, cx));
                    this._subscription = Some(cx.subscribe_in(
                        &ws,
                        window,
                        |this, _, ev: &WorkspaceEvent, window, cx| match ev {
                            WorkspaceEvent::Disconnect => {
                                window.set_window_title("pg-blue");
                                this.show_connect(window, cx);
                                cx.notify();
                            }
                        },
                    ));
                    this.screen = Screen::Workspace(ws);
                    cx.notify();
                }
            },
        ));
        self.screen = Screen::Connect(view);
    }
}

impl Render for PgBlue {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(match &self.screen {
            Screen::Connect(v) => v.clone().into_any_element(),
            Screen::Workspace(w) => w.clone().into_any_element(),
        })
    }
}

fn main() {
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            workspace::init(cx);

            cx.bind_keys([KeyBinding::new(key!("q"), Quit, None)]);
            cx.on_action(|_: &Quit, cx| cx.quit());
            cx.set_menus(vec![Menu {
                name: "pg-blue".into(),
                items: vec![MenuItem::action("Quit pg-blue", Quit)],
                disabled: false,
            }]);
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();

            let bounds = Bounds::centered(None, size(px(1280.), px(820.)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("pg-blue".into()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                Theme::change(
                    match window.appearance() {
                        WindowAppearance::Dark | WindowAppearance::VibrantDark => ThemeMode::Dark,
                        _ => ThemeMode::Light,
                    },
                    Some(window),
                    cx,
                );
                cx.new(|cx| PgBlue::new(window, cx))
            })
            .expect("failed to open window");
            cx.activate(true);
        });
}
