//! "Recording" settings page: default devices, auto-save,
//! meeting auto-detection.
//! Reads/writes `recording_preferences` (`parley-core/src/audio/recording_preferences.rs`).

use gpui_kit::component::{
    setting::{SettingField, SettingGroup, SettingItem, SettingPage},
    IconName,
};
use gpui_kit::*;

use parley_core::audio::recording_preferences::MeetingAutoDetect;

use super::state::SettingsCache;
use super::SettingsView;

pub fn page(view: &Entity<SettingsView>, cx: &mut Context<SettingsView>) -> SettingPage {
    let view = view.clone();

    SettingPage::new("Recording")
        .icon(IconName::Mic)
        .default_open(true)
        .group(
            SettingGroup::new().title("Devices").items(vec![
                SettingItem::new(
                    "Default microphone",
                    SettingField::dropdown(
                        device_options(cx, true),
                        |cx: &App| {
                            SharedString::from(
                                SettingsCache::global(cx)
                                    .recording
                                    .preferred_mic_device
                                    .clone()
                                    .unwrap_or_else(|| "default".to_string()),
                            )
                        },
                        {
                            let view = view.clone();
                            move |val: SharedString, cx: &mut App| {
                                set_recording(cx, &view, move |prefs| {
                                    prefs.preferred_mic_device =
                                        (val != "default").then(|| val.to_string());
                                });
                            }
                        },
                    ),
                )
                .description("Microphone used when starting a recording with default devices."),
                SettingItem::new(
                    "Default system audio",
                    SettingField::dropdown(
                        device_options(cx, false),
                        |cx: &App| {
                            SharedString::from(
                                SettingsCache::global(cx)
                                    .recording
                                    .preferred_system_device
                                    .clone()
                                    .unwrap_or_else(|| "default".to_string()),
                            )
                        },
                        {
                            let view = view.clone();
                            move |val: SharedString, cx: &mut App| {
                                set_recording(cx, &view, move |prefs| {
                                    prefs.preferred_system_device =
                                        (val != "default").then(|| val.to_string());
                                });
                            }
                        },
                    ),
                )
                .description("System audio source used when starting a recording with default devices."),
            ]),
        )
        .group(SettingGroup::new().title("General").items(vec![
            SettingItem::new(
                "Auto-save recordings",
                SettingField::switch(
                    |cx: &App| SettingsCache::global(cx).recording.auto_save,
                    {
                        let view = view.clone();
                        move |val: bool, cx: &mut App| {
                            set_recording(cx, &view, move |prefs| prefs.auto_save = val);
                        }
                    },
                )
                .default_value(true),
            )
            .description("Automatically save the audio recording alongside its transcript."),
            SettingItem::new(
                "Live action items",
                SettingField::switch(
                    |cx: &App| SettingsCache::global(cx).features.live_action_items,
                    {
                        let view = view.clone();
                        move |val: bool, cx: &mut App| {
                            let mut features = SettingsCache::global(cx).features.clone();
                            features.live_action_items = val;
                            super::state::save_features(cx, &view, features);
                        }
                    },
                ),
            )
            .description("Pick out action items from the transcript while the meeting is still being recorded.")
            .keywords(["action items", "live"]),
        ]))
        .group(SettingGroup::new().title("Meeting detection").items(vec![
            SettingItem::new(
                "When a call starts",
                SettingField::dropdown(
                    vec![
                        (SharedString::from("off"), SharedString::from("Do nothing")),
                        (SharedString::from("notify"), SharedString::from("Notify me")),
                        (SharedString::from("auto_record"), SharedString::from("Record automatically")),
                    ],
                    |cx: &App| {
                        SharedString::from(
                            SettingsCache::global(cx).recording.meeting_autodetect.as_str(),
                        )
                    },
                    {
                        let view = view.clone();
                        move |val: SharedString, cx: &mut App| {
                            let Some(mode) = MeetingAutoDetect::parse(val.as_ref()) else {
                                return;
                            };
                            set_recording(cx, &view, move |prefs| prefs.meeting_autodetect = mode);
                            crate::meeting_detect::apply_mode(cx, mode);
                        }
                    },
                ),
            )
            .description(
                "Watch for Teams, Zoom, Slack, Discord, Webex, Jitsi or a browser call using your microphone, and offer to record it — or record it straight away. Auto-recording uses the title of the calendar event in progress.",
            )
            .keywords(["auto-detect", "detect", "teams", "zoom", "call", "auto record"]),
            SettingItem::new(
                "Stop recording when the call ends",
                SettingField::switch(
                    |cx: &App| SettingsCache::global(cx).recording.stop_when_call_ends,
                    {
                        let view = view.clone();
                        move |val: bool, cx: &mut App| {
                            set_recording(cx, &view, move |prefs| prefs.stop_when_call_ends = val);
                        }
                    },
                ),
            )
            .description("Stop a recording made during a detected call once that call's microphone stream closes."),
        ]))
}

fn device_options(cx: &App, mic: bool) -> Vec<(SharedString, SharedString)> {
    let cache = SettingsCache::global(cx);
    let devices = if mic {
        &cache.mic_devices
    } else {
        &cache.system_devices
    };
    let mut options = vec![(SharedString::from("default"), SharedString::from("System default"))];
    options.extend(
        devices
            .iter()
            .map(|d| (SharedString::from(d.id.clone()), SharedString::from(d.label.clone()))),
    );
    options
}

/// Apply `change` to the cached `RecordingPreferences` and to the stored ones,
/// and redraw. The stored copy is changed in place rather than overwritten with
/// the cache, which may predate a change made on another page.
fn set_recording(
    cx: &mut App,
    view: &Entity<SettingsView>,
    change: impl Fn(&mut parley_core::audio::recording_preferences::RecordingPreferences)
        + Send
        + 'static,
) {
    change(&mut cx.global_mut::<SettingsCache>().recording);
    super::state::save_recording(cx, change);
    let _ = view.update(cx, |_, cx| cx.notify());
}
