//! Scheduled scans & automatic scan cleanup modal.
//!
//! A full-window overlay shown while `state.show_schedules` is set. Closes
//! with ×, Escape, or a click outside.

use crate::format;
use crate::schedule;
use crate::settings::{KeepPeriods, LocationSchedule, RetentionSettings, ScanNotify, ScheduleCadence};
use crate::state::AppState;
use crate::theme::{ActivePalette, Palette};
use crate::widgets::{fit_menu, icon, icon_button, segmented, spinner};
use diskdiff_engine::{PrunePlan, RetentionPolicy, ScanOptions, adb, retention};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Disableable, Sizable};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::path::PathBuf;

const WEEKDAYS: [&str; 7] = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];
const WEEKDAYS_SHORT: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

pub struct SchedulesView {
    state: Entity<AppState>,
    focus: FocusHandle,
    prev_focus: Option<FocusHandle>,
    open: bool,
    pruning: bool,
    note: Option<SharedString>,
    _tasks: Vec<Task<()>>,
}

impl SchedulesView {
    pub fn new(state: Entity<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        cx.observe(&state, |this, state, cx| {
            if !state.read(cx).show_schedules && this.open {
                this.open = false;
            }
            cx.notify();
        })
        .detach();
        let _ = window;
        SchedulesView {
            state,
            focus: cx.focus_handle(),
            prev_focus: None,
            open: false,
            pruning: false,
            note: None,
            _tasks: Vec::new(),
        }
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(f) = self.prev_focus.take() {
            f.focus(window, cx);
        }
        self.state.update(cx, |s, cx| {
            s.show_schedules = false;
            cx.notify();
        });
    }

    fn confirm_background_scans(&self, window: &mut Window, cx: &mut Context<Self>) {
        let message = if cfg!(target_os = "macos") {
            "DiskDiff will add a background item in System Settings under General → Login Items & Extensions so your scheduled scans can run while the app is closed. macOS may show a notification."
        } else {
            "DiskDiff will register a background schedule with your system so your scheduled scans can run while the app is closed."
        };
        let answer = window.prompt(
            PromptLevel::Info,
            "Allow scheduled scans in the background?",
            Some(message),
            &["Cancel", "Allow background scans"],
            cx,
        );
        let state = self.state.clone();
        cx.spawn(async move |_, cx| {
            if answer.await == Ok(1) {
                let _ = state.update(cx, |s, cx| s.set_background_scans_enabled(true, cx));
            }
        })
        .detach();
    }

    fn toggle_automatic_cleanup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut retention = self.state.read(cx).settings.retention.clone();
        if retention.enabled {
            retention.enabled = false;
            self.state.update(cx, |s, cx| s.set_retention(retention, cx));
            return;
        }

        let names = self.cleanup_names(cx);
        let answer = window.prompt(
            PromptLevel::Warning,
            "Turn on automatic scan cleanup?",
            Some(&format!(
                "After each saved scan, DiskDiff permanently deletes old scans of {names} using the periods you set. Scans of other locations and the files on your disk aren’t touched."
            )),
            &["Cancel", "Turn on"],
            cx,
        );
        let state = self.state.clone();
        cx.spawn(async move |_, cx| {
            if answer.await == Ok(1) {
                let _ = state.update(cx, |s, cx| {
                    let mut retention = s.settings.retention.clone();
                    retention.enabled = true;
                    s.set_retention(retention, cx);
                });
            }
        })
        .detach();
    }

    fn confirm_cleanup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = self.state.read(cx);
        let policy = RetentionPolicy::from(&state.settings.retention);
        let plan = retention::plan_prune(&state.scans, &policy, schedule::now_unix());
        let count = plan.delete.len();
        if self.pruning || count == 0 {
            return;
        }
        let names = self.cleanup_names(cx);
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("Permanently delete {count} old {} of {names}?", if count == 1 { "scan" } else { "scans" }),
            Some("Deleted scans can’t be recovered. Scans of other locations and the files on your disk aren’t touched."),
            &["Cancel", "Delete scans"],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if answer.await == Ok(1) {
                let _ = this.update(cx, |this, cx| this.prune_now(plan, cx));
            }
        })
        .detach();
    }

    /// The locations picked for cleanup, for confirmations: "Downloads and Photos".
    fn cleanup_names(&self, cx: &App) -> String {
        let s = self.state.read(cx);
        let names: Vec<String> = s.settings.retention.locations.iter().map(|l| s.location_name(l)).collect();
        match names.split_last() {
            Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
            _ => names.concat(),
        }
    }

    fn prune_now(&mut self, plan: PrunePlan, cx: &mut Context<Self>) {
        if self.pruning {
            return;
        }
        self.pruning = true;
        self.note = None;
        let task = self.state.update(cx, |s, cx| s.run_retention(Some(plan), cx));
        let done = cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| {
                this.pruning = false;
                this.note = Some(match res {
                    Ok(out) => format!(
                        "Deleted {} saved scan{}",
                        out.deleted_scans,
                        if out.deleted_scans == 1 { "" } else { "s" }
                    )
                    .into(),
                    Err(_) => "Cleanup stopped. No scans were deleted.".into(),
                });
                cx.notify();
            });
        });
        self._tasks.push(done);
        self._tasks.retain(|t| !t.is_ready());
        cx.notify();
    }
}

impl Render for SchedulesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.open {
            self.open = true;
            self.note = None;
            self.prev_focus = window.focused(cx);
            self.focus.focus(window, cx);
            self.state.update(cx, |s, cx| s.refresh_schedule_status(cx));
        }

        let p = cx.palette();
        let shared_row = if self.state.read(cx).settings.same_schedule { 56. } else { 0. };
        let cleanup_count = self.state.read(cx).settings.locations.len();
        let local_count = self
            .state
            .read(cx)
            .settings
            .locations
            .iter()
            .filter(|l| !adb::is_adb(l))
            .count();
        // Fit the modal to its content up to 84% of the viewport; scroll beyond.
        // An explicit `.h()` is required so the `overflow_y_scrollbar` child
        // doesn't collapse to 0 px in Taffy flexbox.
        let content = 46. + 50. + 126. + 36. + (local_count.max(1) as f32) * 62. + 290. + (cleanup_count as f32) * 24. + 72. + shared_row;
        let max_h = (f32::from(window.viewport_size().height) * 0.84).max(320.);
        let height = content.min(max_h);

        let modal = div()
            .id("schedules-modal")
            .w(px(760.))
            .max_w(relative(0.95))
            .h(px(height))
            .flex()
            .flex_col()
            .bg(p.elevated)
            .border_1()
            .border_color(p.border)
            .rounded(px(10.))
            .shadow_lg()
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(self.header(&p, cx))
            .child(
                div()
                    .id("schedules-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(self.body(&p, cx)),
            )
            .child(self.footer(&p, cx));

        div()
            .id("schedules-overlay")
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(p.shadow)
            .occlude()
            .cursor_default()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.key == "escape" {
                    cx.stop_propagation();
                    this.close(window, cx);
                }
            }))
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, window, cx| this.close(window, cx)))
            .child(modal)
    }
}

impl SchedulesView {
    fn header(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.state.read(cx);
        let settings = &state.settings;
        let count = settings.locations.iter().filter(|l| settings.schedule_for(l).cadence.is_enabled()).count();
        let suffix = if count == 1 { "" } else { "s" };
        let subtitle = if count == 0 {
            "No location schedules".to_string()
        } else if state.scheduler_backend.active {
            format!("{count} scheduled location{suffix}")
        } else {
            format!("{count} location{suffix} with a saved schedule")
        };
        div()
            .flex_shrink_0()
            .px(px(18.))
            .py(px(12.))
            .flex()
            .items_center()
            .gap(px(10.))
            .border_b_1()
            .border_color(p.border)
            .child(div().text_size(px(14.)).font_weight(FontWeight::SEMIBOLD).child("Scheduled scans"))
            .child(div().text_size(px(12.)).text_color(p.dim).child(subtitle))
            .child(div().flex_1())
            .child(icon_button("schedules-close", IconName::X, "Close", {
                let this = cx.entity();
                move |window, cx| this.update(cx, |this, cx| this.close(window, cx))
            }))
    }

    fn body(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let (backend, background_allowed, skip_battery, show_menubar, notify_mode, retention, scanning, rows, skipped_adb, plan, cleanup_rows, shared) = {
            let s = self.state.read(cx);
            let local_locations: Vec<PathBuf> =
                s.settings.locations.iter().filter(|l| !adb::is_adb(l)).cloned().collect();
            let skipped_adb = s.settings.locations.len().saturating_sub(local_locations.len());
            let rows: Vec<_> = local_locations
                .into_iter()
                .map(|root| {
                    let sched = s.settings.schedule_for(&root);
                    let name = s.location_name(&root);
                    let detail = s.location_detail(&root);
                    let run_rec = s.schedule_status.runs.get(&root).cloned();
                    (root, name, detail, sched, run_rec)
                })
                .collect();
            let policy = RetentionPolicy::from(&s.settings.retention);
            let now = schedule::now_unix();
            let plan = retention::plan_prune(&s.scans, &policy, now);
            let cleanup_rows: Vec<CleanupRow> = s
                .settings
                .locations
                .iter()
                .map(|root| {
                    let keep = s.settings.retention.periods_for(root);
                    let only = RetentionPolicy { enabled: true, locations: vec![(root.clone(), keep.into())] };
                    let plan = retention::plan_prune(&s.scans, &only, now);
                    CleanupRow {
                        root: root.clone(),
                        name: s.location_name(root),
                        picked: s.settings.retention.locations.contains(root),
                        keep,
                        saved: plan.delete.len() + plan.kept,
                        delete: plan.delete.len(),
                    }
                })
                .collect();
            (
                s.scheduler_backend.clone(),
                s.settings.background_scans_enabled,
                s.settings.skip_on_battery,
                s.settings.show_scan_menubar_icon,
                s.settings.scan_notifications,
                s.settings.retention.clone(),
                s.is_scanning(),
                rows,
                skipped_adb,
                plan,
                cleanup_rows,
                s.settings.same_schedule.then(|| s.settings.shared_schedule.clone()),
            )
        };
        let same_schedule = shared.is_some();
        let local_count = rows.len();

        let has_schedule = rows.iter().any(|(_, _, _, sched, _)| sched.cadence.is_enabled());
        let mut list = div().flex().flex_col().gap(px(6.));
        if rows.is_empty() {
            list = list.child(
                div()
                    .py(px(14.))
                    .text_size(px(12.))
                    .text_color(p.dim)
                    .child("Add a local folder or disk location first to schedule automatic scans."),
            );
        } else {
            if let Some(sched) = shared {
                list = list.child(self.shared_schedule_row(p, sched));
            }
            for (ix, (root, name, detail, sched, run_rec)) in rows.into_iter().enumerate() {
                list = list.child(self.location_row(p, ix, root, name, detail, sched, run_rec, same_schedule, backend.active, scanning));
            }
        }

        let state_bat = self.state.clone();
        let state_bar = self.state.clone();
        let state_not = self.state.clone();
        let state_off = self.state.clone();
        let state_retry = self.state.clone();
        let notify_ix = match notify_mode {
            ScanNotify::Off => 0,
            ScanNotify::Finish => 1,
            ScanNotify::StartAndFinish => 2,
        };
        let visibility_control: AnyElement = if cfg!(target_os = "macos") {
            toggle_row(
                p,
                "sched-menubar",
                show_menubar,
                "Menu bar icon while scanning",
                "Show a temporary menu bar icon with progress and a Cancel button while a scheduled scan runs",
                move |next, cx| state_bar.update(cx, |s, cx| s.set_show_scan_menubar_icon(next, cx)),
            )
            .into_any_element()
        } else {
            div()
                .flex()
                .items_center()
                .gap(px(7.))
                .child(div().text_size(px(12.)).text_color(p.dim).child("Notifications"))
                .child(segmented(
                    "sched-notify",
                    &["Off", "Finish", "Start & finish"],
                    notify_ix,
                    &[true, true, true],
                    move |ix, cx| {
                        let mode = match ix {
                            0 => ScanNotify::Off,
                            1 => ScanNotify::Finish,
                            _ => ScanNotify::StartAndFinish,
                        };
                        state_not.update(cx, |s, cx| s.set_scan_notifications(mode, cx));
                    },
                ))
                .into_any_element()
        };

        div()
            .px(px(18.))
            .py(px(14.))
            .flex()
            .flex_col()
            .gap(px(18.))
            // Status & options card
            .child(
                div()
                    .px(px(12.))
                    .py(px(10.))
                    .rounded(px(8.))
                    .bg(p.column)
                    .border_1()
                    .border_color(p.border)
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .flex_wrap()
                            .gap(px(8.))
                            .min_w_0()
                            .child(
                                div()
                                    .size(px(8.))
                                    .flex_shrink_0()
                                    .rounded(px(4.))
                                    .bg(if backend.active { p.down } else { p.faint }),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .child(backend.backend),
                                    )
                                    .child(div().text_size(px(11.)).text_color(p.dim).child(backend.detail)),
                            )
                            .when(backend.supported, |el| {
                                el.child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .gap(px(8.))
                                        .when(!background_allowed && has_schedule, |el| {
                                            el.child(
                                                Button::new("sched-allow")
                                                    .small()
                                                    .label("Allow background scans…")
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.confirm_background_scans(window, cx);
                                                    })),
                                            )
                                        })
                                        .when(background_allowed && has_schedule && !backend.active, |el| {
                                            el.child(
                                                Button::new("sched-retry")
                                                    .small()
                                                    .label("Try again")
                                                    .on_click(move |_, _, cx| {
                                                        state_retry.update(cx, |s, cx| s.set_background_scans_enabled(true, cx));
                                                    }),
                                            )
                                        })
                                        .when(background_allowed || backend.installed, |el| {
                                            el.child(
                                                Button::new("sched-off")
                                                    .small()
                                                    .label(if background_allowed { "Turn off" } else { "Remove background item" })
                                                    .on_click(move |_, _, cx| {
                                                        state_off.update(cx, |s, cx| s.set_background_scans_enabled(false, cx));
                                                    }),
                                            )
                                        }),
                                )
                            }),
                    )
                    .child(
                        div()
                            .pt(px(8.))
                            .border_t_1()
                            .border_color(p.border)
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap(px(12.))
                            .child(toggle_row(
                                p,
                                "sched-battery",
                                skip_battery,
                                "Skip on battery",
                                "Pause scheduled scans while running on laptop battery power",
                                move |next, cx| state_bat.update(cx, |s, cx| s.set_skip_on_battery(next, cx)),
                            ))
                            .child(visibility_control),
                    ),
            )
            // Locations section
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(div().text_size(px(12.5)).font_weight(FontWeight::SEMIBOLD).child("Locations"))
                            .child(div().text_size(px(11.)).text_color(p.dim).child(
                                "Runs quietly at low priority so it stays out of your way",
                            ))
                            .child(div().flex_1())
                            .when(local_count > 1 || same_schedule, |el| {
                                let state = self.state.clone();
                                el.child(same_or_each("sched-mode", same_schedule, move |same, cx| {
                                    state.update(cx, |s, cx| s.set_same_schedule(same, cx))
                                }))
                            }),
                    )
                    .child(list)
                    .when(skipped_adb > 0, |el| {
                        el.child(div().text_size(px(11.)).text_color(p.dim).child(format!(
                            "{skipped_adb} Android device location{} can only be scanned manually when connected.",
                            if skipped_adb == 1 { "" } else { "s" }
                        )))
                    }),
            )
            .child(self.retention_section(p, retention, cleanup_rows, plan.delete.len(), plan.kept, cx))
    }

    #[allow(clippy::too_many_arguments)]
    fn location_row(
        &self,
        p: &Palette,
        ix: usize,
        root: PathBuf,
        name: String,
        detail: String,
        sched: LocationSchedule,
        run: Option<crate::settings::RunRecord>,
        same_schedule: bool,
        background_active: bool,
        scanning: bool,
    ) -> impl IntoElement {
        let enabled = sched.cadence.is_enabled();

        let status_line = match run {
            _ if enabled && !background_active => format!("Saved schedule · {}", schedule::summary_text(&sched)),
            Some(r) => {
                let when = r
                    .last_attempt_at
                    .map(|t| format!("Last run {}", format::date(t)))
                    .unwrap_or_default();
                if r.message.is_empty() {
                    when
                } else if when.is_empty() {
                    r.message
                } else {
                    format!("{when} · {}", r.message)
                }
            }
            None if enabled => format!("Scheduled: {}", schedule::summary_text(&sched)),
            None => "Not scheduled".into(),
        };

        let state_run = self.state.clone();
        let root_run = root.clone();

        div()
            .px(px(12.))
            .py(px(10.))
            .rounded(px(8.))
            .border_1()
            .border_color(p.border)
            .bg(p.bg)
            .flex()
            .items_center()
            .gap(px(10.))
            .child(icon(IconName::HardDrive, 15., p.dim))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .gap(px(6.))
                            .min_w_0()
                            .child(div().flex_shrink_0().font_weight(FontWeight::MEDIUM).text_size(px(12.5)).child(name))
                            .when(!detail.is_empty(), |el| {
                                el.child(
                                    div()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_ellipsis_start()
                                        .text_size(px(11.))
                                        .text_color(p.faint)
                                        .child(detail),
                                )
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(p.dim)
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(status_line),
                    ),
            )
            .when(!same_schedule, |el| el.child(self.schedule_controls(p, ix.to_string(), Some(root), sched)))
            .child(
                Button::new(SharedString::from(format!("sched-run-{ix}")))
                    .small()
                    .ghost()
                    .label("Scan now")
                    .tooltip("Scan this location once")
                    .disabled(scanning)
                    .on_click(move |_, _, cx| {
                        state_run.update(cx, |s, cx| {
                            let opts = ScanOptions { temporary: false, scheduled: true, background: true };
                            if s.try_start_scan_with(root_run.clone(), opts, true, cx).is_some() {
                                s.notify_toast_path("Scan started", &root_run, cx);
                            }
                        });
                    }),
            )
    }

    /// The schedule every location follows, above the locations themselves.
    fn shared_schedule_row(&self, p: &Palette, sched: LocationSchedule) -> impl IntoElement {
        div()
            .px(px(12.))
            .py(px(10.))
            .rounded(px(8.))
            .border_1()
            .border_color(p.border)
            .bg(p.column)
            .flex()
            .items_center()
            .gap(px(10.))
            .child(div().flex_1().font_weight(FontWeight::MEDIUM).text_size(px(12.5)).child("All locations"))
            .child(self.schedule_controls(p, "all".into(), None, sched))
    }

    /// Off/Daily/Weekly with day and time, for one location or (`None`) for all.
    fn schedule_controls(
        &self,
        p: &Palette,
        key: String,
        root: Option<PathBuf>,
        sched: LocationSchedule,
    ) -> impl IntoElement {
        let cadence_ix = match sched.cadence {
            ScheduleCadence::Off => 0,
            ScheduleCadence::Daily => 1,
            ScheduleCadence::Weekly { .. } => 2,
        };
        let weekday = match sched.cadence {
            ScheduleCadence::Weekly { weekday } => (weekday % 7) as usize,
            _ => 6, // Sunday default when switching to Weekly
        };
        let (state_cad, root_cad, sched_cad) = (self.state.clone(), root.clone(), sched.clone());
        let (state_wd, root_wd, sched_wd) = (self.state.clone(), root.clone(), sched.clone());
        let (state_time, root_time, sched_time) = (self.state.clone(), root, sched.clone());

        div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(10.))
            .child(segmented(
                SharedString::from(format!("sched-cad-{key}")),
                &["Off", "Daily", "Weekly"],
                cadence_ix,
                &[true, true, true],
                move |picked, cx| {
                    let mut next = sched_cad.clone();
                    next.cadence = match picked {
                        1 => ScheduleCadence::Daily,
                        2 => ScheduleCadence::Weekly { weekday: weekday as u8 },
                        _ => ScheduleCadence::Off,
                    };
                    state_cad.update(cx, |s, cx| s.set_schedule(root_cad.clone(), next, cx));
                },
            ))
            .when(matches!(sched.cadence, ScheduleCadence::Weekly { .. }), |el| {
                el.child(
                    Button::new(SharedString::from(format!("sched-wd-{key}")))
                        .small()
                        .label(WEEKDAYS_SHORT[weekday])
                        .dropdown_menu(move |mut menu, _, _| {
                            for (wi, &day) in WEEKDAYS.iter().enumerate() {
                                let st = state_wd.clone();
                                let r = root_wd.clone();
                                let mut next = sched_wd.clone();
                                next.cadence = ScheduleCadence::Weekly { weekday: wi as u8 };
                                menu = menu.item(
                                    PopupMenuItem::new(day)
                                        .checked(wi == weekday)
                                        .on_click(move |_, _, cx| st.update(cx, |s, cx| s.set_schedule(r.clone(), next.clone(), cx))),
                                );
                            }
                            menu
                        }),
                )
            })
            .when(sched.cadence.is_enabled(), |el| {
                // Hour and minute apart: one list of every time is too long to pick from.
                let part = |id: &str, current: u8, choices: Vec<u8>, set: fn(&mut LocationSchedule, u8)| {
                    let (state, root, sched) = (state_time.clone(), root_time.clone(), sched_time.clone());
                    Button::new(SharedString::from(format!("{id}-{key}")))
                        .small()
                        .label(format!("{current:02}"))
                        .dropdown_menu(move |menu, window, _| {
                            let mut menu = fit_menu(menu, window);
                            for &value in &choices {
                                let (state, root) = (state.clone(), root.clone());
                                let mut next = sched.clone();
                                set(&mut next, value);
                                menu = menu.item(
                                    PopupMenuItem::new(format!("{value:02}")).checked(value == current).on_click(
                                        move |_, _, cx| {
                                            state.update(cx, |s, cx| s.set_schedule(root.clone(), next.clone(), cx))
                                        },
                                    ),
                                );
                            }
                            menu
                        })
                };
                el.child(
                    div()
                        .flex()
                        .flex_shrink_0()
                        .items_center()
                        .gap(px(3.))
                        .child(part("sched-hour", sched.hour.min(23), (0..24).collect(), |s, v| s.hour = v))
                        .child(div().text_size(px(12.)).text_color(p.dim).child(":"))
                        .child(part("sched-minute", sched.minute.min(59), (0..60).step_by(5).collect(), |s, v| {
                            s.minute = v;
                        })),
                )
            })
    }

    fn retention_section(
        &self,
        p: &Palette,
        r: RetentionSettings,
        rows: Vec<CleanupRow>,
        would_delete: usize,
        would_keep: usize,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let none_picked = !rows.iter().any(|row| row.picked);
        let preview = if none_picked {
            "Tick at least one location to clean up.".to_string()
        } else if would_delete == 0 {
            "The ticked locations have no old scans to delete.".to_string()
        } else {
            format!(
                "Cleaning up now would delete {would_delete} scan{} of the ticked locations and keep {would_keep}.",
                if would_delete == 1 { "" } else { "s" }
            )
        };
        // A period menu for one location, or with `None` for the shared periods.
        let duration_menu = |id: String,
                             root: Option<PathBuf>,
                             unit: &'static str,
                             choices: &'static [u32],
                             current: u32,
                             set: fn(&mut KeepPeriods, u32)| {
            let state = self.state.clone();
            Button::new(SharedString::from(id))
                .small()
                .label(format!("{current} {unit}"))
                .dropdown_menu(move |mut menu, _, _| {
                    for &value in choices {
                        let (state, root) = (state.clone(), root.clone());
                        menu = menu.item(
                            PopupMenuItem::new(format!("{value} {unit}"))
                                .checked(current == value)
                                .on_click(move |_, _, cx| {
                                    state.update(cx, |s, cx| {
                                        let mut updated = s.settings.retention.clone();
                                        match &root {
                                            Some(root) => set(updated.own.entry(root.clone()).or_insert(updated.keep), value),
                                            None => set(&mut updated.keep, value),
                                        }
                                        s.set_retention(updated, cx);
                                    });
                                }),
                        );
                    }
                    menu
                })
                .into_any_element()
        };
        // Days, weeks and months, in that order.
        let menus = |key: &str, root: Option<&PathBuf>, k: KeepPeriods| {
            [
                duration_menu(format!("ret-days-{key}"), root.cloned(), "days", &[3, 7, 14, 30], k.keep_daily_days, |k, v| {
                    k.keep_daily_days = v;
                }),
                duration_menu(format!("ret-weeks-{key}"), root.cloned(), "weeks", &[2, 4, 8, 12], k.keep_weekly_weeks, |k, v| {
                    k.keep_weekly_weeks = v;
                }),
                duration_menu(format!("ret-months-{key}"), root.cloned(), "months", &[3, 6, 12, 24, 36], k.keep_monthly_months, |k, v| {
                    k.keep_monthly_months = v;
                }),
            ]
        };
        let show_mode = rows.len() > 1 || r.per_location;
        // One line for all ticked locations, or one for each.
        let mut lines: Vec<(SharedString, [AnyElement; 3])> = Vec::new();
        if r.per_location {
            for (ix, row) in rows.iter().enumerate().filter(|(_, row)| row.picked) {
                lines.push((row.name.clone().into(), menus(&ix.to_string(), Some(&row.root), row.keep)));
            }
        } else {
            lines.push(("All ticked locations".into(), menus("all", None, r.keep)));
        }
        let cell = || div().w(px(150.)).flex_shrink_0();
        let periods = div()
            .flex()
            .flex_col()
            .gap(px(7.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .text_size(px(11.))
                    .text_color(p.dim)
                    .child(div().flex_1())
                    .children(["Keep every scan for", "then one per week for", "then one per month for"].map(|t| cell().child(t))),
            )
            .when(lines.is_empty(), |el| {
                el.child(div().text_color(p.dim).child("Tick a location above to set how long its scans are kept."))
            })
            .children(lines.into_iter().map(|(name, menus)| {
                div()
                    .flex()
                    .items_center()
                    .child(div().flex_1().min_w_0().pr(px(8.)).truncate().child(name))
                    .children(menus.map(|m| cell().flex().child(m)))
            }));

        let mut cleanup_list = div().flex().flex_col().gap(px(6.));
        for (ix, row) in rows.into_iter().enumerate() {
            let state = self.state.clone();
            let root = row.root;
            let count = format!("{} saved scan{}", row.saved, if row.saved == 1 { "" } else { "s" });
            let detail = if row.picked && row.delete > 0 { format!("{count}, {} would be deleted", row.delete) } else { count };
            cleanup_list = cleanup_list.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(toggle_row(
                        p,
                        ("ret-location", ix),
                        row.picked,
                        row.name,
                        "Delete old scans of this location",
                        move |next, cx| {
                            state.update(cx, |s, cx| {
                                let mut updated = s.settings.retention.clone();
                                updated.locations.retain(|l| *l != root);
                                if next {
                                    updated.locations.push(root.clone());
                                }
                                // Nothing left to clean up: don't keep saying "On".
                                updated.enabled &= !updated.locations.is_empty();
                                s.set_retention(updated, cx);
                            })
                        },
                    ))
                    .child(div().text_size(px(11.)).text_color(p.dim).child(detail)),
            );
        }

        div()
            .pt(px(14.))
            .border_t_1()
            .border_color(p.border)
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap(px(8.))
                    .child(
                        div().text_size(px(12.5)).font_weight(FontWeight::SEMIBOLD).child("Automatic scan cleanup"),
                    )
                    .child(div().text_size(px(11.5)).text_color(p.dim).child(if r.enabled { "On" } else { "Off" }))
                    .child(div().flex_1())
                    .child(
                        Button::new("ret-enabled")
                            .small()
                            .label(if r.enabled { "Turn off" } else { "Turn on…" })
                            .disabled(!r.enabled && none_picked)
                            .on_click(cx.listener(|this, _, window, cx| this.toggle_automatic_cleanup(window, cx))),
                    ),
            )
            .child(div().text_size(px(11.5)).text_color(p.dim).child(
                "Permanently deletes old DiskDiff scans of the locations you tick, after each saved scan. The files on your disk are never touched.",
            ))
            .child(cleanup_list)
            .child(
                div()
                    .px(px(12.))
                    .py(px(10.))
                    .rounded(px(8.))
                    .bg(p.column)
                    .border_1()
                    .border_color(p.border)
                    .flex()
                    .flex_col()
                    .gap(px(7.))
                    .text_size(px(12.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(div().font_weight(FontWeight::MEDIUM).child("How long scans are kept"))
                            .when(show_mode, |el| {
                                let state = self.state.clone();
                                el.child(same_or_each("ret-mode", !r.per_location, move |same, cx| {
                                    state.update(cx, |s, cx| {
                                        let mut updated = s.settings.retention.clone();
                                        updated.per_location = !same;
                                        s.set_retention(updated, cx);
                                    })
                                }))
                            }),
                    )
                    .child(periods)
                    .child(
                        div().text_size(px(11.5)).text_color(p.dim).child(
                            "Cleanup deletes older scans beyond these periods. Pinned scans and the newest scan per location are always kept.",
                        ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(div().text_size(px(11.5)).text_color(p.dim).child(preview))
                    .child(
                        Button::new("ret-prune-now")
                            .small()
                            .label(if self.pruning { "Cleaning up…" } else { "Clean up now…" })
                            .disabled(self.pruning || would_delete == 0)
                            .on_click(cx.listener(|this, _, window, cx| this.confirm_cleanup(window, cx))),
                    ),
            )
    }

    fn footer(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let state_manage = self.state.clone();
        div()
            .flex_shrink_0()
            .px(px(18.))
            .py(px(10.))
            .flex()
            .items_center()
            .gap(px(10.))
            .border_t_1()
            .border_color(p.border)
            .text_size(px(12.))
            .when(self.pruning, |el| {
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .text_color(p.dim)
                        .child(spinner(p.accent, 12.))
                        .child("Cleaning up…"),
                )
            })
            .when_some(self.note.clone(), |el, note| el.child(div().text_color(p.down).child(note)))
            .child(div().flex_1())
            .child(
                Button::new("sched-open-manage")
                    .small()
                    .ghost()
                    .label("Manage scans…")
                    .on_click(move |_, _, cx| {
                        state_manage.update(cx, |s, cx| {
                            s.show_schedules = false;
                            s.show_manage = true;
                            cx.notify();
                        });
                    }),
            )
            .child(
                Button::new("sched-done")
                    .small()
                    .primary()
                    .label("Done")
                    .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
            )
    }
}

/// Switches a setting between one value for all locations and one for each.
fn same_or_each(id: &'static str, same: bool, on_pick: impl Fn(bool, &mut App) + 'static) -> impl IntoElement {
    segmented(id, &["Same for all", "Per location"], usize::from(!same), &[true, true], move |ix, cx| on_pick(ix == 0, cx))
}

/// One location in the cleanup section.
struct CleanupRow {
    root: PathBuf,
    name: String,
    picked: bool,
    keep: KeepPeriods,
    /// Saved scans of this location, and how many of them cleanup would delete.
    saved: usize,
    delete: usize,
}

fn toggle_row(
    p: &Palette,
    id: impl Into<ElementId>,
    checked: bool,
    label: impl Into<SharedString>,
    tip: &'static str,
    on_toggle: impl Fn(bool, &mut App) + 'static,
) -> impl IntoElement {
    let hover_border = p.dim;
    div()
        .id(id)
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(7.))
        .cursor_default()
        .tooltip(move |w, cx| Tooltip::new(tip).build(w, cx))
        .on_click(move |_, _, cx| on_toggle(!checked, cx))
        .child(
            div()
                .size(px(15.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(4.))
                .border_1()
                .when(checked, |el| el.bg(p.accent).border_color(p.accent))
                .when(!checked, |el| el.bg(p.control).border_color(p.faint).hover(move |s| s.border_color(hover_border)))
                .when(checked, |el| el.child(icon(IconName::Check, 11., p.on_selected))),
        )
        .child(div().text_size(px(12.)).text_color(p.text).child(label.into()))
}
