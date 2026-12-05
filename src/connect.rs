//! The connection screen: saved connections plus a form (URL or fields).

use std::sync::Arc;

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState},
};
use gpui_kit::*;
use gpui_kit::component::StyledExt as _;
use gpui_kit::prelude::FluentBuilder as _;

use crate::{
    config::{self, ConnectionConfig, DbKind},
    db::{self, Db, SharedDb},
    table_tab::format_error,
};

pub enum ConnectEvent {
    Connected(SharedDb),
}

impl EventEmitter<ConnectEvent> for ConnectView {}

struct Fields {
    name: Entity<InputState>,
    url: Entity<InputState>,
    host: Entity<InputState>,
    port: Entity<InputState>,
    user: Entity<InputState>,
    password: Entity<InputState>,
    database: Entity<InputState>,
}

pub struct ConnectView {
    saved: Vec<ConnectionConfig>,
    /// Database type for the connection being edited.
    kind: DbKind,
    /// Badge choice for the connection being edited (see `ConnectionConfig::env`).
    env: String,
    read_only: bool,
    fields: Fields,
    connecting: bool,
    error: Option<SharedString>,
    /// Orgs the Salesforce CLI is logged into: None = not loaded yet,
    /// Some(Err) = couldn't run `sf`.
    sf_orgs: Option<Result<Vec<(String, String)>, String>>,
    _subscriptions: Vec<Subscription>,
    _task: Option<Task<()>>,
    _orgs_task: Option<Task<()>>,
}

impl ConnectView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mk = |placeholder: &str, window: &mut Window, cx: &mut Context<Self>| {
            let placeholder = placeholder.to_string();
            cx.new(|cx| InputState::new(window, cx).placeholder(placeholder))
        };
        let fields = Fields {
            name: mk("My database", window, cx),
            url: mk("postgres://user:password@host:5432/dbname", window, cx),
            host: mk("localhost", window, cx),
            port: mk("5432", window, cx),
            user: mk("postgres", window, cx),
            password: cx.new(|cx| InputState::new(window, cx).masked(true).placeholder("password")),
            database: mk("postgres", window, cx),
        };
        let subscriptions = [
            &fields.name,
            &fields.url,
            &fields.host,
            &fields.port,
            &fields.user,
            &fields.password,
            &fields.database,
        ]
        .into_iter()
        .map(|input| {
            cx.subscribe(input, |this, _, ev: &InputEvent, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.connect(cx);
                }
            })
        })
        .collect::<Vec<_>>();
        let mut subscriptions = subscriptions;
        // A pasted mysql:// or postgres:// URL switches the type automatically.
        subscriptions.push(cx.subscribe_in(&fields.url, window, |this, url, ev: &InputEvent, window, cx| {
            if let InputEvent::Change = ev {
                if let Some(kind) = DbKind::from_url(&url.read(cx).value()) {
                    if kind != this.kind {
                        this.set_kind(kind, window, cx);
                    }
                }
            }
        }));

        let saved = config::load();
        let mut this = Self {
            kind: DbKind::Postgres,
            env: String::new(),
            read_only: false,
            saved,
            fields,
            connecting: false,
            error: None,
            sf_orgs: None,
            _subscriptions: subscriptions,
            _task: None,
            _orgs_task: None,
        };
        if let Some(first) = this.saved.first().cloned() {
            this.fill(&first, window, cx);
            this.env = first.env.clone();
            this.read_only = first.read_only;
            this.set_kind(first.kind, window, cx);
        }
        this.fields.url.update(cx, |f, cx| f.focus(window, cx));
        this
    }

    fn fill(&self, c: &ConnectionConfig, window: &mut Window, cx: &mut Context<Self>) {
        let f = &self.fields;
        for (input, value) in [
            (&f.name, &c.name),
            (&f.url, &c.url),
            (&f.host, &c.host),
            (&f.port, &c.port),
            (&f.user, &c.user),
            (&f.password, &c.password),
            (&f.database, &c.database),
        ] {
            input.update(cx, |i, cx| i.set_value(value.clone(), window, cx));
        }
    }

    fn current(&self, cx: &App) -> ConnectionConfig {
        let v = |e: &Entity<InputState>| e.read(cx).value().trim().to_string();
        let f = &self.fields;
        ConnectionConfig {
            name: v(&f.name),
            url: v(&f.url),
            host: v(&f.host),
            port: v(&f.port),
            user: v(&f.user),
            password: f.password.read(cx).value().to_string(),
            database: v(&f.database),
            env: self.env.clone(),
            keychain: false,
            kind: self.kind,
            read_only: self.read_only || self.kind == DbKind::Salesforce,
        }
    }

    /// Asks before removing a saved connection (and its Keychain password).
    fn confirm_forget(&mut self, c: ConnectionConfig, window: &mut Window, cx: &mut Context<Self>) {
        let name = c.display_name();
        let detail = if c.keychain || !c.password.is_empty() {
            "Its saved password is also deleted from the Keychain. Saved query tabs stay on disk."
        } else {
            "Saved query tabs stay on disk and come back if you add it again."
        };
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("Remove the saved connection \u{201c}{name}\u{201d}?"),
            Some(detail),
            &[PromptButton::ok("Remove"), PromptButton::cancel("Cancel")],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            this.update(cx, |this, cx| {
                if let Err(err) = config::forget(&c) {
                    this.error = Some(format!("Could not remove '{name}': {err:#}").into());
                }
                this.saved = config::load();
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Switches the database type and its placeholder hints.
    fn set_kind(&mut self, kind: DbKind, window: &mut Window, cx: &mut Context<Self>) {
        self.kind = kind;
        let f = &self.fields;
        for (input, hint) in [
            (&f.url, kind.url_example().to_string()),
            (&f.port, kind.default_port().to_string()),
            (&f.user, kind.default_user().to_string()),
            (&f.database, match kind {
                DbKind::Postgres => "postgres".into(),
                DbKind::Mysql => "database".into(),
                DbKind::Mssql => "master".into(),
                DbKind::Salesforce => "sf org alias or username".into(),
            }),
        ] {
            input.update(cx, |i, cx| i.set_placeholder(hint, window, cx));
        }
        if kind == DbKind::Salesforce {
            f.host.update(cx, |i, cx| i.set_placeholder("acme.my.salesforce.com".to_string(), window, cx));
            f.password.update(cx, |i, cx| i.set_placeholder("access token".to_string(), window, cx));
            if self.sf_orgs.is_none() {
                self.load_sf_orgs(cx);
            }
        } else {
            f.host.update(cx, |i, cx| i.set_placeholder("localhost".to_string(), window, cx));
            f.password.update(cx, |i, cx| i.set_placeholder("password".to_string(), window, cx));
        }
        cx.notify();
    }

    /// Lists orgs from `sf org list` for the Salesforce org picker.
    fn load_sf_orgs(&mut self, cx: &mut Context<Self>) {
        self.sf_orgs = Some(Ok(Vec::new()));
        let handle = db::spawn(async { db::salesforce::list_cli_orgs().await });
        self._orgs_task = Some(cx.spawn(async move |this, cx| {
            let result = handle.await;
            this.update(cx, |this, cx| {
                this.sf_orgs = Some(match result {
                    Ok(Ok(orgs)) => Ok(orgs),
                    Ok(Err(err)) => Err(format!("{err:#}")),
                    Err(err) => Err(err.to_string()),
                });
                cx.notify();
            })
            .ok();
        }));
    }

    /// Picks a CLI org: fills the URL and a default name.
    fn pick_sf_org(&mut self, alias: String, window: &mut Window, cx: &mut Context<Self>) {
        let url = format!("salesforce://{alias}");
        self.fields.url.update(cx, |i, cx| i.set_value(url, window, cx));
        if self.fields.name.read(cx).value().trim().is_empty() {
            let name = format!("Salesforce {alias}");
            self.fields.name.update(cx, |i, cx| i.set_value(name, window, cx));
        }
        cx.notify();
    }

    /// Salesforce part of the form: CLI org picker, or instance + token.
    fn render_salesforce(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let f = &self.fields;
        let current = self.fields.url.read(cx).value().to_string();
        let orgs: AnyElement = match &self.sf_orgs {
            None => div().into_any_element(),
            Some(Ok(orgs)) if orgs.is_empty() => div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("Looking for orgs from the Salesforce CLI (sf org list)…  If none show up, log in with: sf org login web --alias my-org")
                .into_any_element(),
            Some(Ok(orgs)) => div()
                .id("sf-orgs")
                .flex()
                .flex_col()
                .max_h(px(150.))
                .overflow_y_scroll()
                .rounded_md()
                .border_1()
                .border_color(theme.border)
                .children(orgs.iter().enumerate().map(|(i, (alias, user))| {
                    let selected = current == format!("salesforce://{alias}");
                    let pick = alias.clone();
                    div()
                        .id(("sf-org", i))
                        .flex()
                        .gap_2()
                        .px_2()
                        .py_1()
                        .text_sm()
                        .cursor_pointer()
                        .when(selected, |s| s.bg(crate::style::brand().opacity(0.15)).font_semibold())
                        .hover(|s| s.bg(crate::style::row_hover(theme.is_dark())))
                        .on_click(cx.listener(move |this, _, window, cx| this.pick_sf_org(pick.clone(), window, cx)))
                        .child(div().child(alias.clone()))
                        .when(alias != user, |el| {
                            el.child(div().flex_1().truncate().text_color(theme.muted_foreground).child(user.clone()))
                        })
                }))
                .into_any_element(),
            Some(Err(err)) => div()
                .text_xs()
                .text_color(theme.danger)
                .child(format!("Couldn't list orgs from the Salesforce CLI: {err}"))
                .into_any_element(),
        };
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .child(div().flex_1().text_xs().font_medium().child("Org (from the Salesforce CLI)"))
                            .child(
                                Button::new("sf-refresh")
                                    .xsmall()
                                    .ghost()
                                    .icon(IconName::RefreshCw)
                                    .tooltip("Reload sf org list")
                                    .on_click(cx.listener(|this, _, _, cx| this.load_sf_orgs(cx))),
                            ),
                    )
                    .child(orgs),
            )
            .child(field("Connection URL", &f.url))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(div().h(px(1.)).flex_1().bg(theme.border))
                    .child("or an access token")
                    .child(div().h(px(1.)).flex_1().bg(theme.border)),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(field("Instance", &f.host))
                    .child(field("Access token", &f.password)),
            )
            .child(
                div()
                    .p_2()
                    .rounded_md()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .bg(crate::style::brand().opacity(0.08))
                    .child("Read-only: SOQL SELECT queries only. pg-blue never writes to Salesforce."),
            )
    }

    fn render_kind_picker(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(div().text_xs().font_medium().child("Database"))
            .child(div().flex().gap_1().children(DbKind::ALL.into_iter().enumerate().map(|(i, kind)| {
                let selected = kind == self.kind;
                div()
                    .id(("kind", i))
                    .flex_1()
                    .flex()
                    .justify_center()
                    .py_1()
                    .rounded_md()
                    .text_sm()
                    .cursor_pointer()
                    .border_1()
                    .border_color(if selected { crate::style::brand() } else { theme.border })
                    .when(selected, |s| s.bg(crate::style::brand().opacity(0.15)).font_semibold())
                    .hover(|s| s.bg(crate::style::row_hover(theme.is_dark())))
                    .on_click(cx.listener(move |this, _, window, cx| this.set_kind(kind, window, cx)))
                    .child(kind.label())
            })))
    }

    /// The badge picker: Auto (from the name), the four environments, a few
    /// custom colors, and None. The choice is saved with the connection.
    fn render_badge_picker(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let name = self.fields.name.read(cx).value().to_string();
        let mut options: Vec<(String, String, Option<Hsla>)> = vec![("auto".into(), "Auto".into(), None)];
        for (key, env) in [
            ("dev", crate::style::Env::Dev),
            ("qa", crate::style::Env::Qa),
            ("staging", crate::style::Env::Staging),
            ("prod", crate::style::Env::Prod),
        ] {
            options.push((key.into(), env.label().into(), Some(env.color())));
        }
        for (label, rgb) in crate::style::CUSTOM_COLORS {
            options.push((format!("#{rgb:06x}"), label.to_string(), Some(gpui_kit::rgb(*rgb).into())));
        }
        options.push(("none".into(), "None".into(), None));
        let current = if self.env.is_empty() { "auto".to_string() } else { self.env.clone() };
        let preview = crate::style::badge_for(&self.env, &name);
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .font_medium()
                    .child("Badge")
                    .child(match preview {
                        Some(b) => div()
                            .px_1p5()
                            .rounded_sm()
                            .font_bold()
                            .text_color(gpui_kit::white())
                            .bg(b.color)
                            .child(b.label)
                            .into_any_element(),
                        None => div().text_color(theme.muted_foreground).child("no badge").into_any_element(),
                    }),
            )
            .child(div().flex().flex_wrap().gap_1().children(options.into_iter().enumerate().map(|(i, (key, label, color))| {
                let selected = key == current;
                let k = key.clone();
                div()
                    .id(("badge-opt", i))
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .py_0p5()
                    .rounded_md()
                    .text_xs()
                    .cursor_pointer()
                    .border_1()
                    .border_color(if selected { color.unwrap_or(crate::style::brand()) } else { theme.border })
                    .when(selected, |s| s.bg(color.unwrap_or(crate::style::brand()).opacity(0.18)))
                    .hover(|s| s.bg(crate::style::row_hover(theme.is_dark())))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.env = if k == "auto" { String::new() } else { k.clone() };
                        cx.notify();
                    }))
                    .when_some(color, |el, c| el.child(div().size(px(8.)).rounded_full().bg(c)))
                    .child(label)
            })))
    }

    /// Connects straight away (used for `PGBLUE_URL` and saved connections).
    pub fn connect_with(&mut self, cfg: ConnectionConfig, save: bool, cx: &mut Context<Self>) {
        if self.connecting {
            return;
        }
        self.connecting = true;
        self.error = None;
        cx.notify();
        let cfg_for_task = cfg.clone();
        let handle = db::spawn(async move { Db::connect(cfg_for_task).await });
        self._task = Some(cx.spawn(async move |this, cx| {
            let result = handle.await;
            this.update(cx, |this, cx| {
                this.connecting = false;
                match result {
                    Ok(Ok(db)) => {
                        if save {
                            if let Err(err) = config::remember(&cfg) {
                                eprintln!("could not save connection: {err:#}");
                            }
                        }
                        cx.emit(ConnectEvent::Connected(Arc::new(db)));
                    }
                    Ok(Err(err)) => this.error = Some(format_error(&err).into()),
                    Err(err) => this.error = Some(err.to_string().into()),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn connect(&mut self, cx: &mut Context<Self>) {
        let mut cfg = self.current(cx);
        // Never overwrite a saved connection that points somewhere else just
        // because the Name field still shows its name.
        if !cfg.name.trim().is_empty() {
            let unique = config::unique_name(&cfg);
            if unique != cfg.display_name() {
                cfg.name = unique;
            }
        }
        self.connect_with(cfg, true, cx);
    }

    fn render_saved(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        div()
            .flex()
            .flex_col()
            .gap_1()
            .w(px(260.))
            .child(
                div()
                    .text_xs()
                    .font_semibold()
                    .text_color(theme.muted_foreground)
                    .pb_1()
                    .child(format!("SAVED CONNECTIONS ({})", self.saved.len())),
            )
            .when(self.saved.is_empty(), |el| {
                el.child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child("Connections you open are saved here."),
                )
            })
            .children(self.saved.iter().enumerate().map(|(ix, c)| {
                let c_click = c.clone();
                let c_dbl = c.clone();
                let c_del = c.clone();
                div()
                    .id(("saved", ix))
                    .group("saved")
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1p5()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|s| s.bg(crate::style::row_hover(theme.is_dark())))
                    .on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
                        this.fill(&c_click, window, cx);
                        this.env = c_click.env.clone();
                        this.read_only = c_click.read_only;
                        this.set_kind(c_click.kind, window, cx);
                        if ev.click_count() >= 2 {
                            this.connect_with(c_dbl.clone(), true, cx);
                        }
                    }))
                    .child(Icon::new(IconName::HardDrive).small().text_color(crate::style::brand()))
                    .child({
                        let target = config::target_summary(c);
                        let show_target = !target.is_empty() && target != c.display_name();
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(div().text_sm().truncate().child(c.display_name()))
                            .when(show_target, |el| {
                                el.child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .truncate()
                                        .child(target),
                                )
                            })
                    })
                    .child(
                        Button::new(("forget", ix))
                            .xsmall()
                            .ghost()
                            .icon(IconName::Close)
                            .tooltip("Forget")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.confirm_forget(c_del.clone(), window, cx);
                            })),
                    )
            }))
    }
}

impl ConnectView {
    /// Host/port/user/password/database for SQL databases.
    fn sql_fields(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme().clone();
        let f = &self.fields;
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(field("Connection URL", &f.url))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(div().h(px(1.)).flex_1().bg(theme.border))
                    .child("or")
                    .child(div().h(px(1.)).flex_1().bg(theme.border)),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(div().flex_1().child(field("Host", &f.host)))
                    .child(div().w(px(90.)).child(field("Port", &f.port))),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(field("User", &f.user))
                    .child(field("Password", &f.password)),
            )
            .when(crate::secrets::available(), |el| {
                el.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("Passwords are stored encrypted in the macOS Keychain, never in the settings file."),
                )
            })
            .child(field("Database", &f.database))
    }
}

fn field(label: &str, input: &Entity<InputState>) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .flex_1()
        .child(div().text_xs().font_medium().child(label.to_string()))
        .child(Input::new(input))
}

impl Render for ConnectView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let f = &self.fields;
        let form = div()
            .flex()
            .flex_col()
            .gap_3()
            .w(px(440.))
            .child(self.render_kind_picker(cx))
            .child(field("Name (optional)", &f.name))
            .when(self.kind == DbKind::Salesforce, |el| el.child(self.render_salesforce(cx)))
            .when(self.kind != DbKind::Salesforce, |el| el.child(self.sql_fields(cx)))
            .child(self.render_badge_picker(cx))
            .when(self.kind != DbKind::Salesforce, |el| {
                let on = self.read_only;
                el.child(
                    div()
                        .id("read-only")
                        .flex()
                        .items_center()
                        .gap_2()
                        .cursor_pointer()
                        .text_sm()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.read_only = !this.read_only;
                            cx.notify();
                        }))
                        .child(
                            div()
                                .size(px(16.))
                                .rounded_sm()
                                .border_1()
                                .border_color(if on { crate::style::brand() } else { theme.border })
                                .bg(if on { crate::style::brand() } else { gpui_kit::transparent_black() })
                                .flex()
                                .items_center()
                                .justify_center()
                                .when(on, |el| el.child(Icon::new(IconName::Check).xsmall().text_color(gpui_kit::white()))),
                        )
                        .child("Read-only")
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(if self.kind == DbKind::Postgres {
                                    "server refuses writes (default_transaction_read_only)"
                                } else {
                                    "pg-blue refuses INSERT/UPDATE/DELETE/DDL"
                                }),
                        ),
                )
            })
            .when_some(self.error.clone(), |el, err| {
                el.child(
                    div()
                        .p_2()
                        .rounded_md()
                        .text_sm()
                        .text_color(theme.danger)
                        .bg(theme.danger.opacity(0.08))
                        .child(err),
                )
            })
            .child(
                div()
                    .id("connect")
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .h(px(36.))
                    .rounded_md()
                    .text_sm()
                    .font_semibold()
                    .text_color(gpui_kit::white())
                    .border_1()
                    .border_color(crate::style::primary_border())
                    .shadow_md()
                    .bg(crate::style::primary_button(false))
                    .hover(|s| s.bg(crate::style::primary_button(true)))
                    .cursor_pointer()
                    .when(self.connecting, |s| s.opacity(0.7))
                    .on_click(cx.listener(|this, _, _, cx| this.connect(cx)))
                    .when(self.connecting, |el| el.child(crate::style::logo_spinner("connect-spinner", 22.)))
                    .child(if self.connecting { "Connecting…" } else { "Connect" }),
            );
        let dark = theme.is_dark();

        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(crate::style::backdrop(dark))
            .text_color(theme.foreground)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_6()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_4()
                            .child(
                                img(crate::style::logo())
                                    .size(px(72.))
                                    .rounded_xl()
                                    .border_1()
                                    .border_color(crate::style::card_border(dark)),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .flex()
                                            .text_2xl()
                                            .font_bold()
                                            .child("pg-")
                                            .child(div().text_color(crate::style::brand()).child("blue")),
                                    )
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(theme.muted_foreground)
                                            .child("Postgres, MySQL, SQL Server and Salesforce (read-only). Connect to get started."),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_8()
                            .p_6()
                            .rounded_xl()
                            .border_1()
                            .border_color(crate::style::card_border(dark))
                            .bg(crate::style::card(dark))
                            .shadow_lg()
                            .child(self.render_saved(cx))
                            .child(div().w(px(1.)).bg(crate::style::divider()))
                            .child(form),
                    ),
            )
    }
}
