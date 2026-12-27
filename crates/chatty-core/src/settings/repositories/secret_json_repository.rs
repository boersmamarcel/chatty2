//! JSON settings files whose secret fields live in a [`SecretStore`]
//! (AGE-741).
//!
//! The model keeps its plain field (`api_key: Option<String>`); only the file
//! changes. On save each non-empty secret field is written to the store and
//! replaced in the JSON by a reference (`"api_key_ref": "provider/<name>"`);
//! on load the reference is resolved back. A secret whose reference
//! disappears from the file (provider removed or renamed, Hive logout) is
//! deleted from the store.

use std::collections::{BTreeSet, HashMap};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};

use super::generic_json_repository::SaveTicket;
use super::provider_repository::{BoxFuture, RepositoryError, RepositoryResult};
use crate::settings::secret_store::{SecretStore, SecretStoreError};

/// Secret files (single-object and list files) whose last load failed, with the reason. A file
/// that did not load must not be saved over: the caller would write defaults,
/// and the save would delete the secrets the file still references (a Hive
/// login, after an upgrade left a removed field in `hive_settings.json`).
static UNLOADED: Mutex<Option<HashMap<PathBuf, String>>> = Mutex::new(None);

fn mark_unloaded(path: &Path, reason: Option<String>) {
    let mut guard = UNLOADED.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    match reason {
        Some(reason) => map.insert(path.to_path_buf(), reason),
        None => map.remove(path),
    };
}

fn unloaded_reason(path: &Path) -> Option<String> {
    let guard = UNLOADED.lock().unwrap_or_else(|e| e.into_inner());
    guard.as_ref()?.get(path).cloned()
}

/// One line per secret settings file (today `hive_settings.json`) that failed
/// to load and is therefore write-protected, in path order; empty when every
/// file loaded. Both frontends show these at startup, so they say the same
/// thing.
pub fn unloaded_settings_notices() -> Vec<String> {
    let guard = UNLOADED.lock().unwrap_or_else(|e| e.into_inner());
    let Some(map) = guard.as_ref() else {
        return Vec::new();
    };
    let mut files: Vec<_> = map.iter().collect();
    files.sort();
    files
        .into_iter()
        .map(|(path, reason)| {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            format!(
                "{name} was not loaded and will not be saved: {reason}. \
                 Fix the file and restart chatty; the secrets it references (such as your sign-in) are kept."
            )
        })
        .collect()
}

/// Where a secret field's value is filed in the store.
#[derive(Debug, Clone, Copy)]
pub(crate) enum SecretKey {
    /// Always this key (a single-object file: `hive/token`).
    Fixed(&'static str),
    /// `<prefix>/<the item's "name">` (a list file: `provider/openrouter`).
    Named(&'static str),
    /// `<prefix>-<the object's "kind">/<its "name">` (a tagged object:
    /// `extensions-mcp/github`). Distinct from the `mcp/` and `a2a/` keys of
    /// the other files, so one file's cleanup never deletes another's secret.
    Tagged(&'static str),
}

/// One secret field of a settings object.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SecretField {
    /// The model's field, e.g. `api_key`. In the file it becomes
    /// `<field>_ref`.
    pub field: &'static str,
    pub key: SecretKey,
}

impl SecretField {
    fn ref_field(&self) -> String {
        format!("{}_ref", self.field)
    }

    fn key_for(&self, object: &Map<String, Value>) -> RepositoryResult<String> {
        let name = || {
            object.get("name").and_then(Value::as_str).ok_or_else(|| {
                RepositoryError::SerializationError(format!(
                    "cannot file {} in the secret store: the entry has no name",
                    self.field
                ))
            })
        };
        match self.key {
            SecretKey::Fixed(key) => Ok(key.to_string()),
            SecretKey::Named(prefix) => Ok(format!("{prefix}/{}", name()?)),
            SecretKey::Tagged(prefix) => {
                let kind = object.get("kind").and_then(Value::as_str).ok_or_else(|| {
                    RepositoryError::SerializationError(format!(
                        "cannot file {} in the secret store: the entry has no kind",
                        self.field
                    ))
                })?;
                Ok(format!("{prefix}-{kind}/{}", name()?))
            }
        }
    }
}

fn store_error(e: SecretStoreError) -> RepositoryError {
    RepositoryError::IoError(format!("secret store: {e}"))
}

/// The objects a file holds: the root object, or each object of a root array.
/// A root object with an `extensions` array (`extensions.json`) holds the
/// `kind` object of each extension instead.
fn objects_mut(root: &mut Value) -> Vec<&mut Map<String, Value>> {
    match root {
        Value::Object(map) => {
            if !matches!(map.get("extensions"), Some(Value::Array(_))) {
                return vec![map];
            }
            match map.get_mut("extensions") {
                Some(Value::Array(items)) => items
                    .iter_mut()
                    .filter_map(|item| item.get_mut("kind").and_then(Value::as_object_mut))
                    .collect(),
                _ => Vec::new(),
            }
        }
        Value::Array(items) => items.iter_mut().filter_map(Value::as_object_mut).collect(),
        _ => Vec::new(),
    }
}

/// Every secret reference a file's JSON names.
fn refs_in(root: &mut Value, fields: &[SecretField]) -> BTreeSet<String> {
    let mut refs = BTreeSet::new();
    for object in objects_mut(root) {
        for field in fields {
            if let Some(Value::String(key)) = object.get(&field.ref_field()) {
                refs.insert(key.clone());
            }
        }
    }
    refs
}

/// Move every non-empty secret field into `store`, leaving a reference.
/// Returns the references written.
fn externalize(
    root: &mut Value,
    fields: &[SecretField],
    store: &dyn SecretStore,
) -> RepositoryResult<BTreeSet<String>> {
    let mut refs = BTreeSet::new();
    for object in objects_mut(root) {
        for field in fields {
            object.remove(&field.ref_field());
            let secret = match object.get(field.field) {
                Some(Value::String(secret)) if !secret.is_empty() => secret.clone(),
                _ => continue,
            };
            let key = field.key_for(object)?;
            store.set(&key, &secret).map_err(store_error)?;
            object.remove(field.field);
            object.insert(field.ref_field(), Value::String(key.clone()));
            refs.insert(key);
        }
    }
    Ok(refs)
}

/// Resolve every reference back into its plain field.
///
/// A store that cannot be read fails the load: loading it as "no key" would
/// let the next save delete the secret. A key the store does not hold
/// (`Ok(None)`) still loads as no key.
fn resolve(
    root: &mut Value,
    fields: &[SecretField],
    store: &dyn SecretStore,
) -> RepositoryResult<()> {
    for object in objects_mut(root) {
        for field in fields {
            let reference = object.remove(&field.ref_field());
            let Some(Value::String(key)) = reference else {
                continue;
            };
            match store.get(&key) {
                Ok(Some(secret)) => {
                    object.insert(field.field.to_string(), Value::String(secret));
                }
                Ok(None) => tracing::warn!(
                    "secret {key} is missing from the {}; enter it again in Settings",
                    store.describe()
                ),
                Err(e) => {
                    return Err(RepositoryError::IoError(format!(
                        "cannot read secret {key} from the {}: {e}",
                        store.describe()
                    )));
                }
            }
        }
    }
    Ok(())
}

/// A JSON settings file with secret fields; the typed repositories below
/// wrap it.
struct SecretJsonFile {
    path: PathBuf,
    store: Arc<dyn SecretStore>,
    fields: &'static [SecretField],
}

impl SecretJsonFile {
    /// The file's JSON with every secret resolved, or `None` if there is no
    /// file yet.
    async fn load(&self) -> RepositoryResult<Option<Value>> {
        if !tokio::fs::try_exists(&self.path).await.unwrap_or(false) {
            return Ok(None);
        }
        let contents = tokio::fs::read_to_string(&self.path)
            .await
            .map_err(|e| RepositoryError::IoError(format!("{}: {e}", self.path.display())))?;
        let value: Value = serde_json::from_str(&contents).map_err(|e| {
            RepositoryError::SerializationError(format!("{}: {e}", self.path.display()))
        })?;

        let store = self.store.clone();
        let fields = self.fields;
        let value = tokio::task::spawn_blocking(move || {
            let mut value = value;
            resolve(&mut value, fields, store.as_ref())?;
            Ok::<_, RepositoryError>(value)
        })
        .await
        .map_err(|e| RepositoryError::IoError(e.to_string()))??;
        Ok(Some(value))
    }

    /// Write `value`, its secrets to the store and references to the file,
    /// then drop the secrets the file no longer references. In save order:
    /// the ticket is taken now and held across the store writes.
    fn save(&self, value: Value) -> BoxFuture<'static, RepositoryResult<()>> {
        let path = self.path.clone();
        if let Some(reason) = unloaded_reason(&path) {
            let e = RepositoryError::SerializationError(format!(
                "refusing to write {} because it failed to load ({reason}); fix the file and restart",
                path.display()
            ));
            return Box::pin(async move { Err(e) });
        }
        let store = self.store.clone();
        let fields = self.fields;
        let ticket = SaveTicket::take(&path);

        Box::pin(async move {
            let Some(turn) = ticket.turn().await else {
                return Ok(());
            };
            let mut previous = referenced_in_file(&path, fields).await;

            let (value, current) = {
                let store = store.clone();
                tokio::task::spawn_blocking(move || {
                    let mut value = value;
                    externalize(&mut value, fields, store.as_ref()).map(|refs| (value, refs))
                })
                .await
                .map_err(|e| RepositoryError::IoError(e.to_string()))??
            };
            let json = serde_json::to_string_pretty(&value)
                .map_err(|e| RepositoryError::SerializationError(e.to_string()))?;
            turn.write(&path, json).await?;

            previous.retain(|key| !current.contains(key));
            if !previous.is_empty() {
                let _ = tokio::task::spawn_blocking(move || {
                    for key in previous {
                        if let Err(e) = store.delete(&key) {
                            tracing::warn!("cannot delete the unused secret {key}: {e}");
                        }
                    }
                })
                .await;
            }
            Ok(())
        })
    }
}

/// The references the file on disk names now (empty when it is missing or
/// unreadable: a secret is then left behind rather than deleted wrongly).
async fn referenced_in_file(path: &Path, fields: &[SecretField]) -> BTreeSet<String> {
    let Ok(contents) = tokio::fs::read_to_string(path).await else {
        return BTreeSet::new();
    };
    match serde_json::from_str::<Value>(&contents) {
        Ok(mut value) => refs_in(&mut value, fields),
        Err(_) => BTreeSet::new(),
    }
}

/// A single settings object (`load` / `save`) with secret fields.
pub struct SecretJsonRepository<T> {
    file: SecretJsonFile,
    _marker: PhantomData<T>,
}

impl<T> SecretJsonRepository<T>
where
    T: Serialize + DeserializeOwned + Default + Send + 'static,
{
    pub(crate) fn with_store(
        path: PathBuf,
        store: Arc<dyn SecretStore>,
        fields: &'static [SecretField],
    ) -> Self {
        Self {
            file: SecretJsonFile {
                path,
                store,
                fields,
            },
            _marker: PhantomData,
        }
    }

    pub fn load(&self) -> BoxFuture<'static, RepositoryResult<T>> {
        let file = self.file.clone_handle();
        Box::pin(async move {
            let loaded = match file.load().await {
                Ok(loaded) => loaded,
                Err(e) => {
                    mark_unloaded(&file.path, Some(e.to_string()));
                    return Err(e);
                }
            };
            match loaded {
                Some(value) => match serde_json::from_value(value) {
                    Ok(model) => {
                        mark_unloaded(&file.path, None);
                        Ok(model)
                    }
                    Err(e) => {
                        let e = RepositoryError::SerializationError(format!(
                            "{}: {e}",
                            file.path.display()
                        ));
                        mark_unloaded(&file.path, Some(e.to_string()));
                        Err(e)
                    }
                },
                None => {
                    mark_unloaded(&file.path, None);
                    Ok(T::default())
                }
            }
        })
    }

    pub fn save(&self, value: T) -> BoxFuture<'static, RepositoryResult<()>> {
        match serde_json::to_value(&value) {
            Ok(value) => self.file.save(value),
            Err(e) => {
                let e = RepositoryError::SerializationError(e.to_string());
                Box::pin(async move { Err(e) })
            }
        }
    }
}

/// A list of settings objects (`load_all` / `save_all`) with secret fields.
pub struct SecretJsonListRepository<T> {
    file: SecretJsonFile,
    _marker: PhantomData<T>,
}

impl<T> SecretJsonListRepository<T>
where
    T: Serialize + DeserializeOwned + Send + 'static,
{
    pub(crate) fn with_store(
        path: PathBuf,
        store: Arc<dyn SecretStore>,
        fields: &'static [SecretField],
    ) -> Self {
        Self {
            file: SecretJsonFile {
                path,
                store,
                fields,
            },
            _marker: PhantomData,
        }
    }

    pub fn load_all(&self) -> BoxFuture<'static, RepositoryResult<Vec<T>>> {
        let file = self.file.clone_handle();
        Box::pin(async move {
            let loaded = match file.load().await {
                Ok(loaded) => loaded,
                Err(e) => {
                    mark_unloaded(&file.path, Some(e.to_string()));
                    return Err(e);
                }
            };
            match loaded {
                Some(value) => match serde_json::from_value(value) {
                    Ok(items) => {
                        mark_unloaded(&file.path, None);
                        Ok(items)
                    }
                    Err(e) => {
                        let e = RepositoryError::SerializationError(format!(
                            "{}: {e}",
                            file.path.display()
                        ));
                        mark_unloaded(&file.path, Some(e.to_string()));
                        Err(e)
                    }
                },
                None => {
                    mark_unloaded(&file.path, None);
                    Ok(Vec::new())
                }
            }
        })
    }

    pub fn save_all(&self, items: Vec<T>) -> BoxFuture<'static, RepositoryResult<()>> {
        match serde_json::to_value(&items) {
            Ok(value) => self.file.save(value),
            Err(e) => {
                let e = RepositoryError::SerializationError(e.to_string());
                Box::pin(async move { Err(e) })
            }
        }
    }
}

impl SecretJsonFile {
    fn clone_handle(&self) -> Self {
        Self {
            path: self.path.clone(),
            store: self.store.clone(),
            fields: self.fields,
        }
    }
}

// ── The secret fields of each settings file ──────────────────────────────────

/// `providers.json`: each provider's API key.
pub(crate) const PROVIDER_SECRETS: &[SecretField] = &[SecretField {
    field: "api_key",
    key: SecretKey::Named("provider"),
}];

/// `mcp_servers.json`: each server's bearer token.
pub(crate) const MCP_SECRETS: &[SecretField] = &[SecretField {
    field: "api_key",
    key: SecretKey::Named("mcp"),
}];

/// `a2a_agents.json`: each agent's bearer token.
pub(crate) const A2A_SECRETS: &[SecretField] = &[SecretField {
    field: "api_key",
    key: SecretKey::Named("a2a"),
}];

/// `extensions.json`: the bearer token of each MCP and A2A extension.
pub(crate) const EXTENSIONS_SECRETS: &[SecretField] = &[SecretField {
    field: "api_key",
    key: SecretKey::Tagged("extensions"),
}];

/// `hive_settings.json`: the access JWT and the 30-day refresh token.
pub(crate) const HIVE_SECRETS: &[SecretField] = &[
    SecretField {
        field: "token",
        key: SecretKey::Fixed("hive/token"),
    },
    SecretField {
        field: "refresh_token",
        key: SecretKey::Fixed("hive/refresh_token"),
    },
];

/// `hive_tui_settings.json`: the TUI's own sign-in (AGE-2084). Distinct refs
/// from [`HIVE_SECRETS`], so the TUI and the desktop each rotate their own
/// refresh token and neither can replay the other's.
pub(crate) const HIVE_TUI_SECRETS: &[SecretField] = &[
    SecretField {
        field: "token",
        key: SecretKey::Fixed("hive-tui/token"),
    },
    SecretField {
        field: "refresh_token",
        key: SecretKey::Fixed("hive-tui/refresh_token"),
    },
];

#[cfg(test)]
mod tests {
    use super::super::{
        A2aJsonRepository, A2aRepository, ExtensionsJsonRepository, ExtensionsRepository,
        HiveSettingsJsonRepository, HiveSettingsRepository, JsonFileRepository, JsonMcpRepository,
        McpRepository, ProviderRepository,
    };
    use crate::settings::models::a2a_store::A2aAgentConfig;
    use crate::settings::models::extensions_store::{
        ExtensionKind, ExtensionSource, ExtensionsModel, InstalledExtension,
    };
    use crate::settings::models::hive_settings::HiveSettingsModel;
    use crate::settings::models::mcp_store::McpServerConfig;
    use crate::settings::models::providers_store::{ProviderConfig, ProviderType};
    use crate::settings::secret_store::{InMemorySecretStore, SecretStore};
    use std::sync::Arc;

    fn read(path: &std::path::Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    fn providers(
        dir: &tempfile::TempDir,
    ) -> (
        std::path::PathBuf,
        Arc<InMemorySecretStore>,
        JsonFileRepository,
    ) {
        let path = dir.path().join("providers.json");
        let store = Arc::new(InMemorySecretStore::new());
        let repo = JsonFileRepository::with_path_and_store(path.clone(), store.clone());
        (path, store, repo)
    }

    #[tokio::test]
    async fn a_removed_provider_type_is_a_load_error_naming_the_file_and_value() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _store, repo) = providers(&dir);
        std::fs::write(
            &path,
            r#"[{"name": "Claude", "provider_type": "anthropic"}]"#,
        )
        .unwrap();

        let err = repo.load_all().await.unwrap_err().to_string();
        assert!(err.contains(&path.display().to_string()), "{err}");
        assert!(err.contains("anthropic"), "{err}");
    }

    #[tokio::test]
    async fn provider_key_goes_to_the_store_and_the_file_keeps_a_reference() {
        let dir = tempfile::tempdir().unwrap();
        let (path, store, repo) = providers(&dir);

        repo.save_all(vec![
            ProviderConfig::new("openrouter".into(), ProviderType::OpenRouter)
                .with_api_key("sk-or-secret".into()),
            ProviderConfig::new("ollama".into(), ProviderType::Ollama),
        ])
        .await
        .unwrap();

        let file = read(&path);
        assert!(!file.contains("sk-or-secret"), "{file}");
        assert!(!file.contains("\"api_key\""), "{file}");
        assert!(
            file.contains("\"api_key_ref\": \"provider/openrouter\""),
            "{file}"
        );
        assert_eq!(
            store.get("provider/openrouter").unwrap().as_deref(),
            Some("sk-or-secret")
        );
        assert_eq!(store.keys(), vec!["provider/openrouter".to_string()]);

        let loaded = repo.load_all().await.unwrap();
        assert_eq!(loaded[0].api_key.as_deref(), Some("sk-or-secret"));
        assert_eq!(loaded[1].api_key, None);
    }

    #[tokio::test]
    async fn hive_settings_file_with_runner_url_fails_to_load_naming_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hive_settings.json");
        std::fs::write(
            &path,
            r#"{"hive_url":"https://hive.example","runner_url":"https://runner.example"}"#,
        )
        .unwrap();
        let repo = HiveSettingsJsonRepository::with_path_and_store(
            path,
            Arc::new(InMemorySecretStore::new()),
        );
        let err = repo.load().await.expect_err("the file must not load");
        assert!(err.to_string().contains("runner_url"), "{err}");
    }

    #[tokio::test]
    async fn an_unloadable_hive_file_survives_startup_saves() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hive_settings.json");
        let store = Arc::new(InMemorySecretStore::new());
        store.set("hive/token", "jwt-keep").unwrap();
        store.set("hive/refresh_token", "rt-keep").unwrap();
        let before = r#"{"hive_url":"https://hive.example","runner_url":"https://runner.example","token_ref":"hive/token","refresh_token_ref":"hive/refresh_token","username":"marcel"}"#;
        std::fs::write(&path, before).unwrap();
        let repo = HiveSettingsJsonRepository::with_path_and_store(path.clone(), store.clone());

        let err = repo.load().await.expect_err("runner_url is refused");
        assert!(err.to_string().contains("runner_url"), "{err}");
        let notices = super::unloaded_settings_notices();
        let ours: Vec<_> = notices
            .iter()
            .filter(|notice| notice.contains(&path.display().to_string()))
            .collect();
        assert_eq!(ours.len(), 1, "{notices:?}");
        assert!(ours[0].starts_with("hive_settings.json was not loaded"));
        assert!(ours[0].contains("runner_url"), "{}", ours[0]);

        // What startup does next: save defaults (registry sync), save a
        // session-state change. Both are refused and touch nothing.
        let synced = HiveSettingsModel {
            hive_url: "https://other.example".into(),
            ..Default::default()
        };
        assert!(repo.save(synced).await.is_err());
        assert!(repo.save(HiveSettingsModel::default()).await.is_err());

        assert_eq!(read(&path), before, "the file is unchanged");
        assert_eq!(
            store.get("hive/token").unwrap().as_deref(),
            Some("jwt-keep")
        );
        assert_eq!(
            store.get("hive/refresh_token").unwrap().as_deref(),
            Some("rt-keep")
        );

        // Once the line is removed the file loads and saves again.
        std::fs::write(
            &path,
            r#"{"hive_url":"https://hive.example","token_ref":"hive/token","refresh_token_ref":"hive/refresh_token"}"#,
        )
        .unwrap();
        let loaded = repo.load().await.unwrap();
        assert_eq!(loaded.token.as_deref(), Some("jwt-keep"));
        assert!(
            !super::unloaded_settings_notices()
                .iter()
                .any(|notice| notice.contains(&path.display().to_string())),
            "a file that loads again is no longer reported"
        );
        repo.save(loaded).await.unwrap();
    }

    #[tokio::test]
    async fn hive_tokens_round_trip_through_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hive_settings.json");
        let store = Arc::new(InMemorySecretStore::new());
        let repo = HiveSettingsJsonRepository::with_path_and_store(path.clone(), store.clone());
        let initial: HiveSettingsModel = serde_json::from_str(
            r#"{"hive_url":"https://hive.example","token":"jwt-old","refresh_token":"rt-old","username":"marcel"}"#,
        )
        .unwrap();
        repo.save(initial).await.unwrap();

        let loaded = repo.load().await.unwrap();
        assert_eq!(loaded.token.as_deref(), Some("jwt-old"));
        assert_eq!(loaded.refresh_token.as_deref(), Some("rt-old"));
        let file = read(&path);
        assert!(
            !file.contains("jwt-old") && !file.contains("rt-old"),
            "{file}"
        );
        assert!(file.contains("\"token_ref\": \"hive/token\""), "{file}");
        assert!(
            file.contains("\"refresh_token_ref\": \"hive/refresh_token\""),
            "{file}"
        );

        // A refresh rotates both tokens; logout clears them from the store.
        repo.save(HiveSettingsModel {
            token: Some("jwt-new".into()),
            refresh_token: Some("rt-new".into()),
            ..loaded.clone()
        })
        .await
        .unwrap();
        assert_eq!(store.get("hive/token").unwrap().as_deref(), Some("jwt-new"));
        assert_eq!(
            repo.load().await.unwrap().refresh_token.as_deref(),
            Some("rt-new")
        );

        repo.save(HiveSettingsModel {
            token: None,
            refresh_token: None,
            ..loaded
        })
        .await
        .unwrap();
        assert!(store.keys().is_empty(), "{:?}", store.keys());
        assert_eq!(repo.load().await.unwrap().token, None);
    }

    #[tokio::test]
    async fn removed_or_renamed_provider_secret_is_deleted_from_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let (_path, store, repo) = providers(&dir);
        let a = ProviderConfig::new("a".into(), ProviderType::OpenRouter).with_api_key("ka".into());
        let b = ProviderConfig::new("b".into(), ProviderType::OpenRouter).with_api_key("kb".into());
        repo.save_all(vec![a.clone(), b]).await.unwrap();
        assert_eq!(store.keys(), vec!["provider/a", "provider/b"]);

        let mut renamed = a;
        renamed.name = "a2".into();
        repo.save_all(vec![renamed]).await.unwrap();
        assert_eq!(store.keys(), vec!["provider/a2"]);
        assert_eq!(store.get("provider/a2").unwrap().as_deref(), Some("ka"));

        repo.save_all(vec![]).await.unwrap();
        assert!(store.keys().is_empty(), "{:?}", store.keys());
    }

    #[tokio::test]
    async fn mcp_and_a2a_tokens_live_in_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(InMemorySecretStore::new());
        let mcp_path = dir.path().join("mcp_servers.json");
        let a2a_path = dir.path().join("a2a_agents.json");
        let mcp = JsonMcpRepository::with_path_and_store(mcp_path.clone(), store.clone());
        let a2a = A2aJsonRepository::with_path_and_store(a2a_path.clone(), store.clone());

        mcp.save_all(vec![McpServerConfig {
            name: "github".into(),
            url: "https://mcp.example/mcp".into(),
            api_key: Some("ghp-secret".into()),
            enabled: true,
            is_module: false,
        }])
        .await
        .unwrap();
        a2a.save_all(vec![A2aAgentConfig {
            name: "voucher".into(),
            url: "https://hive.dev/a2a/voucher".into(),
            api_key: Some("a2a-secret".into()),
            enabled: true,
            skills: vec![],
            allow_private_network: false,
        }])
        .await
        .unwrap();

        assert!(!read(&mcp_path).contains("ghp-secret"));
        assert!(!read(&a2a_path).contains("a2a-secret"));
        assert_eq!(store.keys(), vec!["a2a/voucher", "mcp/github"]);
        assert_eq!(
            mcp.load_all().await.unwrap()[0].api_key.as_deref(),
            Some("ghp-secret")
        );
        assert_eq!(
            a2a.load_all().await.unwrap()[0].api_key.as_deref(),
            Some("a2a-secret")
        );
    }

    fn extension(id: &str, kind: ExtensionKind) -> InstalledExtension {
        InstalledExtension {
            id: id.into(),
            display_name: id.into(),
            description: String::new(),
            kind,
            source: ExtensionSource::Custom,
            pricing_model: None,
            enabled: true,
        }
    }

    fn mcp_extension(name: &str, api_key: Option<&str>) -> InstalledExtension {
        extension(
            name,
            ExtensionKind::McpServer(McpServerConfig {
                name: name.into(),
                url: "https://mcp.example/mcp".into(),
                api_key: api_key.map(Into::into),
                enabled: true,
                is_module: false,
            }),
        )
    }

    fn a2a_extension(name: &str, api_key: Option<&str>) -> InstalledExtension {
        extension(
            name,
            ExtensionKind::A2aAgent(A2aAgentConfig {
                name: name.into(),
                url: "https://hive.dev/a2a/agent1".into(),
                api_key: api_key.map(Into::into),
                enabled: true,
                skills: vec![],
                allow_private_network: false,
            }),
        )
    }

    fn extensions_model(extensions: Vec<InstalledExtension>) -> ExtensionsModel {
        let mut model = ExtensionsModel::default();
        model.extensions = extensions;
        model
    }

    fn api_key_of(model: &ExtensionsModel, name: &str) -> Option<String> {
        model.extensions.iter().find_map(|ext| match &ext.kind {
            ExtensionKind::McpServer(c) if c.name == name => c.api_key.clone(),
            ExtensionKind::A2aAgent(c) if c.name == name => c.api_key.clone(),
            _ => None,
        })
    }

    /// AGE-3621 1a/1b: extension tokens go to the store, the file keeps refs.
    #[tokio::test]
    async fn extension_tokens_live_in_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("extensions.json");
        let store = Arc::new(InMemorySecretStore::new());
        let repo = ExtensionsJsonRepository::with_path_and_store(path.clone(), store.clone());

        repo.save(extensions_model(vec![
            mcp_extension("github", Some("ghp-secret")),
            a2a_extension("agent1", Some("a2a-secret")),
        ]))
        .await
        .unwrap();

        let file = read(&path);
        assert!(!file.contains("ghp-secret"), "{file}");
        assert!(!file.contains("a2a-secret"), "{file}");
        assert!(!file.contains("\"api_key\""), "{file}");
        assert!(
            file.contains("\"api_key_ref\": \"extensions-mcp/github\""),
            "{file}"
        );
        assert!(
            file.contains("\"api_key_ref\": \"extensions-a2a/agent1\""),
            "{file}"
        );
        assert_eq!(
            store.keys(),
            vec!["extensions-a2a/agent1", "extensions-mcp/github"]
        );
        assert_eq!(
            store.get("extensions-mcp/github").unwrap().as_deref(),
            Some("ghp-secret")
        );
        assert_eq!(
            store.get("extensions-a2a/agent1").unwrap().as_deref(),
            Some("a2a-secret")
        );

        let loaded = repo.load().await.unwrap();
        assert_eq!(api_key_of(&loaded, "github").as_deref(), Some("ghp-secret"));
        assert_eq!(api_key_of(&loaded, "agent1").as_deref(), Some("a2a-secret"));
    }

    /// AGE-3621 1c: extensions without a token add nothing to the store.
    #[tokio::test]
    async fn extensions_without_a_token_add_nothing_to_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("extensions.json");
        let store = Arc::new(InMemorySecretStore::new());
        let repo = ExtensionsJsonRepository::with_path_and_store(path.clone(), store.clone());

        repo.save(extensions_model(vec![
            extension("reader", ExtensionKind::WasmModule),
            mcp_extension("open", None),
        ]))
        .await
        .unwrap();

        assert!(store.keys().is_empty(), "{:?}", store.keys());
        let loaded = repo.load().await.unwrap();
        assert_eq!(loaded.extensions.len(), 2);
        assert!(matches!(
            loaded.extensions[0].kind,
            ExtensionKind::WasmModule
        ));
        assert_eq!(api_key_of(&loaded, "open"), None);
    }

    /// AGE-3621 1d: an old file with a plain token loads, and the next save
    /// moves the token to the store.
    #[tokio::test]
    async fn a_plain_extension_token_moves_to_the_store_on_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("extensions.json");
        let store = Arc::new(InMemorySecretStore::new());
        let repo = ExtensionsJsonRepository::with_path_and_store(path.clone(), store.clone());
        std::fs::write(
            &path,
            r#"{"extensions":[{"id":"github","display_name":"GitHub","description":"","kind":{"kind":"mcp","name":"github","url":"https://mcp.example/mcp","api_key":"old-secret","enabled":true},"source":{"type":"custom"}}]}"#,
        )
        .unwrap();

        let loaded = repo.load().await.unwrap();
        assert_eq!(api_key_of(&loaded, "github").as_deref(), Some("old-secret"));

        repo.save(loaded).await.unwrap();
        assert!(!read(&path).contains("old-secret"), "{}", read(&path));
        assert_eq!(
            store.get("extensions-mcp/github").unwrap().as_deref(),
            Some("old-secret")
        );
    }

    /// AGE-3621 1e: removing an extension deletes its secret, and only its.
    #[tokio::test]
    async fn a_removed_extension_deletes_only_its_own_secret() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("extensions.json");
        let store = Arc::new(InMemorySecretStore::new());
        store.set("mcp/github", "mcp-file-secret").unwrap();
        let repo = ExtensionsJsonRepository::with_path_and_store(path.clone(), store.clone());

        repo.save(extensions_model(vec![
            mcp_extension("github", Some("ghp-secret")),
            a2a_extension("agent1", Some("a2a-secret")),
        ]))
        .await
        .unwrap();
        repo.save(extensions_model(vec![a2a_extension(
            "agent1",
            Some("a2a-secret"),
        )]))
        .await
        .unwrap();

        assert_eq!(store.get("extensions-mcp/github").unwrap(), None);
        assert_eq!(
            store.get("mcp/github").unwrap().as_deref(),
            Some("mcp-file-secret")
        );
        assert_eq!(
            store.get("extensions-a2a/agent1").unwrap().as_deref(),
            Some("a2a-secret")
        );
    }

    /// A reference whose secret is gone (keychain wiped, file copied to a new
    /// machine) loads as "no key" instead of failing the whole file.
    #[tokio::test]
    async fn missing_secret_loads_as_no_key() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _store, repo) = providers(&dir);
        std::fs::write(
            &path,
            r#"[{"name":"openrouter","provider_type":"open_router","api_key_ref":"provider/openrouter"}]"#,
        )
        .unwrap();

        let loaded = repo.load_all().await.unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].api_key, None);
    }

    /// Overlapping saves (a key field saves per keystroke) leave the store
    /// holding the value of the last save *called* (AGE-562 ordering).
    #[tokio::test]
    async fn overlapping_saves_leave_the_last_key_in_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let (_path, store, repo) = providers(&dir);
        let saves: Vec<_> = (0..20)
            .map(|i| {
                repo.save_all(vec![
                    ProviderConfig::new("p".into(), ProviderType::OpenRouter)
                        .with_api_key(format!("k{i}")),
                ])
            })
            .collect();
        let results = futures::future::join_all(saves.into_iter().rev()).await;
        assert!(results.iter().all(|r| r.is_ok()), "{results:?}");
        assert_eq!(store.get("provider/p").unwrap().as_deref(), Some("k19"));
        assert_eq!(
            repo.load_all().await.unwrap()[0].api_key.as_deref(),
            Some("k19")
        );
    }

    /// A store whose `get` fails for one key and works for the rest.
    struct FailingGetStore {
        inner: Arc<InMemorySecretStore>,
        failing: &'static str,
    }

    impl SecretStore for FailingGetStore {
        fn get(&self, key: &str) -> crate::settings::secret_store::SecretResult<Option<String>> {
            if key == self.failing {
                return Err(crate::settings::secret_store::SecretStoreError(
                    "keychain locked".into(),
                ));
            }
            self.inner.get(key)
        }

        fn set(&self, key: &str, value: &str) -> crate::settings::secret_store::SecretResult<()> {
            self.inner.set(key, value)
        }

        fn delete(&self, key: &str) -> crate::settings::secret_store::SecretResult<()> {
            self.inner.delete(key)
        }

        fn describe(&self) -> String {
            "failing test store".into()
        }
    }

    /// A secret-store read error fails the list load, and the next save is
    /// refused, so the secret is not deleted.
    #[tokio::test]
    async fn list_secret_read_error_fails_load_and_blocks_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("providers.json");
        let inner = Arc::new(InMemorySecretStore::new());
        inner.set("provider/openrouter", "sk-keep").unwrap();
        let store = Arc::new(FailingGetStore {
            inner: inner.clone(),
            failing: "provider/openrouter",
        });
        let before = r#"[{"name":"openrouter","provider_type":"open_router","api_key_ref":"provider/openrouter"}]"#;
        std::fs::write(&path, before).unwrap();
        let repo = JsonFileRepository::with_path_and_store(path.clone(), store);

        let err = repo.load_all().await.unwrap_err().to_string();
        assert!(err.contains("provider/openrouter"), "{err}");

        let other = ProviderConfig::new("ollama".into(), ProviderType::Ollama);
        assert!(repo.save_all(vec![other]).await.is_err());
        assert_eq!(read(&path), before, "the file is unchanged");
        assert_eq!(
            inner.get("provider/openrouter").unwrap().as_deref(),
            Some("sk-keep")
        );
    }

    /// One of two Hive tokens unreadable: the load fails, the save is
    /// refused, both tokens stay.
    #[tokio::test]
    async fn hive_secret_read_error_fails_load_and_keeps_both_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hive_settings.json");
        let inner = Arc::new(InMemorySecretStore::new());
        inner.set("hive/token", "jwt-keep").unwrap();
        inner.set("hive/refresh_token", "rt-keep").unwrap();
        let store = Arc::new(FailingGetStore {
            inner: inner.clone(),
            failing: "hive/refresh_token",
        });
        let before = r#"{"hive_url":"https://hive.example","token_ref":"hive/token","refresh_token_ref":"hive/refresh_token"}"#;
        std::fs::write(&path, before).unwrap();
        let repo = HiveSettingsJsonRepository::with_path_and_store(path.clone(), store);

        assert!(repo.load().await.is_err());
        assert!(repo.save(HiveSettingsModel::default()).await.is_err());
        assert_eq!(read(&path), before);
        assert_eq!(
            inner.get("hive/token").unwrap().as_deref(),
            Some("jwt-keep")
        );
        assert_eq!(
            inner.get("hive/refresh_token").unwrap().as_deref(),
            Some("rt-keep")
        );
    }

    /// A list file that fails to deserialize is write-protected like a
    /// single-object file; once it loads again, saving works.
    #[tokio::test]
    async fn unloadable_list_file_is_not_overwritten_and_secrets_stay() {
        let dir = tempfile::tempdir().unwrap();
        let (path, store, repo) = providers(&dir);
        store.set("provider/Azure OpenAI", "sk-azure").unwrap();
        let before = r#"[{"name":"Azure OpenAI","provider_type":"anthropic","api_key_ref":"provider/Azure OpenAI"}]"#;
        std::fs::write(&path, before).unwrap();

        assert!(repo.load_all().await.is_err());
        let router = ProviderConfig::new("openrouter".into(), ProviderType::OpenRouter)
            .with_api_key("sk-or".into());
        assert!(repo.save_all(vec![router.clone()]).await.is_err());
        assert_eq!(read(&path), before, "the file is unchanged");
        assert_eq!(
            store.get("provider/Azure OpenAI").unwrap().as_deref(),
            Some("sk-azure")
        );

        std::fs::write(
            &path,
            r#"[{"name":"Azure OpenAI","provider_type":"azure_openai","api_key_ref":"provider/Azure OpenAI"}]"#,
        )
        .unwrap();
        let loaded = repo.load_all().await;
        assert!(loaded.is_ok(), "{loaded:?}");
        repo.save_all(vec![router]).await.unwrap();
    }
}
