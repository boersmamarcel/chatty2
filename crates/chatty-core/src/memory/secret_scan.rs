//! Refuses to store secrets as memories.
//!
//! A memory comes back in later sessions and, once memory is hosted or
//! synced, sits on a server and on other devices. A secret must never get
//! that far, so every [`MemoryStore`](super::MemoryStore) calls [`check`]
//! (or [`SecretScanner::check`]) first in `remember`.
//!
//! Not behind the `memory` feature, so other crates can call it.
//!
//! The refusal reason is one fixed sentence per [`SecretKind`]; it never
//! holds the matched text, and the warning log carries the kind only.

use regex::Regex;

use super::{MemoryError, NewMemory};

/// What a piece of text looks like.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretKind {
    CloudKey,
    ApiToken,
    BearerToken,
    PrivateKey,
    PasswordAssignment,
    SavedSecret,
}

impl SecretKind {
    /// The refusal reason for this kind: fixed text, never the match.
    pub fn reason(self) -> String {
        let what = match self {
            SecretKind::CloudKey => "a cloud access key",
            SecretKind::ApiToken => "an API token",
            SecretKind::BearerToken => "a bearer token",
            SecretKind::PrivateKey => "a private key",
            SecretKind::PasswordAssignment => "a password",
            SecretKind::SavedSecret => "one of your saved secrets",
        };
        format!("Not stored: this looks like {what}. Say where it is kept, not the value.")
    }
}

/// Saved secret values shorter than this (after trimming) are ignored.
const MIN_SAVED_SECRET_LEN: usize = 6;

/// The compiled patterns. Build one per store and reuse it.
pub struct SecretScanner {
    shapes: Vec<(SecretKind, Regex)>,
    password: Regex,
}

impl Default for SecretScanner {
    fn default() -> Self {
        Self::new()
    }
}

impl SecretScanner {
    pub fn new() -> Self {
        let shape = |kind: SecretKind, pattern: &str| {
            (
                kind,
                Regex::new(pattern).expect("secret pattern is a valid regex"),
            )
        };
        Self {
            shapes: vec![
                shape(SecretKind::CloudKey, r"AKIA[A-Z0-9]{16}"),
                shape(SecretKind::ApiToken, r"gh[pousr]_[A-Za-z0-9]{36,}"),
                shape(SecretKind::ApiToken, r"\bsk-[A-Za-z0-9_-]{20,}"),
                shape(SecretKind::ApiToken, r"xox[baprs]-[A-Za-z0-9-]{10,}"),
                shape(
                    SecretKind::ApiToken,
                    r"eyJ[A-Za-z0-9_-]{7,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}",
                ),
                shape(
                    SecretKind::BearerToken,
                    r"(?i)\bbearer\s+[A-Za-z0-9._~+/-]{20,}",
                ),
                shape(
                    SecretKind::PrivateKey,
                    r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----",
                ),
            ],
            password: Regex::new(
                r"(?i)\b(?:password|passwd|pwd|secret|api_key|api-key|apikey|token)\b[ \t]*[:=][ \t]*(\S{8,})",
            )
            .expect("password pattern is a valid regex"),
        }
    }

    /// The first kind of secret `text` looks like, if any.
    pub fn find(&self, text: &str, saved_secrets: &[String]) -> Option<SecretKind> {
        for (kind, re) in &self.shapes {
            if re.is_match(text) {
                return Some(*kind);
            }
        }
        for caps in self.password.captures_iter(text) {
            let value = &caps[1];
            if value.chars().any(|c| c.is_alphabetic()) && value.chars().any(|c| c.is_numeric()) {
                return Some(SecretKind::PasswordAssignment);
            }
        }
        for saved in saved_secrets {
            let saved = saved.trim();
            if saved.chars().count() >= MIN_SAVED_SECRET_LEN && text.contains(saved) {
                return Some(SecretKind::SavedSecret);
            }
        }
        None
    }

    /// Scan the text, the title and every tag key and value of `memory`.
    /// A hit is logged (kind only) and returned as `MemoryError::Refused`.
    pub fn check(&self, memory: &NewMemory, saved_secrets: &[String]) -> Result<(), MemoryError> {
        let fields = std::iter::once(memory.text.as_str())
            .chain(memory.title.as_deref())
            .chain(
                memory
                    .tags
                    .iter()
                    .flat_map(|(k, v)| [k.as_str(), v.as_str()]),
            );
        for field in fields {
            if let Some(kind) = self.find(field, saved_secrets) {
                tracing::warn!(?kind, "memory refused: it looks like a secret");
                return Err(MemoryError::Refused {
                    reason: kind.reason(),
                });
            }
        }
        Ok(())
    }
}

/// [`SecretScanner::find`] with a scanner built for this one call. A store
/// should keep a [`SecretScanner`] instead.
pub fn find(text: &str, saved_secrets: &[String]) -> Option<SecretKind> {
    SecretScanner::new().find(text, saved_secrets)
}

/// [`SecretScanner::check`] with a scanner built for this one call. A store
/// should keep a [`SecretScanner`] instead.
pub fn check(memory: &NewMemory, saved_secrets: &[String]) -> Result<(), MemoryError> {
    SecretScanner::new().check(memory, saved_secrets)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every fixture is made up and built at run time. Returns the kind, the
    /// text to scan, and the secret part of it.
    fn refused() -> Vec<(SecretKind, String, String)> {
        let aws = format!("AKIA{}", "Q7ZX".repeat(4));
        let gh = format!("ghp_{}", "a1B2".repeat(9));
        let sk = format!("sk-{}", "a1B2".repeat(6));
        let slack = format!("xoxb-{}", "a1B2c3D4e5");
        let jwt = format!("eyJ{}.{}.{}", "hbGciOiJI", "a1B2c3D4e5f6", "Z9y8X7w6v5u4");
        let bearer = "a1B2c3".repeat(4);
        let pem_body = "MIIBVQIBADANBgkq";
        let pem = format!("-----BEGIN {} KEY-----\n{pem_body}", "RSA PRIVATE");
        let pass = format!("{}9{}", "Tr0ub", "4dor");
        vec![
            (SecretKind::CloudKey, format!("aws key {aws} ok"), aws),
            (SecretKind::ApiToken, format!("use {gh} here"), gh),
            (SecretKind::ApiToken, format!("key={sk}"), sk),
            (SecretKind::ApiToken, format!("slack {slack}"), slack),
            (SecretKind::ApiToken, format!("jwt {jwt}"), jwt),
            (
                SecretKind::BearerToken,
                format!("Authorization: BEARER {bearer}"),
                bearer,
            ),
            (SecretKind::PrivateKey, pem, pem_body.to_string()),
            (
                SecretKind::PasswordAssignment,
                format!("Password: {pass}"),
                pass.clone(),
            ),
            (
                SecretKind::PasswordAssignment,
                format!("api_key={pass}"),
                pass,
            ),
        ]
    }

    #[test]
    fn every_shape_is_refused_with_its_kind() {
        for (kind, text, _) in refused() {
            assert_eq!(find(&text, &[]), Some(kind), "kind for a {kind:?} fixture");
        }
    }

    #[test]
    fn the_reason_never_holds_the_secret() {
        for (kind, text, secret) in refused() {
            let memory = NewMemory::new(text);
            match check(&memory, &[]) {
                Err(MemoryError::Refused { reason }) => {
                    assert!(!reason.contains(&secret), "{kind:?} reason leaks");
                    assert!(reason.starts_with("Not stored: this looks like "));
                    assert!(reason.ends_with("Say where it is kept, not the value."));
                }
                other => panic!("expected a refusal, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_saved_secret_is_refused_inside_a_sentence() {
        let saved = vec!["hunter2-blue-kite".to_string()];
        let text = "my login is hunter2-blue-kite, remember it";
        assert_eq!(find(text, &saved), Some(SecretKind::SavedSecret));
        let reason = check(&NewMemory::new(text), &saved)
            .unwrap_err()
            .to_string();
        assert!(!reason.contains("hunter2-blue-kite"));
        assert!(reason.contains("one of your saved secrets"));
    }

    #[test]
    fn a_short_saved_value_is_ignored() {
        let saved = vec!["abc".to_string(), "  abcde  ".to_string()];
        assert_eq!(find("abc and abcde are letters", &saved), None);
    }

    #[test]
    fn title_and_tags_are_scanned_too() {
        let key = format!("AKIA{}", "Q7ZX".repeat(4));
        let mut in_title = NewMemory::new("harmless");
        in_title.title = Some(key.clone());
        let mut in_value = NewMemory::new("harmless");
        in_value.tags.insert("k".into(), key.clone());
        let mut in_key = NewMemory::new("harmless");
        in_key.tags.insert(key, "v".into());
        for memory in [in_title, in_value, in_key] {
            assert!(matches!(
                check(&memory, &[]),
                Err(MemoryError::Refused { .. })
            ));
        }
        assert!(check(&NewMemory::new("harmless"), &[]).is_ok());
    }

    #[test]
    fn ordinary_text_is_accepted() {
        let accepted = [
            "a94a8fe5".repeat(5),
            "123e4567-e89b-12d3-a456-426614174000".to_string(),
            "0123abcd".repeat(8),
            "the token limit is 200000".to_string(),
            "password: ask Marcel".to_string(),
            "use the secret santa list".to_string(),
            "bearer of bad news".to_string(),
            "the repo is task-management-and-planning".to_string(),
            "uses flask-sqlalchemy-migrations-setup".to_string(),
            "risk-assessment-framework-notes".to_string(),
        ];
        for text in accepted {
            assert_eq!(find(&text, &[]), None, "{text}");
        }
    }
}
