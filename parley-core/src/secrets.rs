//! API keys in the desktop keyring (the freedesktop Secret Service: KWallet,
//! GNOME Keyring, KeePassXC).
//!
//! The database column that used to hold the key itself holds
//! [`KEYRING_MARKER`] instead, so "is a key saved?" is answered from SQLite
//! without touching the keyring, which could pop up an unlock prompt. On a
//! desktop with no Secret Service the key stays in the column in plain text,
//! as before; the data directory is private to the user either way (see
//! [`crate::paths::restrict_to_owner`]).
//!
//! `SettingsRepository` is the only caller that should read or write keys;
//! this module is the storage underneath it plus the one-time migration.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use sqlx::SqlitePool;
use tokio::sync::Mutex;

/// Stored in a key column when the real value is in the keyring.
pub const KEYRING_MARKER: &str = "parley-keyring:v1";

/// Set (to anything) to never use the keyring, e.g. when running against a
/// scratch copy of the database.
const DISABLE_ENV: &str = "PARLEY_NO_KEYRING";

/// Long enough for someone to answer an unlock prompt, short enough that a
/// wedged keyring daemon doesn't hang a summary forever.
const KEYRING_TIMEOUT: Duration = Duration::from_secs(60);

/// Every plain key column, as (table, column).
const KEY_COLUMNS: &[(&str, &str)] = &[
    ("settings", "openaiApiKey"),
    ("settings", "anthropicApiKey"),
    ("settings", "groqApiKey"),
    ("settings", "openRouterApiKey"),
    ("settings", "ollamaApiKey"),
    ("settings", "geminiApiKey"),
    ("transcript_settings", "whisperApiKey"),
    ("transcript_settings", "deepgramApiKey"),
    ("transcript_settings", "elevenLabsApiKey"),
    ("transcript_settings", "groqApiKey"),
    ("transcript_settings", "openaiApiKey"),
];

/// Keyring account for the key inside the `customOpenAIConfig` JSON.
pub const CUSTOM_OPENAI_ACCOUNT: &str = "settings.customOpenAIConfig";

/// Serialises every change to a stored key, so the keyring item and its
/// column can't end up describing different saves.
pub(crate) static WRITE_LOCK: Mutex<()> = Mutex::const_new(());

pub fn account(table: &str, column: &str) -> String {
    format!("{table}.{column}")
}

/// Where keys are kept.
#[derive(Clone)]
pub enum SecretStore {
    /// The desktop's Secret Service.
    Keyring,
    /// No keyring: callers fall back to the database column.
    Unavailable,
    /// For tests.
    Memory(Arc<std::sync::Mutex<HashMap<String, String>>>),
}

impl SecretStore {
    /// The store the app uses. Unit tests never reach the real keyring.
    pub fn system() -> Self {
        if cfg!(test) || std::env::var_os(DISABLE_ENV).is_some() {
            Self::Unavailable
        } else {
            Self::Keyring
        }
    }

    /// Save `secret`, then read it back: a success here is what lets callers
    /// drop their own copy.
    pub async fn put(&self, account: &str, secret: &str) -> Result<(), String> {
        match self {
            Self::Unavailable => return Err("no keyring available".to_string()),
            Self::Memory(items) => {
                items.lock().unwrap().insert(account.to_string(), secret.to_string());
            }
            Self::Keyring => {
                with_timeout(async {
                    let keyring = open().await?;
                    keyring
                        .create_item(
                            &format!("Parley API key ({account})"),
                            &attributes(account),
                            secret,
                            true,
                        )
                        .await
                        .map_err(|e| e.to_string())
                })
                .await?
            }
        }
        match self.get(account).await? {
            Some(stored) if stored == secret => Ok(()),
            _ => Err("the keyring didn't return the key that was just saved".to_string()),
        }
    }

    pub async fn get(&self, account: &str) -> Result<Option<String>, String> {
        match self {
            Self::Unavailable => Err("no keyring available".to_string()),
            Self::Memory(items) => Ok(items.lock().unwrap().get(account).cloned()),
            Self::Keyring => {
                with_timeout(async {
                    let keyring = open().await?;
                    let items = keyring
                        .search_items(&attributes(account))
                        .await
                        .map_err(|e| e.to_string())?;
                    let Some(item) = items.first() else {
                        return Ok(None);
                    };
                    let secret = item.secret().await.map_err(|e| e.to_string())?;
                    String::from_utf8(secret.to_vec())
                        .map(Some)
                        .map_err(|_| "the stored key isn't valid text".to_string())
                })
                .await
            }
        }
    }

    pub async fn delete(&self, account: &str) -> Result<(), String> {
        match self {
            Self::Unavailable => Err("no keyring available".to_string()),
            Self::Memory(items) => {
                items.lock().unwrap().remove(account);
                Ok(())
            }
            Self::Keyring => {
                with_timeout(async {
                    open()
                        .await?
                        .delete(&attributes(account))
                        .await
                        .map_err(|e| e.to_string())
                })
                .await
            }
        }
    }

    /// What to write in the database for `secret`: the marker once it's in
    /// the keyring, or the key itself if the keyring can't take it.
    pub(crate) async fn put_or_plaintext(&self, account: &str, secret: &str) -> String {
        match self.put(account, secret).await {
            Ok(()) => KEYRING_MARKER.to_string(),
            Err(e) => {
                log::warn!("Keyring unavailable ({e}); keeping {account} in the local database");
                secret.to_string()
            }
        }
    }

    /// Turn a database value back into the key.
    pub(crate) async fn resolve(
        &self,
        account: &str,
        stored: Option<String>,
    ) -> Result<Option<String>, String> {
        match stored {
            Some(value) if value == KEYRING_MARKER => match self.get(account).await {
                Ok(Some(key)) => Ok(Some(key)),
                Ok(None) => Err(
                    "the API key is no longer in your system keyring; enter it again in Settings"
                        .to_string(),
                ),
                Err(e) => Err(format!("couldn't read the API key from your system keyring: {e}")),
            },
            other => Ok(other),
        }
    }
}

fn attributes(account: &str) -> HashMap<&'static str, String> {
    HashMap::from([
        ("application", crate::paths::APP_IDENTIFIER.to_string()),
        ("account", account.to_string()),
    ])
}

async fn open() -> Result<oo7::Keyring, String> {
    let keyring = oo7::Keyring::new().await.map_err(|e| e.to_string())?;
    keyring.unlock().await.map_err(|e| e.to_string())?;
    Ok(keyring)
}

async fn with_timeout<T>(work: impl Future<Output = Result<T, String>>) -> Result<T, String> {
    tokio::time::timeout(KEYRING_TIMEOUT, work)
        .await
        .unwrap_or_else(|_| Err("the keyring didn't respond".to_string()))
}

/// Move keys an earlier version saved in plain text into the keyring.
/// Returns how many moved. A key only leaves the database once the keyring
/// has handed it back, and anything that fails is retried next launch.
pub async fn migrate_plaintext_keys(
    pool: &SqlitePool,
    store: &SecretStore,
) -> Result<usize, sqlx::Error> {
    if matches!(store, SecretStore::Unavailable) {
        return Ok(0);
    }
    let _guard = WRITE_LOCK.lock().await;
    let mut moved = 0;

    for (table, column) in KEY_COLUMNS {
        let stored: Option<Option<String>> =
            sqlx::query_scalar(&format!("SELECT {column} FROM {table} WHERE id = '1'"))
                .fetch_optional(pool)
                .await?;
        let Some(key) = stored.flatten().filter(|k| !k.is_empty() && k != KEYRING_MARKER) else {
            continue;
        };
        if let Err(e) = store.put(&account(table, column), &key).await {
            // Whatever stopped this one (no service, prompt dismissed) will
            // stop the rest too; don't prompt once per key.
            log::warn!("API keys stay in the local database for now: {e}");
            return Ok(moved);
        }
        sqlx::query(&format!("UPDATE {table} SET {column} = ?1 WHERE id = '1'"))
            .bind(KEYRING_MARKER)
            .execute(pool)
            .await?;
        moved += 1;
    }

    let config: Option<Option<String>> =
        sqlx::query_scalar("SELECT customOpenAIConfig FROM settings WHERE id = '1'")
            .fetch_optional(pool)
            .await?;
    if let Some(mut config) = config
        .flatten()
        .and_then(|json| serde_json::from_str::<serde_json::Value>(&json).ok())
    {
        let key = config
            .get("apiKey")
            .and_then(|v| v.as_str())
            .filter(|k| !k.is_empty() && *k != KEYRING_MARKER)
            .map(str::to_string);
        if let Some(key) = key {
            match store.put(CUSTOM_OPENAI_ACCOUNT, &key).await {
                Ok(()) => {
                    config["apiKey"] = KEYRING_MARKER.into();
                    sqlx::query("UPDATE settings SET customOpenAIConfig = ?1 WHERE id = '1'")
                        .bind(config.to_string())
                        .execute(pool)
                        .await?;
                    moved += 1;
                }
                Err(e) => log::warn!("Custom endpoint key stays in the local database: {e}"),
            }
        }
    }

    if moved > 0 {
        // `secure_delete` zeroes the old values in the database file; the
        // write-ahead log still has them until it's truncated. (Not VACUUM:
        // it can renumber the rowids the transcript search index relies on.)
        if let Err(e) = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)").execute(pool).await {
            log::warn!("Couldn't truncate the write-ahead log after moving keys: {e}");
        }
        log::info!("Moved {moved} API key(s) from the database to the system keyring");
    }
    Ok(moved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::manager::DatabaseManager;
    use crate::database::repositories::setting::SettingsRepository;
    use crate::summary::CustomOpenAIConfig;

    fn memory() -> SecretStore {
        SecretStore::Memory(Default::default())
    }

    fn contains(haystack: &[u8], needle: &str) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle.as_bytes())
    }

    #[test]
    fn unit_tests_never_use_the_real_keyring() {
        assert!(matches!(SecretStore::system(), SecretStore::Unavailable));
    }

    #[tokio::test]
    async fn migration_moves_every_key_and_leaves_no_trace_in_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.sqlite");
        let db = DatabaseManager::new(path.to_str().unwrap()).await.unwrap();
        let pool = db.pool();

        // Saved by an older version: plain text.
        SettingsRepository::save_api_key(pool, "claude", "sk-ant-plaintext").await.unwrap();
        SettingsRepository::save_transcript_api_key(pool, "groq", "gsk-plaintext").await.unwrap();
        SettingsRepository::save_custom_openai_config(
            pool,
            &CustomOpenAIConfig {
                endpoint: "http://localhost:8000/v1".into(),
                api_key: Some("custom-plaintext".into()),
                model: "m".into(),
                max_tokens: None,
                temperature: None,
                top_p: None,
            },
        )
        .await
        .unwrap();

        let store = memory();
        assert_eq!(migrate_plaintext_keys(pool, &store).await.unwrap(), 3);
        assert_eq!(migrate_plaintext_keys(pool, &store).await.unwrap(), 0);

        for (provider, key) in [("claude", "sk-ant-plaintext"), ("custom-openai", "custom-plaintext")] {
            assert!(SettingsRepository::has_api_key(pool, provider).await.unwrap());
            assert_eq!(
                SettingsRepository::get_api_key_from(pool, &store, provider).await.unwrap().as_deref(),
                Some(key)
            );
        }
        assert_eq!(
            store.get("transcript_settings.groqApiKey").await.unwrap().as_deref(),
            Some("gsk-plaintext")
        );

        for file in ["test.sqlite", "test.sqlite-wal"] {
            let bytes = std::fs::read(dir.path().join(file)).unwrap_or_default();
            assert!(!contains(&bytes, "-plaintext"), "key left behind in {file}");
        }
    }

    #[tokio::test]
    async fn without_a_keyring_keys_stay_usable_in_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.sqlite");
        let db = DatabaseManager::new(path.to_str().unwrap()).await.unwrap();
        let store = SecretStore::Unavailable;
        SettingsRepository::save_api_key(db.pool(), "openai", "sk-1").await.unwrap();
        assert_eq!(migrate_plaintext_keys(db.pool(), &store).await.unwrap(), 0);
        assert_eq!(
            SettingsRepository::get_api_key(db.pool(), "openai").await.unwrap().as_deref(),
            Some("sk-1")
        );
    }

    #[tokio::test]
    async fn a_missing_keyring_item_is_an_error_not_the_marker() {
        let store = memory();
        let result = store.resolve("settings.openaiApiKey", Some(KEYRING_MARKER.into())).await;
        assert!(result.unwrap_err().contains("enter it again"));
    }

    /// Round trip through the desktop's real keyring, under a throwaway
    /// account. `cargo test -p parley-core real_keyring -- --ignored`
    #[tokio::test]
    #[ignore]
    async fn real_keyring_round_trip() {
        let store = SecretStore::Keyring;
        let account = "test.round-trip";
        store.put(account, "first").await.unwrap();
        store.put(account, "second").await.unwrap();
        assert_eq!(store.get(account).await.unwrap().as_deref(), Some("second"));
        store.delete(account).await.unwrap();
        assert_eq!(store.get(account).await.unwrap(), None);
    }
}
