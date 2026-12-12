//! `chatty-guard` holds the network and file guards. It stays small: no
//! parser, database, browser, UI or keychain crate, and never `chatty-core`.
//! This reads the resolved dependency graph and fails if one appears.

use std::collections::{HashMap, HashSet, VecDeque};
use std::process::Command;

use serde_json::Value;

const FORBIDDEN: [&str; 15] = [
    "chatty-core",
    "calamine",
    "lopdf",
    "pdfium-render",
    "quick-xml",
    "scraper",
    "sqlx",
    "duckdb",
    "rusqlite",
    "chromiumoxide",
    "headless_chrome",
    "gpui",
    "keyring",
    "chatty-secrets",
    "rmcp",
];

/// The only workspace crates the guard may depend on, each with its reason.
/// `hive-client` holds `net::is_localhost_name` and
/// `is_loopback_ip_or_mapped`: one source of truth for what counts as local.
/// A second workspace dependency fails `guard_has_no_heavy_deps`.
const ALLOWED_WORKSPACE_DEPS: [&str; 1] = ["hive-client"];

fn is_forbidden(name: &str) -> bool {
    FORBIDDEN.iter().any(|f| {
        name == *f
            || name
                .strip_prefix(f)
                .is_some_and(|rest| rest.starts_with('-') || rest.starts_with('_'))
    })
}

#[test]
fn guard_has_no_heavy_deps() {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    // No --offline: `cargo metadata` resolves the full graph across every
    // platform in Cargo.lock, including platform-gated deps (e.g. Android's
    // `android_system_properties` via `iana-time-zone`) that a normal build
    // for this host never fetches, so an offline run fails whenever the
    // local registry cache happens not to have them already.
    let out = Command::new(cargo)
        .args(["metadata", "--format-version", "1", "--manifest-path"])
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"))
        .output()
        .expect("run cargo metadata");
    assert!(
        out.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let meta: Value = serde_json::from_slice(&out.stdout).expect("cargo metadata is JSON");

    let names: HashMap<&str, &str> = meta["packages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| (p["id"].as_str().unwrap(), p["name"].as_str().unwrap()))
        .collect();
    let nodes: HashMap<&str, &Value> = meta["resolve"]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| (n["id"].as_str().unwrap(), n))
        .collect();
    let members: HashSet<&str> = meta["workspace_members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m.as_str().unwrap())
        .collect();
    let root = names
        .iter()
        .find(|(_, name)| **name == "chatty-guard")
        .map(|(id, _)| *id)
        .expect("chatty-guard is in the workspace");

    // Walk normal (non-dev, non-build) edges only: what ships.
    let mut seen = HashSet::from([root]);
    let mut queue = VecDeque::from([(root, vec!["chatty-guard"])]);
    let mut offenders = Vec::new();
    while let Some((id, path)) = queue.pop_front() {
        for dep in nodes[id]["deps"].as_array().unwrap() {
            let normal = dep["dep_kinds"]
                .as_array()
                .unwrap()
                .iter()
                .any(|k| k["kind"].is_null());
            let dep_id = dep["pkg"].as_str().unwrap();
            if !normal || !seen.insert(dep_id) {
                continue;
            }
            let name = names[dep_id];
            let mut path = path.clone();
            path.push(name);
            if is_forbidden(name)
                || (members.contains(dep_id) && !ALLOWED_WORKSPACE_DEPS.contains(&name))
            {
                offenders.push(path.join(" -> "));
            }
            queue.push_back((dep_id, path));
        }
    }
    assert!(seen.len() > 1, "the walk found no dependencies at all");
    assert!(
        offenders.is_empty(),
        "chatty-guard must stay small, but depends on:\n{}",
        offenders.join("\n")
    );
}

#[test]
fn the_forbidden_match_covers_sub_crates_only() {
    assert!(is_forbidden("chatty-core"));
    assert!(is_forbidden("sqlx-core"));
    assert!(is_forbidden("gpui_macros"));
    assert!(!is_forbidden("calaminish"));
    assert!(!is_forbidden("serde"));
}
