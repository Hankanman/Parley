//! "Storage" settings page: where recordings go, what's using disk space,
//! and the jobs that tidy it up. The work is in `parley_core::storage`.
//!
//! Like `export_folder`, it keeps its own small global rather than growing
//! `SettingsCache`: measuring walks the recordings folder, so it only
//! happens when this page is first shown, after a job, or on Refresh.

use std::path::PathBuf;

use gpui_kit::component::{
    button::Button,
    h_flex,
    setting::{SettingGroup, SettingItem, SettingPage},
    v_flex, ActiveTheme, Disableable as _, IconName, WindowExt as _,
};
use gpui_kit::*;

use parley_core::storage::{self, Outcome, StorageProgress, StorageReport, Usage};

use super::state::SettingsCache;
use super::SettingsView;
use crate::app_state::AppServices;
use crate::runtime::Io;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Job {
    Consolidate,
    CleanRaw,
    Compress,
}

#[derive(Default)]
struct StorageCache {
    report: Option<StorageReport>,
    measuring: bool,
    running: Option<Job>,
    progress: StorageProgress,
    /// (ok, text) from the last job or folder change.
    status: Option<(bool, String)>,
}

impl Global for StorageCache {}

pub fn page(view: &Entity<SettingsView>, cx: &mut Context<SettingsView>) -> SettingPage {
    if !cx.has_global::<StorageCache>() {
        cx.set_global(StorageCache::default());
    }

    SettingPage::new("Storage")
        .icon(IconName::Folder)
        .group(folder_group(view))
        .group(usage_group(view))
        .group(tidy_group(view, cx))
}

pub fn on_progress(progress: StorageProgress, cx: &mut Context<SettingsView>) {
    if cx.has_global::<StorageCache>() {
        cx.global_mut::<StorageCache>().progress = progress;
        cx.notify();
    }
}

fn folder_group(view: &Entity<SettingsView>) -> SettingGroup {
    let view = view.clone();
    SettingGroup::new().title("Recordings folder").item(
        SettingItem::render(move |_options, _window, cx| {
            let folder = SettingsCache::global(cx).recording.save_folder.clone();
            let busy = cx.global::<StorageCache>().running.is_some();
            let view = view.clone();
            h_flex()
                .w_full()
                .justify_between()
                .gap_3()
                .child(div().flex_1().min_w_0().child(folder.to_string_lossy().to_string()))
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("change-save-folder")
                                .outline()
                                .label("Change…")
                                .disabled(busy)
                                .on_click(move |_, _, cx| choose_folder(view.clone(), cx)),
                        )
                        .child(Button::new("open-save-folder").outline().label("Open folder").on_click(
                            move |_, _, _cx| {
                                let _ = std::process::Command::new("xdg-open").arg(&folder).spawn();
                            },
                        )),
                )
                .into_any_element()
        })
        .keywords(["save folder", "recordings folder", "location"]),
    )
}

fn usage_group(view: &Entity<SettingsView>) -> SettingGroup {
    let view = view.clone();
    SettingGroup::new().title("Disk usage").item(
        SettingItem::render(move |_options, _window, cx| {
            // Measured the first time the page is actually shown.
            let cache = cx.global::<StorageCache>();
            if cache.report.is_none() && !cache.measuring && cache.status.is_none() {
                measure(view.clone(), cx);
            }
            let cache = cx.global::<StorageCache>();
            let measuring = cache.measuring;
            let muted = cx.theme().muted_foreground;
            let rows = cache.report.as_ref().map(usage_rows).unwrap_or_default();
            let view = view.clone();
            v_flex()
                .w_full()
                .gap_2()
                .children(rows.into_iter().map(|(label, value)| {
                    h_flex()
                        .w_full()
                        .justify_between()
                        .gap_3()
                        .child(div().text_color(muted).child(label))
                        .child(value)
                }))
                .child(
                    h_flex().child(
                        Button::new("storage-refresh")
                            .outline()
                            .label(if measuring { "Measuring…" } else { "Refresh" })
                            .loading(measuring)
                            .disabled(measuring)
                            .on_click(move |_, _, cx| measure(view.clone(), cx)),
                    ),
                )
                .into_any_element()
        })
        .keywords(["disk", "space", "size", "usage"]),
    )
}

fn usage_rows(report: &StorageReport) -> Vec<(String, String)> {
    let mut rows = vec![
        (
            format!("Recordings ({})", report.recordings.count),
            format_bytes(report.recordings.bytes),
        ),
        ("AI models".to_string(), format_bytes(report.models_bytes)),
        ("Database".to_string(), format_bytes(report.database_bytes)),
    ];
    if report.unlinked.count > 0 {
        rows.push((
            format!("Folders not linked to a meeting ({})", report.unlinked.count),
            format_bytes(report.unlinked.bytes),
        ));
    }
    if report.missing > 0 {
        rows.push(("Meetings whose folder is missing".to_string(), report.missing.to_string()));
    }
    rows
}

fn tidy_group(view: &Entity<SettingsView>, cx: &App) -> SettingGroup {
    let mut items = Vec::new();
    if let Some((ok, text)) = cx.global::<StorageCache>().status.clone() {
        items.push(SettingItem::render(move |_options, _window, cx| {
            let color = if ok { cx.theme().success } else { cx.theme().danger };
            div().w_full().text_sm().text_color(color).child(text.clone()).into_any_element()
        }));
    }
    items.extend([Job::Consolidate, Job::CleanRaw, Job::Compress].map(|job| job_item(view, job)));
    SettingGroup::new().title("Tidy up").items(items)
}

struct JobText {
    id: &'static str,
    title: &'static str,
    description: &'static str,
    button: &'static str,
    confirm: &'static str,
}

impl Job {
    fn text(self) -> JobText {
        match self {
            Job::Consolidate => JobText {
                id: "storage-consolidate",
                title: "Bring recordings together",
                description: "Move recordings saved elsewhere into the recordings folder.",
                button: "Move…",
                confirm: "Moves these recordings into your recordings folder. Your meetings \
                          stay linked to their audio.",
            },
            Job::CleanRaw => JobText {
                id: "storage-clean-raw",
                title: "Remove raw audio",
                description: "Raw audio is left behind when a recording couldn't be compressed. \
                              It's compressed first if that never happened.",
                button: "Remove…",
                confirm: "Deletes the raw audio and keeps the compressed recording. Any recording \
                          that can't be compressed and checked keeps its raw audio.",
            },
            Job::Compress => JobText {
                id: "storage-compress",
                title: "Compress imported audio",
                description: "Replace Parley's copies of imported WAV and FLAC files with AAC, \
                              the format recordings use.",
                button: "Compress…",
                confirm: "Replaces Parley's WAV and FLAC copies with 192 kbps AAC. This can't be \
                          undone and loses a little quality. The files you imported from aren't \
                          touched.",
            },
        }
    }

    fn usage(self, report: &StorageReport) -> Usage {
        match self {
            Job::Consolidate => report.outside,
            Job::CleanRaw => report.raw,
            Job::Compress => report.lossless,
        }
    }
}

fn job_item(view: &Entity<SettingsView>, job: Job) -> SettingItem {
    let view = view.clone();
    // Laid out here rather than with `SettingItem::new`, whose fixed-width
    // field column cuts off a size next to a button.
    SettingItem::render(move |_options, _window, cx| {
        let text = job.text();
        let cache = cx.global::<StorageCache>();
        let usage = cache.report.as_ref().map(|r| job.usage(r));
        let running = cache.running == Some(job);
        let label = if running {
            format!("{} of {}", cache.progress.done, cache.progress.total)
        } else {
            match usage {
                None => String::new(),
                Some(u) if u.count == 0 => "Nothing to do".to_string(),
                Some(u) => describe(u),
            }
        };
        let nothing = usage.is_none_or(|u| u.count == 0);
        let disabled = nothing || cache.running.is_some() || cache.measuring;
        let muted = cx.theme().muted_foreground;
        let view = view.clone();
        h_flex()
            .w_full()
            .gap_3()
            .items_center()
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .text_sm()
                    .child(text.title)
                    .child(div().text_color(muted).child(text.description)),
            )
            .child(div().flex_shrink_0().text_sm().text_color(muted).child(label))
            .child(
                Button::new(text.id)
                    .outline()
                    .label(text.button)
                    .loading(running)
                    .disabled(disabled)
                    .on_click(move |_, window, cx| {
                        if let Some(usage) = usage {
                            confirm(job, usage, view.clone(), window, cx);
                        }
                    }),
            )
            .into_any_element()
    })
    .keywords([job.text().title, "storage", "space", "clean", "compress", "consolidate"])
}

fn confirm(job: Job, usage: Usage, view: Entity<SettingsView>, window: &mut Window, cx: &mut App) {
    window.open_alert_dialog(cx, move |alert, _, _| {
        let view = view.clone();
        let text = job.text();
        alert
            .title(text.title)
            .description(format!("{}: {}", describe(usage), text.confirm))
            .show_cancel(true)
            .on_ok(move |_, _, cx| {
                run(job, view.clone(), cx);
                true
            })
    });
}

fn run(job: Job, view: Entity<SettingsView>, cx: &mut App) {
    let services = AppServices::global(cx);
    let sink = services.sink.clone();
    let Some(pool) = services.pool() else {
        return;
    };
    let cache = cx.global_mut::<StorageCache>();
    if cache.running.is_some() {
        return;
    }
    cache.running = Some(job);
    cache.progress = StorageProgress::default();
    cache.status = None;
    view.update(cx, |_, cx| cx.notify());

    let io = Io::global(cx);
    cx.spawn(async move |cx| {
        let result = io
            .spawn(async move {
                match job {
                    Job::Consolidate => storage::consolidate(&pool, &sink).await,
                    Job::CleanRaw => storage::clean_raw_audio(&pool, &sink).await,
                    Job::Compress => storage::compress_lossless(&pool, &sink).await,
                }
            })
            .await;
        let status = match result {
            Ok(Ok(outcome)) => outcome_text(job, &outcome),
            Ok(Err(e)) => (false, format!("{e:#}.")),
            Err(e) => (false, format!("The job stopped unexpectedly: {e}")),
        };
        let _ = cx.update(|cx| {
            let cache = cx.global_mut::<StorageCache>();
            cache.running = None;
            cache.status = Some(status);
            measure(view, cx);
        });
    })
    .detach();
}

fn outcome_text(job: Job, outcome: &Outcome) -> (bool, String) {
    let n = recordings(outcome.changed);
    let mut text = match job {
        Job::Consolidate => format!("Moved {n}."),
        Job::CleanRaw | Job::Compress => {
            format!("Freed {} from {n}.", format_bytes(outcome.freed_bytes))
        }
    };
    if let Some((title, reason)) = outcome.skipped.first() {
        text.push_str(&format!(
            " Left {} unchanged (\"{}\": {reason}).",
            outcome.skipped.len(),
            title.trim()
        ));
    }
    (outcome.skipped.is_empty(), text)
}

fn measure(view: Entity<SettingsView>, cx: &mut App) {
    let Some(pool) = AppServices::global(cx).pool() else {
        return;
    };
    cx.global_mut::<StorageCache>().measuring = true;
    let io = Io::global(cx);
    cx.spawn(async move |cx| {
        let result = io.spawn(async move { storage::report(&pool).await }).await;
        let _ = cx.update(|cx| {
            let cache = cx.global_mut::<StorageCache>();
            cache.measuring = false;
            match result {
                Ok(Ok(report)) => cache.report = Some(report),
                Ok(Err(e)) => cache.status = Some((false, format!("Couldn't measure disk usage: {e}"))),
                Err(e) => cache.status = Some((false, format!("Couldn't measure disk usage: {e}"))),
            }
            view.update(cx, |_, cx| cx.notify());
        });
    })
    .detach();
}

fn choose_folder(view: Entity<SettingsView>, cx: &mut App) {
    let rx = cx.prompt_for_paths(PathPromptOptions {
        files: false,
        directories: true,
        multiple: false,
        prompt: Some("Choose recordings folder".into()),
    });
    cx.spawn(async move |cx| {
        if let Ok(Ok(Some(paths))) = rx.await {
            if let Some(folder) = paths.into_iter().next() {
                let _ = cx.update(|cx| set_folder(folder, view, cx));
            }
        }
    })
    .detach();
}

fn set_folder(folder: PathBuf, view: Entity<SettingsView>, cx: &mut App) {
    let Some(pool) = AppServices::global(cx).pool() else {
        return;
    };
    let io = Io::global(cx);
    let chosen = folder.clone();
    cx.spawn(async move |cx| {
        let result = io
            .spawn(async move {
                parley_core::audio::recording_preferences::set_recordings_folder(&pool, chosen).await
            })
            .await;
        let _ = cx.update(|cx| {
            let status = match result {
                Ok(Ok(())) => {
                    cx.global_mut::<SettingsCache>().recording.save_folder = folder;
                    (true, "New recordings will be saved in the new folder.".to_string())
                }
                Ok(Err(e)) => (false, format!("Couldn't use that folder: {e:#}")),
                Err(e) => (false, format!("Couldn't use that folder: {e}")),
            };
            cx.global_mut::<StorageCache>().status = Some(status);
            measure(view, cx);
        });
    })
    .detach();
}

fn recordings(n: usize) -> String {
    if n == 1 { "1 recording".to_string() } else { format!("{n} recordings") }
}

fn describe(usage: Usage) -> String {
    format!("{}, {}", recordings(usage.count), format_bytes(usage.bytes))
}

/// Decimal units, as file managers show them.
fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "kB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 999.5 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 || value >= 99.95 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    // Named imports: see the note in `recovery.rs`'s tests.
    use super::{format_bytes, outcome_text, Job};
    use parley_core::storage::Outcome;

    #[test]
    fn sizes_are_readable() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1_500), "1.5 kB");
        assert_eq!(format_bytes(999_999), "1.0 MB");
        assert_eq!(format_bytes(345_600_000), "346 MB");
        assert_eq!(format_bytes(12_340_000_000), "12.3 GB");
    }

    #[test]
    fn skipped_recordings_are_reported_as_a_problem() {
        let outcome = Outcome {
            changed: 2,
            freed_bytes: 5_000_000,
            skipped: vec![("Standup".into(), "no FFmpeg".into())],
        };
        assert_eq!(
            outcome_text(Job::CleanRaw, &outcome),
            (
                false,
                "Freed 5.0 MB from 2 recordings. Left 1 unchanged (\"Standup\": no FFmpeg).".into()
            )
        );
    }
}
