//! Browser profiles and the navigation policy each one carries.
//!
//! A session is created against a named profile. The profile decides the
//! user-data directory (cookie jar) and which URLs the agent may navigate to.
//!
//! Note the inversion versus `fetch_tool`: that tool blocks loopback as an SSRF
//! defence, because it fetches URLs the model chose on the open internet. Lane A
//! is the mirror image — loopback and workspace-local files are the *only* things
//! allowed, because the point is reviewing what we just built.

use std::path::{Path, PathBuf};

use super::error::BrowserError;

/// Which profile a session runs under.
///
/// Lane A uses `Ephemeral`; Lane B's `Persistent` variant arrives with AGE-157.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BrowserProfile {
    /// A throwaway user-data directory, wiped on teardown. No credentials.
    Ephemeral,
    /// A named directory under app data that survives restarts.
    Persistent { name: String },
}

impl BrowserProfile {
    /// Short label used in logs and error messages.
    pub fn label(&self) -> &str {
        match self {
            BrowserProfile::Ephemeral => "ephemeral",
            BrowserProfile::Persistent { name } => name,
        }
    }
}

/// What a profile is allowed to navigate to.
#[derive(Clone, Debug)]
pub enum NavigationPolicy {
    /// Lane A: loopback HTTP(S) plus `file://` under the workspace. Nothing else.
    LocalOnly { workspace: Option<PathBuf> },
    /// Open web access, gated by the same internet-access setting that already
    /// gates `fetch_tool`/`search_web`. A superset of `LocalOnly` — loopback and
    /// workspace `file://` still work — plus any public http(s) host. Uses the
    /// same SSRF denylist as `fetch_tool` so private/internal network targets
    /// (RFC-1918, link-local, cloud metadata) stay refused either way, unless
    /// `allow_private_network_access` opts a workspace into reaching its own
    /// LAN (AGE-459) — link-local/cloud-metadata targets stay refused even
    /// then.
    Open {
        workspace: Option<PathBuf>,
        allow_private_network_access: bool,
    },
    /// Lane B (AGE-158): a per-task origin allowlist. Not constructed yet.
    Allowlist { origins: Vec<String> },
}

impl NavigationPolicy {
    /// Lane A policy anchored at the configured workspace directory.
    pub fn local_only(workspace: Option<PathBuf>) -> Self {
        NavigationPolicy::LocalOnly { workspace }
    }

    /// Open-web policy anchored at the configured workspace directory.
    ///
    /// `allow_private_network_access` is the workspace-level toggle (AGE-459,
    /// default `false`): when true, navigation to private/internal IPs
    /// (RFC-1918, etc.) succeeds instead of being refused as SSRF. The
    /// link-local/cloud-metadata range stays refused regardless.
    pub fn open(workspace: Option<PathBuf>, allow_private_network_access: bool) -> Self {
        NavigationPolicy::Open {
            workspace,
            allow_private_network_access,
        }
    }

    /// Check a single URL against the policy.
    ///
    /// Returns `NavigationRefused` naming the policy, never a bare bool — the
    /// agent needs to know *why* so it does not retry the same thing.
    pub fn check(&self, url: &str) -> Result<(), BrowserError> {
        match self {
            NavigationPolicy::LocalOnly { workspace } => {
                check_local_only(url, workspace.as_deref())
            }
            NavigationPolicy::Open {
                workspace,
                allow_private_network_access,
            } => check_open(url, workspace.as_deref(), *allow_private_network_access),
            NavigationPolicy::Allowlist { origins } => check_allowlist(url, origins),
        }
    }

    /// [`Self::check`] for async code (AGE-3472): a check that has to look a
    /// host name up runs on `runtime`'s blocking pool, under
    /// [`LOOKUP_TIMEOUT`], so a slow DNS server freezes neither the desktop's
    /// window thread nor a runtime worker.
    ///
    /// `runtime` is the session's handle, not the ambient one: the desktop
    /// awaits this from a gpui task, outside any tokio runtime. A name that
    /// cannot be looked up in time, or a lookup task that fails, is refused.
    pub async fn check_async(
        &self,
        url: &str,
        runtime: &tokio::runtime::Handle,
    ) -> Result<(), BrowserError> {
        self.check_async_with(url, runtime, LOOKUP_TIMEOUT, Self::check)
            .await
    }

    /// [`Self::check_async`] with the time limit and the blocking check as
    /// parameters, so tests can stand in a slow resolver.
    async fn check_async_with(
        &self,
        url: &str,
        runtime: &tokio::runtime::Handle,
        limit: std::time::Duration,
        blocking_check: fn(&NavigationPolicy, &str) -> Result<(), BrowserError>,
    ) -> Result<(), BrowserError> {
        if !self.needs_lookup(url) {
            return self.check(url);
        }
        let policy = self.clone();
        let owned = url.to_string();
        run_lookup(url, runtime, limit, move || blocking_check(&policy, &owned)).await
    }

    /// Whether [`Self::check`] may block on DNS for `url`: only the open-web
    /// policy, for an http(s) URL whose host is a name other than loopback.
    fn needs_lookup(&self, url: &str) -> bool {
        if !matches!(self, NavigationPolicy::Open { .. }) {
            return false;
        }
        let Ok(parsed) = reqwest::Url::parse(url) else {
            return false;
        };
        if !matches!(parsed.scheme(), "http" | "https") {
            return false;
        }
        let Some(host) = parsed.host_str() else {
            return false;
        };
        let is_ip = hive_client::net::strip_ip_brackets(host)
            .parse::<std::net::IpAddr>()
            .is_ok();
        !is_ip && !is_loopback_host(host)
    }
}

/// How long a host-name lookup for a navigation check may take (AGE-3472).
pub(super) const LOOKUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Run `lookup` on `runtime`'s blocking pool and wait at most `limit` for it.
///
/// The time limit lives inside a task on `runtime`, so it works when the
/// caller is not inside a tokio runtime at all. Running out of time, a failed
/// or panicked task: each refuses `url`, never lets it through.
async fn run_lookup<F>(
    url: &str,
    runtime: &tokio::runtime::Handle,
    limit: std::time::Duration,
    lookup: F,
) -> Result<(), BrowserError>
where
    F: FnOnce() -> Result<(), BrowserError> + Send + 'static,
{
    let handle = runtime.clone();
    let task = runtime
        .spawn(async move { tokio::time::timeout(limit, handle.spawn_blocking(lookup)).await });
    match task.await {
        Ok(Ok(Ok(result))) => result,
        Ok(Err(_elapsed)) => Err(BrowserError::NavigationRefused(format!(
            "the host name of {url} could not be looked up in time ({}s)",
            limit.as_secs_f32()
        ))),
        Ok(Ok(Err(e))) | Err(e) => Err(BrowserError::NavigationRefused(format!(
            "the address check for {url} failed: {e}"
        ))),
    }
}

/// Hostnames that count as loopback for Lane A.
fn is_loopback_host(host: &str) -> bool {
    use hive_client::net;
    // `host_str()` is lowercase already; `*.localhost` is the RFC 6761 TLD.
    // `localhost.` and IPv4-mapped IPv6 are deliberately not loopback here.
    let host = net::strip_ip_brackets(host);
    net::is_loopback_host(host) || net::is_localhost_subdomain(host)
}

fn check_local_only(url: &str, workspace: Option<&Path>) -> Result<(), BrowserError> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|e| BrowserError::NavigationRefused(format!("invalid URL {url}: {e}")))?;

    match parsed.scheme() {
        "http" | "https" => {
            let host = parsed
                .host_str()
                .ok_or_else(|| BrowserError::NavigationRefused(format!("{url} has no host")))?;
            if is_loopback_host(host) {
                Ok(())
            } else {
                Err(BrowserError::NavigationRefused(format!(
                    "{host} is not loopback; this browser profile only allows \
                     localhost and file:// URLs under the workspace"
                )))
            }
        }
        "file" => check_workspace_file_url(url, &parsed, workspace),
        other => Err(BrowserError::NavigationRefused(format!(
            "scheme {other}: is not allowed; this browser profile only allows \
             http(s) to localhost and file:// URLs under the workspace"
        ))),
    }
}

/// Open-web policy: loopback and workspace `file://` still work (same as
/// [`check_local_only`]), plus any public http(s) host that clears the
/// shared SSRF denylist — or, with `allow_private_network_access` on, any
/// private/internal host too (except link-local/cloud-metadata, which stays
/// refused either way; AGE-459).
fn check_open(
    url: &str,
    workspace: Option<&Path>,
    allow_private_network_access: bool,
) -> Result<(), BrowserError> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|e| BrowserError::NavigationRefused(format!("invalid URL {url}: {e}")))?;

    match parsed.scheme() {
        "http" | "https" => {
            let host = parsed
                .host_str()
                .ok_or_else(|| BrowserError::NavigationRefused(format!("{url} has no host")))?;
            if is_loopback_host(host) {
                return Ok(());
            }
            chatty_guard::ssrf_guard::check_public_host_with_bypass(
                url,
                allow_private_network_access,
            )
            .map_err(BrowserError::NavigationRefused)
        }
        "file" => check_workspace_file_url(url, &parsed, workspace),
        other => Err(BrowserError::NavigationRefused(format!(
            "scheme {other}: is not allowed; only http(s) and workspace file:// URLs \
             are permitted"
        ))),
    }
}

fn check_workspace_file_url(
    url: &str,
    parsed: &reqwest::Url,
    workspace: Option<&Path>,
) -> Result<(), BrowserError> {
    let workspace = workspace.ok_or(BrowserError::NoWorkspace)?;
    let path = parsed
        .to_file_path()
        .map_err(|_| BrowserError::NavigationRefused(format!("{url} is not a usable file path")))?;
    if path_is_within(&path, workspace) {
        Ok(())
    } else {
        Err(BrowserError::NavigationRefused(format!(
            "{} is outside the workspace directory {}",
            path.display(),
            workspace.display()
        )))
    }
}

fn check_allowlist(url: &str, origins: &[String]) -> Result<(), BrowserError> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|e| BrowserError::NavigationRefused(format!("invalid URL {url}: {e}")))?;
    let origin = parsed.origin().ascii_serialization();
    if origins.iter().any(|o| o == &origin) {
        Ok(())
    } else {
        Err(BrowserError::NavigationRefused(format!(
            "{origin} is not in this task's allowlist"
        )))
    }
}

/// Containment check that resolves `..` and symlinks without requiring the
/// path to exist (AGE-547).
///
/// `Path::starts_with` alone is not enough: `/ws/../etc/passwd` starts with
/// nothing useful until the traversal is folded out, and a symlink inside the
/// workspace can point outside it. The existing part of each path is
/// canonicalized; the not-yet-existing tail is kept as is.
fn path_is_within(path: &Path, root: &Path) -> bool {
    resolve(path).starts_with(resolve(root))
}

/// Lexically fold `..`, then canonicalize the longest existing prefix and
/// append the remaining components unchanged.
fn resolve(path: &Path) -> PathBuf {
    let normalized = normalize(path);
    let mut existing = normalized.as_path();
    let mut tail: Vec<&std::ffi::OsStr> = Vec::new();
    loop {
        if let Ok(mut canonical) = existing.canonicalize() {
            canonical.extend(tail.iter().rev());
            return canonical;
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name);
                existing = parent;
            }
            _ => return normalized,
        }
    }
}

fn normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lane_a() -> NavigationPolicy {
        NavigationPolicy::local_only(Some(PathBuf::from("/ws")))
    }

    #[test]
    fn allows_loopback_variants() {
        let policy = lane_a();
        for url in [
            "http://localhost:3000/",
            "http://localhost/index.html",
            "https://localhost:8443/app",
            "http://127.0.0.1:5173/",
            "http://127.0.0.2:5173/",
            "http://[::1]:3000/",
            "http://app.localhost:3000/",
        ] {
            assert!(policy.check(url).is_ok(), "{url} should be allowed");
        }
    }

    #[test]
    fn refuses_public_hosts() {
        let policy = lane_a();
        for url in [
            "http://example.com/",
            "https://example.com/",
            "http://192.168.1.10/",
            "http://169.254.169.254/latest/meta-data/",
            "http://notlocalhost/",
            "http://localhost.example.com/",
        ] {
            assert!(
                matches!(policy.check(url), Err(BrowserError::NavigationRefused(_))),
                "{url} should be refused"
            );
        }
    }

    #[test]
    fn refuses_non_http_schemes() {
        let policy = lane_a();
        for url in [
            "ftp://localhost/x",
            "data:text/html,hi",
            "chrome://settings",
        ] {
            assert!(
                matches!(policy.check(url), Err(BrowserError::NavigationRefused(_))),
                "{url} should be refused"
            );
        }
    }

    #[test]
    fn allows_file_urls_inside_workspace() {
        let policy = lane_a();
        assert!(policy.check("file:///ws/dist/index.html").is_ok());
        assert!(policy.check("file:///ws/index.html").is_ok());
    }

    #[test]
    fn refuses_file_urls_outside_workspace() {
        let policy = lane_a();
        for url in ["file:///etc/passwd", "file:///ws2/index.html"] {
            assert!(
                matches!(policy.check(url), Err(BrowserError::NavigationRefused(_))),
                "{url} should be refused"
            );
        }
    }

    #[test]
    fn refuses_file_url_traversal_out_of_workspace() {
        let policy = lane_a();
        let result = policy.check("file:///ws/../etc/passwd");
        assert!(
            matches!(result, Err(BrowserError::NavigationRefused(_))),
            "traversal out of the workspace must be refused, got {result:?}"
        );
    }

    #[test]
    fn file_urls_need_a_workspace() {
        let policy = NavigationPolicy::local_only(None);
        assert!(matches!(
            policy.check("file:///ws/index.html"),
            Err(BrowserError::NoWorkspace)
        ));
    }

    #[test]
    fn allowlist_matches_on_origin() {
        let policy = NavigationPolicy::Allowlist {
            origins: vec!["https://example.com".to_string()],
        };
        assert!(policy.check("https://example.com/page").is_ok());
        assert!(policy.check("https://other.com/page").is_err());
        // Scheme and port are part of the origin.
        assert!(policy.check("http://example.com/page").is_err());
    }

    #[test]
    fn profile_labels() {
        assert_eq!(BrowserProfile::Ephemeral.label(), "ephemeral");
        assert_eq!(
            BrowserProfile::Persistent {
                name: "default".into()
            }
            .label(),
            "default"
        );
    }

    fn open() -> NavigationPolicy {
        NavigationPolicy::open(Some(PathBuf::from("/ws")), false)
    }

    fn open_with_private_access() -> NavigationPolicy {
        NavigationPolicy::open(Some(PathBuf::from("/ws")), true)
    }

    #[test]
    fn open_allows_public_hosts() {
        // IP literals, so the test needs no DNS; a name is resolved by
        // `ssrf_guard`, whose own tests stub the lookup.
        let policy = open();
        for url in ["http://93.184.216.34/", "https://93.184.216.34/page"] {
            assert!(policy.check(url).is_ok(), "{url} should be allowed");
        }
    }

    #[test]
    fn open_still_allows_loopback_and_workspace_files() {
        let policy = open();
        assert!(policy.check("http://localhost:3000/").is_ok());
        assert!(policy.check("http://127.0.0.1:5173/").is_ok());
        assert!(policy.check("file:///ws/index.html").is_ok());
    }

    #[test]
    fn open_refuses_private_and_internal_targets() {
        let policy = open();
        for url in [
            "http://192.168.1.10/",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.1/internal",
            "http://metadata.google.internal/computeMetadata/v1/",
        ] {
            assert!(
                matches!(policy.check(url), Err(BrowserError::NavigationRefused(_))),
                "{url} should be refused"
            );
        }
    }

    #[test]
    fn open_refuses_file_urls_outside_workspace() {
        let policy = open();
        assert!(
            matches!(
                policy.check("file:///etc/passwd"),
                Err(BrowserError::NavigationRefused(_))
            ),
            "traversal outside the workspace must be refused"
        );
    }

    #[test]
    fn open_refuses_non_http_schemes() {
        let policy = open();
        for url in ["ftp://example.com/x", "chrome://settings"] {
            assert!(
                matches!(policy.check(url), Err(BrowserError::NavigationRefused(_))),
                "{url} should be refused"
            );
        }
    }

    /// AGE-459, toggle off: unchanged from today — private/internal IPs are
    /// refused exactly as before.
    #[test]
    fn open_toggle_off_rejects_private_ip() {
        let policy = open();
        assert!(matches!(
            policy.check("http://192.168.1.10/"),
            Err(BrowserError::NavigationRefused(_))
        ));
    }

    /// AGE-459, toggle on: navigation to a private IP succeeds.
    #[test]
    fn open_toggle_on_allows_private_ip() {
        let policy = open_with_private_access();
        for url in [
            "http://192.168.1.10/",
            "http://10.0.0.1/internal",
            "http://172.16.0.5/service",
        ] {
            assert!(policy.check(url).is_ok(), "{url} should be allowed");
        }
    }

    /// AGE-459: the link-local/cloud-metadata carve-out holds even with the
    /// toggle on — it is deliberately not lumped in with "private".
    #[test]
    fn open_toggle_on_still_blocks_metadata_range() {
        let policy = open_with_private_access();
        for url in [
            "http://169.254.169.254/latest/meta-data/",
            "http://169.254.1.1/",
        ] {
            assert!(
                matches!(policy.check(url), Err(BrowserError::NavigationRefused(_))),
                "{url} must stay refused even with the toggle on"
            );
        }
    }

    /// AGE-459: the toggle only widens the SSRF/private-IP branch — it does
    /// not touch the workspace `file://` containment or scheme allowlist
    /// that `check_open` shares with `check_local_only`'s logic.
    #[test]
    fn open_toggle_on_still_enforces_workspace_and_scheme_rules() {
        let policy = open_with_private_access();
        assert!(matches!(
            policy.check("file:///etc/passwd"),
            Err(BrowserError::NavigationRefused(_))
        ));
        assert!(matches!(
            policy.check("ftp://192.168.1.10/x"),
            Err(BrowserError::NavigationRefused(_))
        ));
        // Public-host SSRF-adjacent rules (the hostname denylist) still apply too.
        assert!(matches!(
            policy.check("http://metadata.google.internal/computeMetadata/v1/"),
            Err(BrowserError::NavigationRefused(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_out_of_the_workspace_is_refused() {
        let ws = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "secret").unwrap();
        std::os::unix::fs::symlink(outside.path(), ws.path().join("home")).unwrap();
        let url = reqwest::Url::from_file_path(ws.path().join("home/secret.txt")).unwrap();
        let local = NavigationPolicy::local_only(Some(ws.path().to_path_buf()));
        let open = NavigationPolicy::open(Some(ws.path().to_path_buf()), false);
        for policy in [local, open] {
            assert!(matches!(
                policy.check(url.as_str()),
                Err(BrowserError::NavigationRefused(_))
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn real_files_and_inward_symlinks_stay_allowed() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::create_dir(ws.path().join("dist")).unwrap();
        std::fs::write(ws.path().join("dist/index.html"), "<p>hi</p>").unwrap();
        std::os::unix::fs::symlink(ws.path().join("dist"), ws.path().join("latest")).unwrap();
        let policy = NavigationPolicy::local_only(Some(ws.path().to_path_buf()));
        for rel in ["dist/index.html", "latest/index.html", "dist/new.html"] {
            let url = reqwest::Url::from_file_path(ws.path().join(rel)).unwrap();
            assert!(
                policy.check(url.as_str()).is_ok(),
                "{rel} should be allowed"
            );
        }
    }

    // ── The async form (AGE-3472) ────────────────────────────────────────

    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    /// A resolver that takes 300 ms to answer, then allows the URL.
    fn slow_check(_: &NavigationPolicy, _: &str) -> Result<(), BrowserError> {
        std::thread::sleep(Duration::from_millis(300));
        Ok(())
    }

    fn open_web() -> NavigationPolicy {
        NavigationPolicy::open(Some(PathBuf::from("/ws")), false)
    }

    #[test]
    fn a_slow_lookup_does_not_stall_other_tasks_on_a_single_thread() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let handle = rt.handle().clone();
        let ticks = Arc::new(AtomicUsize::new(0));
        let done = Arc::new(AtomicBool::new(false));
        rt.block_on(async {
            let lookup = async {
                let result = open_web()
                    .check_async_with(
                        "https://example.com/",
                        &handle,
                        Duration::from_secs(5),
                        slow_check,
                    )
                    .await;
                done.store(true, Ordering::SeqCst);
                result
            };
            let ticker = async {
                while !done.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    ticks.fetch_add(1, Ordering::SeqCst);
                }
            };
            let (result, ()) = tokio::join!(lookup, ticker);
            assert!(result.is_ok(), "{result:?}");
        });
        let ticks = ticks.load(Ordering::SeqCst);
        assert!(
            ticks >= 5,
            "the other task ran only {ticks} times while the lookup blocked"
        );
    }

    #[test]
    fn a_lookup_that_takes_too_long_is_refused() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let handle = rt.handle().clone();
        let result = rt.block_on(open_web().check_async_with(
            "https://slow.example/",
            &handle,
            Duration::from_millis(50),
            slow_check,
        ));
        match result {
            Err(BrowserError::NavigationRefused(msg)) => {
                assert!(msg.contains("in time"), "{msg}");
            }
            other => panic!("a timed-out lookup must be refused, got {other:?}"),
        }
    }

    #[test]
    fn a_panicking_lookup_is_refused() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let handle = rt.handle().clone();
        let result = rt.block_on(open_web().check_async_with(
            "https://example.com/",
            &handle,
            Duration::from_secs(5),
            |_, _| panic!("resolver blew up"),
        ));
        assert!(matches!(result, Err(BrowserError::NavigationRefused(_))));
    }

    #[test]
    fn the_async_check_works_from_outside_a_runtime() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let handle = rt.handle().clone();
        assert!(tokio::runtime::Handle::try_current().is_err());
        // Through the lookup path, with its timer, outside any runtime.
        let slow = futures::executor::block_on(open_web().check_async_with(
            "https://example.com/",
            &handle,
            Duration::from_millis(50),
            slow_check,
        ));
        assert!(matches!(slow, Err(BrowserError::NavigationRefused(_))));
        // And the public entry point, for a URL that is looked up.
        let policy = NavigationPolicy::open(Some(PathBuf::from("/ws")), false);
        let result = futures::executor::block_on(policy.check_async(
            "http://metadata.google.internal/computeMetadata/v1/",
            &handle,
        ));
        assert!(matches!(result, Err(BrowserError::NavigationRefused(_))));
    }

    #[test]
    fn only_a_host_name_on_the_open_web_needs_a_lookup() {
        let open = NavigationPolicy::open(Some(PathBuf::from("/ws")), false);
        assert!(open.needs_lookup("https://example.com/"));
        for url in [
            "http://localhost:3000/",
            "http://app.localhost/",
            "http://127.0.0.1/",
            "http://[::1]:8080/",
            "http://93.184.216.34/",
            "http://[2606:4700::1111]/",
            "file:///ws/index.html",
            "about:blank",
            "not a url",
        ] {
            assert!(!open.needs_lookup(url), "{url} needs no lookup");
        }
        assert!(!lane_a().needs_lookup("https://example.com/"));
        let allow = NavigationPolicy::Allowlist {
            origins: vec!["https://example.com".into()],
        };
        assert!(!allow.needs_lookup("https://example.com/"));
    }

    #[test]
    fn the_async_check_answers_as_check_does() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let handle = rt.handle().clone();
        let policies = [
            lane_a(),
            NavigationPolicy::open(Some(PathBuf::from("/ws")), false),
            NavigationPolicy::open(Some(PathBuf::from("/ws")), true),
            NavigationPolicy::Allowlist {
                origins: vec!["https://example.com".into()],
            },
        ];
        let urls = [
            "http://localhost:3000/",
            "http://127.0.0.1:5173/",
            "https://example.com/page",
            "http://10.0.0.1/",
            "http://192.168.1.10/",
            "http://169.254.169.254/latest/meta-data/",
            "http://93.184.216.34/",
            "http://metadata.google.internal/computeMetadata/v1/",
            "file:///ws/index.html",
            "file:///etc/passwd",
            "ftp://192.168.1.10/x",
            "about:blank",
            "not a url",
        ];
        for policy in &policies {
            for url in urls {
                // Real DNS stays out of the table: a name on the open web is
                // compared through the lookup path, with the sync check
                // standing in for the resolver only where it needs none.
                if policy.needs_lookup(url) && !url.contains("metadata.google.internal") {
                    continue;
                }
                let sync = format!("{:?}", policy.check(url));
                let via_async = format!("{:?}", rt.block_on(policy.check_async(url, &handle)));
                assert_eq!(sync, via_async, "{policy:?} on {url}");
                let p = policy.clone();
                let owned = url.to_string();
                let via_pool = format!(
                    "{:?}",
                    rt.block_on(run_lookup(url, &handle, LOOKUP_TIMEOUT, move || p.check(&owned)))
                );
                assert_eq!(sync, via_pool, "{policy:?} on {url} through the pool");
            }
        }
    }
}
