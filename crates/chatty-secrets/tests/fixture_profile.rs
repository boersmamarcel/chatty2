//! Pins the on-disk format: a checked-in profile whose settings hold only
//! `*_ref` references, resolved through the file store. All values are fake.

use chatty_secrets::{FileSecretStore, SECRETS_FILE_NAME, SecretStore};
use std::path::PathBuf;

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/profile")
}

#[test]
fn fixture_profile_refs_resolve_through_the_file_store() {
    assert_eq!(SECRETS_FILE_NAME, "secrets.json");
    let dir = tempfile::tempdir().unwrap();
    for name in ["providers.json", SECRETS_FILE_NAME] {
        std::fs::copy(fixture_dir().join(name), dir.path().join(name))
            .unwrap_or_else(|e| panic!("fixture {name}: {e}"));
    }
    let store = FileSecretStore::new(dir.path().join(SECRETS_FILE_NAME));

    let profile: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("providers.json")).unwrap())
            .unwrap();
    let refs: Vec<&str> = profile
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["api_key_ref"].as_str().unwrap())
        .collect();
    assert_eq!(refs.len(), 3);
    for r in refs {
        assert_eq!(
            store.get(r).unwrap().as_deref(),
            Some("fake-key-for-tests"),
            "{r}"
        );
    }
    assert_eq!(store.get("provider/missing").unwrap(), None);
}

#[test]
fn selector_with_file_choice_reads_the_fixture_file() {
    if std::env::var(chatty_secrets::SECRET_STORE_ENV).as_deref() != Ok("file") {
        return; // only without touching a keychain
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(
        fixture_dir().join("secrets.json"),
        dir.path().join("secrets.json"),
    )
    .unwrap();
    let store = chatty_secrets::select_secret_store_with_timeout(dir.path(), None).unwrap();
    assert_eq!(
        store.get("provider/openrouter").unwrap().as_deref(),
        Some("fake-key-for-tests")
    );
}
