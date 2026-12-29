//! Top-level view `main.rs` opens instead of `AppShell` directly: gates on
//! onboarding status (onboarding flow until it's `completed`, then the
//! normal app shell) and, once the shell is shown,
//! runs interrupted-meeting recovery (`recovery.rs`).
//!
//! Four states:
//! - `Loading` — briefly, while an existing database's onboarding status is
//!   being read (only on a normal launch; a first launch skips straight to
//!   `Onboarding` since there's no status to read yet).
//! - `Onboarding` — a first launch, or a database that exists but never
//!   finished onboarding (resumed at its persisted step).
//! - `Shell` — the normal app.
//! - `DatabaseError` — a database exists but couldn't be opened. Never treated
//!   as a first launch: onboarding would write default settings over it.

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, StyledExt as _, h_flex, v_flex,
    button::{Button, ButtonVariants as _},
    label::Label,
};
use gpui_kit::*;
use parley_core::bootstrap;
use parley_core::database::setup::StartupOutcome;
use parley_core::onboarding;

use crate::app_state::AppServices;
use crate::recovery;
use crate::shell::AppShell;
use crate::views::onboarding::{OnboardingEvent, OnboardingView, Step};

enum State {
    Loading,
    Onboarding(Entity<OnboardingView>),
    Shell(Entity<AppShell>),
    DatabaseError { message: String, retrying: bool },
}

pub struct RootView {
    state: State,
    _subscription: Option<Subscription>,
}

impl RootView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        if let Some(message) = AppServices::global(cx).db_error() {
            return Self {
                state: State::DatabaseError { message, retrying: false },
                _subscription: None,
            };
        }
        if !AppServices::global(cx).has_db() {
            // Genuine first launch: no database to check a status against —
            // go straight to onboarding, which creates one.
            let onboarding = cx.new(|cx| OnboardingView::new(true, Step::Welcome, window, cx));
            let subscription = Self::subscribe_onboarding(&onboarding, window, cx);
            return Self {
                state: State::Onboarding(onboarding),
                _subscription: Some(subscription),
            };
        }

        Self::open_existing(window, cx);
        Self {
            state: State::Loading,
            _subscription: None,
        }
    }

    fn retry_database(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let State::DatabaseError { retrying, .. } = &mut self.state else {
            return;
        };
        *retrying = true;
        cx.notify();
        let io = AppServices::global(cx).io.clone();
        cx.spawn_in(window, async move |this, cx| {
            let outcome = io
                .spawn(bootstrap::prepare_database())
                .await
                .unwrap_or_else(|e| Err(format!("Opening the database failed: {e}")));
            let _ = this.update_in(cx, |this, window, cx| {
                match outcome {
                    Ok(StartupOutcome::Initialized(db)) => {
                        AppServices::global(cx).set_db(db);
                        this.state = State::Loading;
                        Self::open_existing(window, cx);
                    }
                    Ok(StartupOutcome::FirstLaunch) => {
                        this.state = State::DatabaseError {
                            message: "The database file is missing. Restart Parley to set it up again.".into(),
                            retrying: false,
                        };
                    }
                    Err(message) => {
                        log::error!("Database retry failed: {message}");
                        this.state = State::DatabaseError { message, retrying: false };
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn open_existing(window: &mut Window, cx: &mut Context<Self>) {
        // A database already exists (normal launch): read its onboarding
        // status before deciding — an existing-but-incomplete status means a
        // previous run quit mid-onboarding, so resume it instead of opening
        // the shell (mirrors `OnboardingContext`'s `completed` gate in
        // `AppShell.tsx`).
        let pool = AppServices::global(cx).pool();
        let io = AppServices::global(cx).io.clone();
        cx.spawn_in(window, async move |this, cx| {
            let status = match pool {
                Some(pool) => io
                    .spawn(async move { onboarding::load_onboarding_status(Some(pool)).await })
                    .await
                    .ok()
                    .and_then(|r| r.ok()),
                None => None,
            };

            let _ = this.update_in(cx, |this, window, cx| {
                match status {
                    Some(status) if !status.completed => {
                        let step = Step::clamp(status.current_step);
                        let onboarding_view =
                            cx.new(|cx| OnboardingView::new(false, step, window, cx));
                        this._subscription =
                            Some(Self::subscribe_onboarding(&onboarding_view, window, cx));
                        this.state = State::Onboarding(onboarding_view);
                    }
                    _ => {
                        let shell = cx.new(|cx| AppShell::new(window, cx));
                        this.state = State::Shell(shell);
                        recovery::check_on_startup(window, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn render_database_error(&self, message: &str, retrying: bool, cx: &mut Context<Self>) -> AnyElement {
        let folder = parley_core::paths::app_data_dir()
            .map(|dir| dir.display().to_string())
            .unwrap_or_default();
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .child(
                v_flex()
                    .w(px(520.))
                    .gap_3()
                    .child(Label::new("Parley couldn't open its database").text_lg().font_semibold())
                    .child(Label::new(
                        "Your meetings haven't been changed. Another program may be using the file, \
                         or the disk may be full.",
                    ))
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(format!("{message}\n\nData folder: {folder}")),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("db-retry")
                                    .primary()
                                    .label(if retrying { "Trying…" } else { "Try again" })
                                    .disabled(retrying)
                                    .on_click(cx.listener(|this, _, window, cx| this.retry_database(window, cx))),
                            )
                            .child(
                                Button::new("db-quit")
                                    .label("Quit")
                                    .on_click(|_, _, cx| crate::request_quit(cx)),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn subscribe_onboarding(
        onboarding: &Entity<OnboardingView>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.subscribe_in(onboarding, window, |this, _, event, window, cx| {
            let OnboardingEvent::Completed { open_speakers } = *event;
            let shell = cx.new(|cx| AppShell::new(window, cx));
            if open_speakers {
                // The voice-match recorder lives on the Speakers page.
                shell.update(cx, |shell, cx| shell.navigate(crate::shell::Route::Speakers, cx));
            }
            this.state = State::Shell(shell);
            this._subscription = None;
            recovery::check_on_startup(window, cx);
            cx.notify();
        })
    }
}

impl Render for RootView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = match &self.state {
            State::Loading => div()
                .size_full()
                .items_center()
                .justify_center()
                .flex()
                .child(Label::new("Loading…"))
                .into_any_element(),
            State::Onboarding(view) => view.clone().into_any_element(),
            State::Shell(view) => view.clone().into_any_element(),
            State::DatabaseError { message, retrying } => {
                self.render_database_error(message, *retrying, cx)
            }
        };
        // Since gpui-kit 0.8, `Root` mounts the sheet, dialog and
        // notification layers itself (as root plugins).
        div().relative().size_full().child(content)
    }
}
