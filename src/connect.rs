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
    config::{self, ConnectionConfig},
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
    fields: Fields,
    connecting: bool,
    error: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
    _task: Option<Task<()>>,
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
        .collect();

        let saved = config::load();
        let this = Self {
            saved,
            fields,
            connecting: false,
            error: None,
            _subscriptions: subscriptions,
            _task: None,
        };
        if let Some(first) = this.saved.first().cloned() {
            this.fill(&first, window, cx);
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
        }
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
        let cfg = self.current(cx);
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
                    .child("SAVED CONNECTIONS"),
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
                    .hover(|s| s.bg(theme.accent))
                    .on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
                        this.fill(&c_click, window, cx);
                        if ev.click_count() >= 2 {
                            this.connect_with(c_dbl.clone(), true, cx);
                        }
                    }))
                    .child(Icon::new(IconName::HardDrive).small().text_color(theme.primary))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .truncate()
                            .child(c.display_name()),
                    )
                    .child(
                        Button::new(("forget", ix))
                            .xsmall()
                            .ghost()
                            .icon(IconName::Close)
                            .tooltip("Forget")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                let _ = config::forget(&c_del);
                                this.saved = config::load();
                                cx.notify();
                            })),
                    )
            }))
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
            .child(field("Name (optional)", &f.name))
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
            .child(field("Database", &f.database))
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
                Button::new("connect")
                    .primary()
                    .label(if self.connecting { "Connecting…" } else { "Connect" })
                    .loading(self.connecting)
                    .on_click(cx.listener(|this, _, _, cx| this.connect(cx))),
            );

        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_6()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(div().text_2xl().font_bold().child("pg-blue"))
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(theme.muted_foreground)
                                    .child("A fast Postgres client. Connect to get started."),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_8()
                            .child(self.render_saved(cx))
                            .child(div().w(px(1.)).bg(theme.border))
                            .child(form),
                    ),
            )
    }
}
