//! Shared, loaded-once cache backing every settings page.
//!
//! `gpui-kit`'s `SettingField` getters/setters are plain synchronous
//! `Fn(&App) -> T` / `Fn(T, &mut App)` closures — there's nowhere to
//! `.await` a DB round trip in them. So settings are read from SQLite once
//! (on `SettingsView::new`, via `Io`) into this `Global`, and every field
//! reads/writes the cache directly (instant, no flicker) while a setter
//! also fires an async save through `Io` to persist it.
use std::collections::HashMap;

use gpui_kit::{App, BorrowAppContext, Entity, Global};
use serde::{Deserialize, Serialize};

use parley_core::audio::pw::PwDevice;
use parley_core::audio::recording_preferences::RecordingPreferences;
use parley_core::calendar::models::CalendarSourceRow;
use parley_core::calendar::repository::CalendarRepository;
use parley_core::database::repositories::setting::{
    SettingsRepository, KEY_BETA_FEATURES, KEY_DEFAULT_SUMMARY_TEMPLATE, KEY_NOTIFICATION_SETTINGS,
    KEY_THEME_PREFERENCE, KEY_UI_CONFIG,
};
use parley_core::mcp_config::McpServerInfo;
use parley_core::summary::CustomOpenAIConfig;
use parley_core::whisper_engine::ModelInfo;

use crate::app_state::AppServices;
use crate::runtime::Io;

use super::SettingsView;

/// Saved transcript config (`transcript_settings` table): which provider is
/// active, and — for `localWhisper` — which model.
#[derive(Clone, Default)]
pub struct TranscriptConfig {
    pub provider: String,
    pub model: String,
}

/// Saved summary/model config (`settings` table): the built-in-AI or remote
/// provider/model pair the summary engine uses, plus the Ollama endpoint.
#[derive(Clone, Default)]
pub struct SummaryConfig {
    pub provider: String,
    pub model: String,
    pub ollama_endpoint: String,
}

/// Notification settings, stored as one JSON blob in the `app_settings` row
/// under `KEY_NOTIFICATION_SETTINGS`. Field names are snake_case with no
/// `#[serde(rename_all)]`, matching rows written by the retired Tauri shell
/// (kept for compatibility with existing databases) and the subset
/// `parley-gpui/src/notifications.rs` parses out of the same row.
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationSettings {
    pub recording_notifications: bool,
    pub time_based_reminders: bool,
    pub meeting_reminders: bool,
    pub respect_do_not_disturb: bool,
    pub notification_sound: bool,
    pub system_permission_granted: bool,
    pub consent_given: bool,
    pub manual_dnd_mode: bool,
    pub notification_preferences: NotificationPreferences,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationPreferences {
    pub show_recording_started: bool,
    pub show_recording_stopped: bool,
    pub show_recording_paused: bool,
    pub show_recording_resumed: bool,
    pub show_transcription_complete: bool,
    pub show_meeting_reminders: bool,
    pub show_system_errors: bool,
    pub meeting_reminder_minutes: Vec<u64>,
}

impl Default for NotificationSettings {
    fn default() -> Self {
        Self {
            recording_notifications: true,
            time_based_reminders: true,
            meeting_reminders: true,
            respect_do_not_disturb: true,
            notification_sound: true,
            // Unused leftovers of the Tauri shell's permission prompt; true
            // so older builds reading this row don't silence notifications.
            system_permission_granted: true,
            consent_given: true,
            manual_dnd_mode: false,
            notification_preferences: NotificationPreferences::default(),
        }
    }
}

impl Default for NotificationPreferences {
    fn default() -> Self {
        Self {
            show_recording_started: false,
            show_recording_stopped: false,
            show_recording_paused: true,
            show_recording_resumed: true,
            show_transcription_complete: true,
            show_meeting_reminders: true,
            show_system_errors: true,
            meeting_reminder_minutes: vec![15, 5],
        }
    }
}

/// Feature toggles that don't belong to another settings struct — today just
/// "Live action items" (Settings → Recording). Stored under the historical
/// `KEY_BETA_FEATURES` key so existing choices carry over; the old
/// `import_and_retranscribe` field is ignored on read and dropped on the
/// next save (import was never actually gated on it).
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct FeatureToggles {
    pub live_action_items: bool,
}

impl Default for FeatureToggles {
    fn default() -> Self {
        Self {
            live_action_items: false,
        }
    }
}

#[derive(Clone, Default)]
pub struct SettingsCache {
    pub loaded: bool,
    pub recording: RecordingPreferences,
    pub transcript: TranscriptConfig,
    pub summary: SummaryConfig,
    pub whisper_models: Vec<ModelInfo>,
    pub mic_devices: Vec<PwDevice>,
    pub system_devices: Vec<PwDevice>,
    /// modelName -> percent complete, for a model currently downloading.
    pub download_progress: HashMap<String, u8>,
    pub download_error: Option<String>,

    /// provider id ("openai"/"claude"/"groq"/"openrouter"/"custom-openai")
    /// -> whether an API key is currently saved for it. Keys themselves are
    /// never cached in memory once saved — only presence, so the field can
    /// render "configured"/"not set" without holding the plaintext key.
    pub api_key_present: HashMap<String, bool>,
    /// As stored: `api_key` may be `parley_core::secrets::KEYRING_MARKER`,
    /// which saving leaves as it is.
    pub custom_openai: Option<CustomOpenAIConfig>,

    /// (id, name, description) tuples from `summary::templates::list_templates`.
    pub templates: Vec<(String, String, String)>,
    pub default_template_id: String,

    /// Raw `ui_config` JSON blob (`KEY_UI_CONFIG`) — kept as a `Value`
    /// rather than a typed struct because that key is documented as
    /// "shape owned by the frontend, opaque blob" and the React app stores
    /// additional fields here (e.g. `providerModelMap`) that a typed struct
    /// on this side would silently drop on save. Only the fields this app
    /// edits (`primaryLanguage`, `showConfidenceIndicator`, `isAutoSummary`)
    /// are read/written; everything else round-trips untouched.
    pub ui_config: serde_json::Value,

    pub features: FeatureToggles,
    pub notifications: NotificationSettings,

    pub calendar_sources: Vec<CalendarSourceRow>,
    pub calendar_busy: HashMap<String, bool>,
    /// Why the last "Add" didn't work, shown under the URL field.
    pub calendar_add_error: Option<String>,

    pub mcp_info: Option<McpServerInfo>,

    /// "light" | "dark" | "system".
    pub theme_pref: String,

    /// Live-fetched summary model lists, keyed by provider id
    /// ("openai"/"claude"/"groq"/"openrouter"/"ollama") — populated
    /// on-demand by `fetch_provider_models` (mirrors `ModelSettingsModal`'s
    /// per-provider `models`/`openaiModels`/... state).
    pub provider_models: HashMap<String, Vec<String>>,
    pub provider_models_loading: HashMap<String, bool>,
    pub provider_models_error: HashMap<String, String>,

    /// Ollama model manager (Settings → Summary, Ollama section): models
    /// currently installed on the configured endpoint, mirroring
    /// `OllamaModelsList`. `ollama_pull_progress` is modelName -> percent
    /// for a pull currently in progress.
    pub ollama_installed: Vec<parley_core::ollama::OllamaModel>,
    pub ollama_installed_loading: bool,
    pub ollama_pull_progress: HashMap<String, u8>,
    pub ollama_error: Option<String>,

    /// Built-in AI model manager (Settings → Summary, "Built-in AI"
    /// section): live status of the local llama.cpp models, mirroring
    /// `BuiltInModelManager`. `builtin_download_progress` is modelName ->
    /// percent for a download currently in progress.
    pub builtin_models: Vec<parley_core::summary::summary_engine::ModelInfo>,
    pub builtin_download_progress: HashMap<String, u8>,
}

impl Global for SettingsCache {}

impl SettingsCache {
    pub fn global(cx: &App) -> &SettingsCache {
        cx.global::<SettingsCache>()
    }

    fn set_custom_openai(&mut self, config: CustomOpenAIConfig) {
        if self.summary.provider == "custom-openai" {
            self.summary.model = config.model.clone();
        }
        self.api_key_present.insert(
            "custom-openai".to_string(),
            config.api_key.as_ref().map(|k| !k.is_empty()).unwrap_or(false),
        );
        self.custom_openai = Some(config);
    }

    pub fn ui_str(&self, key: &str) -> String {
        self.ui_config
            .get(key)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string()
    }

    pub fn ui_bool(&self, key: &str, default: bool) -> bool {
        self.ui_config
            .get(key)
            .and_then(|v| v.as_bool())
            .unwrap_or(default)
    }
}

const API_KEY_PROVIDERS: &[&str] = &["openai", "claude", "groq", "openrouter"];

/// Load every setting this view needs from SQLite/the whisper engine/the
/// PipeWire registry, then populate the `SettingsCache` global and redraw
/// `view`. Best-effort per field: a failure on one doesn't block the rest.
pub fn load(view: Entity<SettingsView>, cx: &mut App) {
    if !cx.has_global::<SettingsCache>() {
        cx.set_global(SettingsCache::default());
    }

    let services = AppServices::global(cx);
    let io = services.io.clone();
    let pool = services.pool();

    // Every core call below needs a live tokio reactor (sqlx is
    // `runtime-tokio`), which GPUI's own executor doesn't provide — so the
    // whole batch runs as one future on `Io`'s tokio runtime, and only the
    // finished result crosses back over to a GPUI task to update the cache.
    cx.spawn(async move |cx| {
        let loaded = io
            .spawn(async move {
                let recording =
                    parley_core::audio::recording_preferences::load_recording_preferences(
                        pool.clone(),
                    )
                    .await
                    .unwrap_or_default();

                let transcript = match &pool {
                    Some(pool) => match SettingsRepository::get_transcript_config(pool).await {
                        Ok(Some(cfg)) => TranscriptConfig {
                            provider: cfg.provider,
                            model: cfg.model,
                        },
                        _ => TranscriptConfig {
                            provider: "localWhisper".to_string(),
                            model: parley_core::config::DEFAULT_WHISPER_MODEL.to_string(),
                        },
                    },
                    None => TranscriptConfig {
                        provider: "localWhisper".to_string(),
                        model: parley_core::config::DEFAULT_WHISPER_MODEL.to_string(),
                    },
                };

                let summary = match &pool {
                    Some(pool) => match SettingsRepository::get_model_config(pool).await {
                        Ok(Some(cfg)) => SummaryConfig {
                            provider: cfg.provider,
                            model: cfg.model,
                            ollama_endpoint: cfg.ollama_endpoint.unwrap_or_default(),
                        },
                        _ => SummaryConfig::default(),
                    },
                    None => SummaryConfig::default(),
                };

                let whisper_models = parley_core::whisper_engine::whisper_get_available_models()
                    .await
                    .unwrap_or_default();

                let (mic_devices, system_devices) =
                    match parley_core::audio::list_audio_devices().await {
                        Ok(devices) => {
                            let mic = devices
                                .iter()
                                .filter(|d| {
                                    d.kind == parley_core::audio::pw::PwDeviceKind::Microphone
                                })
                                .cloned()
                                .collect();
                            let sys = devices
                                .into_iter()
                                .filter(|d| {
                                    d.kind == parley_core::audio::pw::PwDeviceKind::System
                                })
                                .collect();
                            (mic, sys)
                        }
                        Err(e) => {
                            log::warn!("settings: failed to enumerate audio devices: {}", e);
                            (Vec::new(), Vec::new())
                        }
                    };

                let mut api_key_present = HashMap::new();
                let mut custom_openai = None;
                let mut default_template_id = String::new();
                let mut ui_config = serde_json::Value::Object(Default::default());
                let mut features = FeatureToggles::default();
                let mut notifications = NotificationSettings::default();
                let mut calendar_sources = Vec::new();
                let mut theme_pref = "system".to_string();

                if let Some(pool) = &pool {
                    for provider in API_KEY_PROVIDERS {
                        let has_key = SettingsRepository::has_api_key(pool, provider)
                            .await
                            .unwrap_or(false);
                        api_key_present.insert(provider.to_string(), has_key);
                    }

                    custom_openai = SettingsRepository::get_stored_custom_openai_config(pool)
                        .await
                        .ok()
                        .flatten();
                    api_key_present.insert(
                        "custom-openai".to_string(),
                        custom_openai
                            .as_ref()
                            .and_then(|c| c.api_key.as_ref())
                            .map(|k| !k.is_empty())
                            .unwrap_or(false),
                    );

                    default_template_id = SettingsRepository::get_setting::<String>(
                        pool,
                        KEY_DEFAULT_SUMMARY_TEMPLATE,
                    )
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or_default();

                    if let Ok(Some(json)) =
                        SettingsRepository::get_setting_json(pool, KEY_UI_CONFIG).await
                    {
                        if let Ok(value) = serde_json::from_str(&json) {
                            ui_config = value;
                        }
                    }

                    features = SettingsRepository::get_setting::<FeatureToggles>(pool, KEY_BETA_FEATURES)
                        .await
                        .ok()
                        .flatten()
                        .unwrap_or_default();

                    notifications = SettingsRepository::get_setting::<NotificationSettings>(
                        pool,
                        KEY_NOTIFICATION_SETTINGS,
                    )
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or_default();

                    calendar_sources = CalendarRepository::list_sources(pool)
                        .await
                        .unwrap_or_default();

                    theme_pref =
                        SettingsRepository::get_setting::<String>(pool, KEY_THEME_PREFERENCE)
                            .await
                            .ok()
                            .flatten()
                            .unwrap_or_else(|| "system".to_string());
                }

                let templates = parley_core::summary::templates::list_templates();
                if default_template_id.is_empty() {
                    if let Some((id, _, _)) = templates.first() {
                        default_template_id = id.clone();
                    }
                }

                let mcp_info = parley_core::mcp_config::get_mcp_server_info().ok();

                (
                    recording,
                    transcript,
                    summary,
                    whisper_models,
                    mic_devices,
                    system_devices,
                    api_key_present,
                    custom_openai,
                    templates,
                    default_template_id,
                    ui_config,
                    features,
                    notifications,
                    calendar_sources,
                    mcp_info,
                    theme_pref,
                )
            })
            .await;

        let Ok((
            recording,
            transcript,
            summary,
            whisper_models,
            mic_devices,
            system_devices,
            api_key_present,
            custom_openai,
            templates,
            default_template_id,
            ui_config,
            features,
            notifications,
            calendar_sources,
            mcp_info,
            theme_pref,
        )) = loaded
        else {
            log::warn!("settings: load task panicked");
            return;
        };

        let _ = cx.update(|cx| {
            cx.update_global::<SettingsCache, _>(|cache, _| {
                cache.loaded = true;
                cache.recording = recording;
                cache.transcript = transcript;
                cache.summary = summary;
                cache.whisper_models = whisper_models;
                cache.mic_devices = mic_devices;
                cache.system_devices = system_devices;
                cache.api_key_present = api_key_present;
                cache.custom_openai = custom_openai;
                cache.templates = templates;
                cache.default_template_id = default_template_id;
                cache.ui_config = ui_config;
                cache.features = features;
                cache.notifications = notifications;
                cache.calendar_sources = calendar_sources;
                cache.mcp_info = mcp_info;
                cache.theme_pref = theme_pref;
            });
        });
        let _ = view.update(cx, |_, cx| cx.notify());
    })
    .detach();
}

/// Persist `preferences` (recording tab) to SQLite. Fire-and-forget.
pub fn save_recording(
    cx: &mut App,
    change: impl FnOnce(&mut RecordingPreferences) + Send + 'static,
) {
    let Some(pool) = AppServices::global(cx).pool() else {
        log::warn!("settings: no DB pool yet, recording preferences not saved");
        return;
    };
    Io::global(cx).spawn(async move {
        if let Err(e) =
            parley_core::audio::recording_preferences::update_recording_preferences(&pool, change)
                .await
        {
            log::warn!("settings: failed to save recording preferences: {}", e);
        }
    });
}

/// Persist the transcript (Whisper) config to SQLite.
pub fn save_transcript(cx: &mut App, provider: String, model: String) {
    let Some(pool) = AppServices::global(cx).pool() else {
        log::warn!("settings: no DB pool yet, transcript config not saved");
        return;
    };
    save_latest(cx, "transcript", async move {
        if let Err(e) = SettingsRepository::save_transcript_config(&pool, &provider, &model).await
        {
            log::warn!("settings: failed to save transcript config: {}", e);
        }
    });
}

/// Persist the summary/model config to SQLite.
pub fn save_summary(
    cx: &mut App,
    provider: String,
    model: String,
    whisper_model: String,
    ollama_endpoint: Option<String>,
) {
    let Some(pool) = AppServices::global(cx).pool() else {
        log::warn!("settings: no DB pool yet, model config not saved");
        return;
    };
    save_latest(cx, "summary", async move {
        if let Err(e) = SettingsRepository::save_model_config(
            &pool,
            &provider,
            &model,
            &whisper_model,
            ollama_endpoint.as_deref(),
        )
        .await
        {
            log::warn!("settings: failed to save model config: {}", e);
        }
    });
}

/// Key fields save on every keystroke, and a save goes through the system
/// keyring: wait for a pause in typing, and drop saves that a newer one has
/// overtaken so they can't land out of order.
const KEY_SAVE_DELAY: std::time::Duration = std::time::Duration::from_millis(400);

static KEY_SAVES: std::sync::Mutex<Option<HashMap<String, u64>>> = std::sync::Mutex::new(None);
static KEY_SAVE_ORDER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Run `save` once `field` has been left alone for [`KEY_SAVE_DELAY`].
fn save_key_debounced<F>(cx: &App, field: String, save: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    save_ordered(cx, field, Some(KEY_SAVE_DELAY), save);
}

/// Run `save` straight away, unless a newer save of `field` overtakes it, so
/// the value left in the database is always the last one chosen.
fn save_latest<F>(cx: &App, field: &str, save: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    save_ordered(cx, format!("setting:{field}"), None, save);
}

fn save_ordered<F>(cx: &App, field: String, delay: Option<std::time::Duration>, save: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let latest = |field: &str| {
        KEY_SAVES.lock().unwrap().as_ref().and_then(|m| m.get(field).copied())
    };
    let ticket = latest(&field).unwrap_or(0) + 1;
    KEY_SAVES
        .lock()
        .unwrap()
        .get_or_insert_default()
        .insert(field.clone(), ticket);
    Io::global(cx).spawn(async move {
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        let _order = KEY_SAVE_ORDER.lock().await;
        if latest(&field) == Some(ticket) {
            save.await;
        }
    });
}

/// Save (or overwrite) the API key for `provider`, updating the in-memory
/// "configured" flag immediately and persisting through
/// `SettingsRepository::save_api_key`.
pub fn save_api_key(cx: &mut App, view: &Entity<SettingsView>, provider: String, api_key: String) {
    cx.global_mut::<SettingsCache>()
        .api_key_present
        .insert(provider.clone(), !api_key.is_empty());
    let _ = view.update(cx, |_, cx| cx.notify());

    let Some(pool) = AppServices::global(cx).pool() else {
        log::warn!("settings: no DB pool yet, API key not saved");
        return;
    };
    save_key_debounced(cx, provider.clone(), async move {
        if api_key.is_empty() {
            if let Err(e) = SettingsRepository::delete_api_key(&pool, &provider).await {
                log::warn!("settings: failed to clear API key for {}: {}", provider, e);
            }
        } else if let Err(e) = SettingsRepository::save_api_key(&pool, &provider, &api_key).await {
            log::warn!("settings: failed to save API key for {}: {}", provider, e);
        }
    });
}

/// Save the custom OpenAI-compatible endpoint config (`api_save_custom_openai_config`'s
/// core logic).
pub fn save_custom_openai(cx: &mut App, view: &Entity<SettingsView>, config: CustomOpenAIConfig) {
    cx.global_mut::<SettingsCache>().set_custom_openai(config.clone());
    let _ = view.update(cx, |_, cx| cx.notify());

    let Some(pool) = AppServices::global(cx).pool() else {
        log::warn!("settings: no DB pool yet, custom OpenAI config not saved");
        return;
    };
    save_key_debounced(cx, "custom-openai".to_string(), async move {
        if let Err(e) = SettingsRepository::save_custom_openai_config(&pool, &config).await {
            log::warn!("settings: failed to save custom OpenAI config: {}", e);
        }
    });
}

/// Save the default summary template id (`KEY_DEFAULT_SUMMARY_TEMPLATE`).
pub fn save_default_template(cx: &mut App, view: &Entity<SettingsView>, template_id: String) {
    cx.global_mut::<SettingsCache>().default_template_id = template_id.clone();
    let _ = view.update(cx, |_, cx| cx.notify());

    let Some(pool) = AppServices::global(cx).pool() else {
        log::warn!("settings: no DB pool yet, default template not saved");
        return;
    };
    save_latest(cx, "default-template", async move {
        if let Err(e) =
            SettingsRepository::set_setting(&pool, KEY_DEFAULT_SUMMARY_TEMPLATE, &template_id)
                .await
        {
            log::warn!("settings: failed to save default template: {}", e);
        }
    });
}

/// Merge `key: value` into the cached `ui_config` blob and persist the
/// whole blob (a full replace) — every other field already in the blob
/// (e.g. `providerModelMap`, written by the retired React frontend) is
/// preserved since we mutate the cached `Value`
/// in place rather than constructing a fresh one.
pub fn save_ui_field(
    cx: &mut App,
    view: &Entity<SettingsView>,
    key: &'static str,
    value: serde_json::Value,
) {
    let updated = {
        let cache = cx.global_mut::<SettingsCache>();
        if !cache.ui_config.is_object() {
            cache.ui_config = serde_json::Value::Object(Default::default());
        }
        if let Some(obj) = cache.ui_config.as_object_mut() {
            obj.insert(key.to_string(), value);
        }
        cache.ui_config.clone()
    };
    let _ = view.update(cx, |_, cx| cx.notify());

    let Some(pool) = AppServices::global(cx).pool() else {
        log::warn!("settings: no DB pool yet, UI config not saved");
        return;
    };
    save_latest(cx, "ui-config", async move {
        if let Err(e) = SettingsRepository::set_setting(&pool, KEY_UI_CONFIG, &updated).await {
            log::warn!("settings: failed to save UI config: {}", e);
        }
    });
}

/// Save feature toggles (`KEY_BETA_FEATURES`).
pub fn save_features(cx: &mut App, view: &Entity<SettingsView>, features: FeatureToggles) {
    cx.global_mut::<SettingsCache>().features = features.clone();
    let _ = view.update(cx, |_, cx| cx.notify());

    let Some(pool) = AppServices::global(cx).pool() else {
        log::warn!("settings: no DB pool yet, feature toggles not saved");
        return;
    };
    save_latest(cx, "features", async move {
        if let Err(e) = SettingsRepository::set_setting(&pool, KEY_BETA_FEATURES, &features).await
        {
            log::warn!("settings: failed to save feature toggles: {}", e);
        }
    });
}

/// Save notification settings (`KEY_NOTIFICATION_SETTINGS`) — the same row
/// `parley-gpui/src/notifications.rs` reads back for tray/DBus
/// notifications.
pub fn save_notifications(cx: &mut App, view: &Entity<SettingsView>, settings: NotificationSettings) {
    cx.global_mut::<SettingsCache>().notifications = settings.clone();
    let _ = view.update(cx, |_, cx| cx.notify());

    let Some(pool) = AppServices::global(cx).pool() else {
        log::warn!("settings: no DB pool yet, notification settings not saved");
        return;
    };
    save_latest(cx, "notifications", async move {
        if let Err(e) =
            SettingsRepository::set_setting(&pool, KEY_NOTIFICATION_SETTINGS, &settings).await
        {
            log::warn!("settings: failed to save notification settings: {}", e);
        }
    });
}

/// Save the theme preference (`KEY_THEME_PREFERENCE`).
pub fn save_theme_pref(cx: &mut App, mode: String) {
    cx.global_mut::<SettingsCache>().theme_pref = mode.clone();

    let Some(pool) = AppServices::global(cx).pool() else {
        log::warn!("settings: no DB pool yet, theme preference not saved");
        return;
    };
    save_latest(cx, "theme", async move {
        if let Err(e) = SettingsRepository::set_setting(&pool, KEY_THEME_PREFERENCE, &mode).await {
            log::warn!("settings: failed to save theme preference: {}", e);
        }
    });
}

/// Add a calendar ICS source, refresh it immediately, then reload the
/// cache's `calendar_sources` list, so a new source shows its events (or
/// its fetch error) straight away.
pub fn calendar_add(cx: &mut App, view: Entity<SettingsView>, url: String, label: Option<String>) {
    cx.global_mut::<SettingsCache>().calendar_add_error = None;
    let Some(pool) = AppServices::global(cx).pool() else {
        log::warn!("settings: no DB pool yet, calendar source not added");
        return;
    };
    let io = Io::global(cx).clone();
    cx.spawn(async move |cx| {
        let result = io
            .spawn(async move {
                let normalized = parley_core::calendar::normalize_calendar_url(&url)?;
                let source = CalendarRepository::add_source(
                    &pool,
                    &normalized,
                    label.as_deref().filter(|s| !s.trim().is_empty()),
                )
                .await
                .map_err(|e| e.to_string())?;
                let _ = parley_core::calendar::refresh_source(&pool, &source.id).await;
                CalendarRepository::list_sources(&pool)
                    .await
                    .map_err(|e| e.to_string())
            })
            .await;

        if let Ok(Ok(sources)) = result {
            let _ = cx.update(|cx| {
                cx.update_global::<SettingsCache, _>(|cache, _| {
                    cache.calendar_sources = sources;
                });
            });
            let _ = view.update(cx, |_, cx| cx.notify());
        } else {
            let message = match result {
                Ok(Err(e)) => e,
                Err(e) => e.to_string(),
                Ok(Ok(_)) => return,
            };
            log::warn!("settings: failed to add calendar source: {}", message);
            let _ = cx.update(|cx| {
                cx.global_mut::<SettingsCache>().calendar_add_error =
                    Some(format!("Couldn't add the calendar: {message}"));
            });
            let _ = view.update(cx, |_, cx| cx.notify());
        }
    })
    .detach();
}

/// Remove a calendar source, then reload the list.
pub fn calendar_remove(cx: &mut App, view: Entity<SettingsView>, source_id: String) {
    let Some(pool) = AppServices::global(cx).pool() else {
        return;
    };
    let io = Io::global(cx).clone();
    cx.spawn(async move |cx| {
        let sources = io
            .spawn(async move {
                let _ = CalendarRepository::remove_source(&pool, &source_id).await;
                CalendarRepository::list_sources(&pool).await
            })
            .await;

        if let Ok(Ok(sources)) = sources {
            let _ = cx.update(|cx| {
                cx.update_global::<SettingsCache, _>(|cache, _| {
                    cache.calendar_sources = sources;
                });
            });
            let _ = view.update(cx, |_, cx| cx.notify());
        }
    })
    .detach();
}

/// Refresh one calendar source's events, then reload the list (which picks
/// up the new `last_fetched_at`/`last_error`).
pub fn calendar_refresh(cx: &mut App, view: Entity<SettingsView>, source_id: String) {
    let Some(pool) = AppServices::global(cx).pool() else {
        return;
    };
    cx.global_mut::<SettingsCache>()
        .calendar_busy
        .insert(source_id.clone(), true);
    let _ = view.update(cx, |_, cx| cx.notify());

    let io = Io::global(cx).clone();
    cx.spawn(async move |cx| {
        let source_id_for_pool = source_id.clone();
        let sources = io
            .spawn(async move {
                let _ =
                    parley_core::calendar::refresh_source(&pool, &source_id_for_pool).await;
                CalendarRepository::list_sources(&pool).await
            })
            .await;

        let _ = cx.update(|cx| {
            cx.update_global::<SettingsCache, _>(|cache, _| {
                if let Ok(Ok(sources)) = sources {
                    cache.calendar_sources = sources;
                }
                cache.calendar_busy.insert(source_id.clone(), false);
            });
        });
        let _ = view.update(cx, |_, cx| cx.notify());
    })
    .detach();
}

/// Fetch the live model list for `provider` (Settings → Summary's model
/// picker) and cache it in `provider_models`. Mirrors
/// `ModelSettingsModal`'s `fetchOllamaModels`/`loadOpenAIModels`/etc: keys
/// (openai/claude/groq) are read from SQLite server-side rather than kept in
/// the in-memory cache, since `SettingsCache` deliberately never holds
/// plaintext API keys once saved (see its doc comment).
pub fn fetch_provider_models(cx: &mut App, view: Entity<SettingsView>, provider: String) {
    {
        let cache = cx.global_mut::<SettingsCache>();
        cache.provider_models_loading.insert(provider.clone(), true);
        cache.provider_models_error.remove(&provider);
    }
    let _ = view.update(cx, |_, cx| cx.notify());

    let services = AppServices::global(cx);
    let io = services.io.clone();
    let pool = services.pool();
    let ollama_endpoint = SettingsCache::global(cx).summary.ollama_endpoint.clone();

    let provider_for_task = provider.clone();
    cx.spawn(async move |cx| {
        let result: Result<Vec<String>, String> = io
            .spawn(async move {
                match provider_for_task.as_str() {
                    "ollama" => {
                        let endpoint = if ollama_endpoint.is_empty() { None } else { Some(ollama_endpoint) };
                        parley_core::ollama::get_ollama_models(endpoint)
                            .await
                            .map(|models| models.into_iter().map(|m| m.name).collect())
                    }
                    "openrouter" => parley_core::openrouter::get_openrouter_models()
                        .await
                        .map(|models| models.into_iter().map(|m| m.id).collect()),
                    "openai" | "claude" | "groq" => {
                        let key = match &pool {
                            Some(pool) => SettingsRepository::get_api_key(pool, &provider_for_task)
                                .await
                                .ok()
                                .flatten(),
                            None => None,
                        };
                        match provider_for_task.as_str() {
                            "openai" => parley_core::openai::openai::get_openai_models(key)
                                .await
                                .map(|models| models.into_iter().map(|m| m.id).collect()),
                            "claude" => parley_core::anthropic::anthropic::get_anthropic_models(key)
                                .await
                                .map(|models| models.into_iter().map(|m| m.id).collect()),
                            "groq" => parley_core::groq::groq::get_groq_models(key)
                                .await
                                .map(|models| models.into_iter().map(|m| m.id).collect()),
                            _ => unreachable!(),
                        }
                    }
                    _ => Ok(Vec::new()),
                }
            })
            .await
            .unwrap_or_else(|_| Err("model list fetch task panicked".to_string()));

        let _ = cx.update(|cx| {
            cx.update_global::<SettingsCache, _>(|cache, _| {
                cache.provider_models_loading.insert(provider.clone(), false);
                match result {
                    Ok(models) => {
                        cache.provider_models.insert(provider.clone(), models);
                        cache.provider_models_error.remove(&provider);
                    }
                    Err(e) => {
                        log::warn!("settings: failed to fetch {} models: {}", provider, e);
                        cache.provider_models_error.insert(provider, e);
                    }
                }
            });
        });
        let _ = view.update(cx, |_, cx| cx.notify());
    })
    .detach();
}

/// Refresh the Ollama-installed model list (Settings → Summary, Ollama
/// model manager) against the configured endpoint. Mirrors
/// `fetchOllamaModels`.
pub fn refresh_ollama_models(view: Entity<SettingsView>, cx: &mut App) {
    cx.global_mut::<SettingsCache>().ollama_installed_loading = true;
    let _ = view.update(cx, |_, cx| cx.notify());

    let services = AppServices::global(cx);
    let io = services.io.clone();
    let ollama_endpoint = SettingsCache::global(cx).summary.ollama_endpoint.clone();

    cx.spawn(async move |cx| {
        let endpoint = if ollama_endpoint.is_empty() { None } else { Some(ollama_endpoint) };
        let result = io.spawn(parley_core::ollama::get_ollama_models(endpoint)).await;

        let _ = cx.update(|cx| {
            cx.update_global::<SettingsCache, _>(|cache, _| {
                cache.ollama_installed_loading = false;
                match result {
                    Ok(Ok(models)) => {
                        cache.ollama_installed = models;
                        cache.ollama_error = None;
                    }
                    Ok(Err(e)) => {
                        cache.ollama_installed = Vec::new();
                        cache.ollama_error = Some(e);
                    }
                    Err(_) => {
                        cache.ollama_error = Some("model list refresh task panicked".to_string());
                    }
                }
            });
        });
        let _ = view.update(cx, |_, cx| cx.notify());
    })
    .detach();
}

/// Pull an Ollama model by name (Settings → Summary, Ollama model manager's
/// "Download" button). Progress arrives via the `ollama-model-download-*`
/// core events, mirrored into `ollama_pull_progress` by `SettingsView`.
pub fn pull_ollama_model(cx: &mut App, view: &Entity<SettingsView>, model_name: String) {
    let services = AppServices::global(cx);
    let sink = services.sink.clone();
    let io = services.io.clone();
    let ollama_endpoint = SettingsCache::global(cx).summary.ollama_endpoint.clone();

    {
        let cache = cx.global_mut::<SettingsCache>();
        cache.ollama_pull_progress.insert(model_name.clone(), 0);
        cache.ollama_error = None;
    }
    let _ = view.update(cx, |_, cx| cx.notify());

    io.spawn(async move {
        let endpoint = if ollama_endpoint.is_empty() { None } else { Some(ollama_endpoint) };
        if let Err(e) = parley_core::ollama::pull_ollama_model_with_progress(sink, model_name.clone(), endpoint)
            .await
        {
            log::warn!("settings: failed to pull Ollama model '{}': {}", model_name, e);
        }
    });
}

/// Delete an installed Ollama model, then refresh the installed list.
pub fn delete_ollama_model(cx: &mut App, view: Entity<SettingsView>, model_name: String) {
    let services = AppServices::global(cx);
    let io = services.io.clone();
    let ollama_endpoint = SettingsCache::global(cx).summary.ollama_endpoint.clone();

    cx.spawn(async move |cx| {
        let endpoint = if ollama_endpoint.is_empty() { None } else { Some(ollama_endpoint) };
        let result = io
            .spawn(parley_core::ollama::delete_ollama_model(model_name.clone(), endpoint))
            .await;

        if let Ok(Err(e)) = &result {
            log::warn!("settings: failed to delete Ollama model '{}': {}", model_name, e);
        }
        let _ = cx.update(|cx| {
            refresh_ollama_models(view.clone(), cx);
        });
    })
    .detach();
}

/// List the built-in AI models with live status (Settings → Summary,
/// "Built-in AI" section). Mirrors `BuiltInModelManager.fetchModels`.
pub fn refresh_builtin_models(view: Entity<SettingsView>, cx: &mut App) {
    let services = AppServices::global(cx);
    let io = services.io.clone();
    let manager_slot = services.builtin_manager_slot();

    cx.spawn(async move |cx| {
        let result = io
            .spawn(async move {
                let manager = parley_core::summary::summary_engine::service::ensure_manager(&manager_slot)
                    .await?;
                Ok::<_, String>(manager.list_models().await)
            })
            .await;

        if let Ok(Ok(models)) = result {
            let _ = cx.update(|cx| {
                cx.update_global::<SettingsCache, _>(|cache, _| {
                    cache.builtin_models = models;
                });
            });
            let _ = view.update(cx, |_, cx| cx.notify());
        } else if let Ok(Err(e)) = result {
            log::warn!("settings: failed to list built-in AI models: {}", e);
        }
    })
    .detach();
}

/// Download a built-in AI model. Progress arrives via
/// `builtin-ai-download-progress`, mirrored by `SettingsView`, which also
/// calls `refresh_builtin_models` once the download settles.
pub fn download_builtin_model(cx: &mut App, view: &Entity<SettingsView>, model_name: String) {
    let services = AppServices::global(cx);
    let sink = services.sink.clone();
    let io = services.io.clone();
    let manager_slot = services.builtin_manager_slot();

    cx.global_mut::<SettingsCache>()
        .builtin_download_progress
        .insert(model_name.clone(), 0);
    let _ = view.update(cx, |_, cx| cx.notify());

    io.spawn(async move {
        match parley_core::summary::summary_engine::service::ensure_manager(&manager_slot).await {
            Ok(manager) => {
                if let Err(e) = parley_core::summary::summary_engine::service::download_builtin_ai_model(
                    manager,
                    model_name.clone(),
                    sink,
                )
                .await
                {
                    log::warn!("settings: failed to download built-in AI model '{}': {}", model_name, e);
                }
            }
            Err(e) => log::warn!("settings: built-in AI model manager unavailable: {}", e),
        }
    });
}

/// Cancel an in-progress built-in AI model download.
pub fn cancel_builtin_download(cx: &mut App, view: Entity<SettingsView>, model_name: String) {
    let services = AppServices::global(cx);
    let io = services.io.clone();
    let manager_slot = services.builtin_manager_slot();

    cx.global_mut::<SettingsCache>()
        .builtin_download_progress
        .remove(&model_name);
    let _ = view.update(cx, |_, cx| cx.notify());

    io.spawn(async move {
        if let Ok(manager) = parley_core::summary::summary_engine::service::ensure_manager(&manager_slot).await {
            if let Err(e) = manager.cancel_download(&model_name).await {
                log::warn!("settings: failed to cancel built-in AI download '{}': {}", model_name, e);
            }
        }
    });
}

/// Delete a downloaded (or corrupted) built-in AI model, then refresh the
/// list.
pub fn delete_builtin_model(view: Entity<SettingsView>, cx: &mut App, model_name: String) {
    let services = AppServices::global(cx);
    let io = services.io.clone();
    let manager_slot = services.builtin_manager_slot();

    cx.spawn(async move |cx| {
        let result = io
            .spawn(async move {
                let manager = parley_core::summary::summary_engine::service::ensure_manager(&manager_slot)
                    .await?;
                manager.delete_model(&model_name).await.map_err(|e| e.to_string())
            })
            .await;

        if let Ok(Err(e)) = result {
            log::warn!("settings: failed to delete built-in AI model: {}", e);
        }
        let _ = cx.update(|cx| {
            refresh_builtin_models(view.clone(), cx);
        });
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn custom_config(model: &str) -> CustomOpenAIConfig {
        CustomOpenAIConfig {
            endpoint: "http://localhost:8000/v1".into(),
            api_key: None,
            model: model.into(),
            max_tokens: None,
            temperature: None,
            top_p: None,
        }
    }

    #[test]
    fn editing_custom_model_updates_the_active_cache_without_reloading() {
        let mut cache = SettingsCache {
            summary: SummaryConfig {
                provider: "custom-openai".into(),
                model: "old-model".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        for model in ["custom-model", "replacement-model", ""] {
            cache.set_custom_openai(custom_config(model));
            assert_eq!(cache.summary.model, model);
            assert_eq!(cache.custom_openai.as_ref().unwrap().model, model);
        }
    }

    #[test]
    fn editing_inactive_custom_config_does_not_change_the_active_cache() {
        let mut cache = SettingsCache {
            summary: SummaryConfig {
                provider: "openai".into(),
                model: "gpt-4o".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut config = custom_config("custom-model");
        config.api_key = Some("test-key".into());
        cache.set_custom_openai(config);
        assert_eq!(cache.summary.provider, "openai");
        assert_eq!(cache.summary.model, "gpt-4o");
        assert_eq!(cache.custom_openai.as_ref().unwrap().model, "custom-model");
        assert_eq!(cache.api_key_present.get("custom-openai"), Some(&true));

        cache.set_custom_openai(custom_config("custom-model"));
        assert_eq!(cache.api_key_present.get("custom-openai"), Some(&false));
    }

    #[test]
    fn ui_str_reads_a_present_string_field() {
        let cache = SettingsCache {
            ui_config: serde_json::json!({"primaryLanguage": "fr"}),
            ..Default::default()
        };
        assert_eq!(cache.ui_str("primaryLanguage"), "fr");
    }

    #[test]
    fn ui_str_defaults_to_empty_when_missing() {
        let cache = SettingsCache::default();
        assert_eq!(cache.ui_str("primaryLanguage"), "");
    }

    #[test]
    fn ui_bool_reads_a_present_bool_field() {
        let cache = SettingsCache {
            ui_config: serde_json::json!({"isAutoSummary": true}),
            ..Default::default()
        };
        assert!(cache.ui_bool("isAutoSummary", false));
    }

    #[test]
    fn ui_bool_falls_back_to_the_given_default_when_missing() {
        let cache = SettingsCache::default();
        assert!(!cache.ui_bool("isAutoSummary", false));
        assert!(cache.ui_bool("isAutoSummary", true));
    }

    #[test]
    fn ui_config_fields_other_than_the_one_written_are_preserved() {
        // Regression guard for `save_ui_field`'s "merge into cached Value,
        // full-replace on save" approach: React's `providerModelMap` (or
        // any other field it stores in the same blob) must round-trip
        // untouched when this app only edits its own fields.
        let mut cache = SettingsCache {
            ui_config: serde_json::json!({"providerModelMap": {"openai": "gpt-4o"}}),
            ..Default::default()
        };
        if let Some(obj) = cache.ui_config.as_object_mut() {
            obj.insert("primaryLanguage".to_string(), serde_json::Value::String("en".to_string()));
        }
        assert_eq!(cache.ui_str("primaryLanguage"), "en");
        assert_eq!(
            cache.ui_config.get("providerModelMap").and_then(|v| v.get("openai")),
            Some(&serde_json::Value::String("gpt-4o".to_string()))
        );
    }

    #[test]
    fn notification_settings_defaults_are_stable() {
        // Pins the defaults (originally the Tauri shell's, kept so existing
        // `app_settings` rows behave the same) and keeps them in step with
        // `notifications.rs`'s `PreferencesMini::default()`.
        let defaults = NotificationSettings::default();
        assert!(defaults.recording_notifications);
        assert!(defaults.time_based_reminders);
        assert!(defaults.meeting_reminders);
        assert!(defaults.respect_do_not_disturb);
        assert!(defaults.notification_sound);
        assert!(defaults.system_permission_granted);
        assert!(defaults.consent_given);
        assert!(!defaults.manual_dnd_mode);
        assert!(!defaults.notification_preferences.show_recording_started);
        assert!(!defaults.notification_preferences.show_recording_stopped);
        assert!(defaults.notification_preferences.show_recording_paused);
        assert!(defaults.notification_preferences.show_recording_resumed);
        assert!(defaults.notification_preferences.show_transcription_complete);
        assert!(defaults.notification_preferences.show_meeting_reminders);
        assert!(defaults.notification_preferences.show_system_errors);
        assert_eq!(defaults.notification_preferences.meeting_reminder_minutes, vec![15, 5]);
    }

    #[test]
    fn feature_toggles_default_to_off() {
        let defaults = FeatureToggles::default();
        assert!(!defaults.live_action_items);
    }

    #[test]
    fn notification_settings_round_trips_through_json() {
        let settings = NotificationSettings::default();
        let json = serde_json::to_string(&settings).expect("serialize");
        let back: NotificationSettings = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back.recording_notifications, settings.recording_notifications);
        assert_eq!(
            back.notification_preferences.meeting_reminder_minutes,
            settings.notification_preferences.meeting_reminder_minutes
        );
    }
}
