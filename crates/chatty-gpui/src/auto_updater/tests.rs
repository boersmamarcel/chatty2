//! Tests for the auto-updater (semver comparisons, asset selection, etc.).

use super::*;

#[test]
fn test_version_comparison() {
    let current = Version::parse("0.1.0").unwrap();
    let newer = Version::parse("0.2.0").unwrap();
    let older = Version::parse("0.0.9").unwrap();

    assert!(newer > current);
    assert!(older < current);
}

#[test]
fn test_auto_updater_creation() {
    let updater = AutoUpdater::new("0.1.0");
    assert_eq!(updater.current_version().to_string(), "0.1.0");
    assert!(matches!(updater.status(), AutoUpdateStatus::Idle));
}

#[test]
fn test_asset_matching() {
    let assets = vec![
        GitHubAsset {
            name: "chatty-macos-aarch64.dmg".to_string(),
            browser_download_url: "https://example.com/macos-arm".to_string(),
        },
        GitHubAsset {
            name: "chatty-linux-x86_64.AppImage".to_string(),
            browser_download_url: "https://example.com/linux-x64".to_string(),
        },
    ];

    let result = find_matching_asset(&assets, "macos", "aarch64");
    assert!(result.is_some());
    assert_eq!(result.unwrap().name, "chatty-macos-aarch64.dmg");

    let result = find_matching_asset(&assets, "linux", "x86_64");
    assert!(result.is_some());
    assert_eq!(result.unwrap().name, "chatty-linux-x86_64.AppImage");

    let result = find_matching_asset(&assets, "windows", "x86_64");
    assert!(result.is_none());
}

// --- parse_checksums tests ---

#[test]
fn test_parse_checksums_standard_format() {
    // Each SHA-256 hash must be exactly 64 hex characters
    let hash1 = "a".repeat(64);
    let hash2 = "b".repeat(64);
    let text = format!(
        "{}  chatty-linux-x86_64.AppImage\n{}  chatty-macos-aarch64.dmg",
        hash1, hash2
    );
    let checksums = AutoUpdater::parse_checksums(&text);

    assert_eq!(checksums.len(), 2);
    assert!(checksums.contains_key("chatty-linux-x86_64.AppImage"));
    assert!(checksums.contains_key("chatty-macos-aarch64.dmg"));
}

#[test]
fn test_parse_checksums_single_space_separator() {
    let hash = "a".repeat(64);
    let text = format!("{} chatty-linux-x86_64.AppImage", hash);
    let checksums = AutoUpdater::parse_checksums(&text);

    assert_eq!(checksums.len(), 1);
    assert!(checksums.contains_key("chatty-linux-x86_64.AppImage"));
}

#[test]
fn test_parse_checksums_colon_format() {
    let hash = "a".repeat(64);
    let text = format!("chatty-linux-x86_64.AppImage: {}", hash);
    let checksums = AutoUpdater::parse_checksums(&text);

    assert_eq!(checksums.len(), 1);
    assert!(checksums.contains_key("chatty-linux-x86_64.AppImage"));
}

#[test]
fn test_parse_checksums_skips_empty_lines_and_comments() {
    let hash = "a".repeat(64);
    let text = format!(
        "# This is a comment\n\n{}  file.tar.gz\n\n# Another comment",
        hash
    );
    let checksums = AutoUpdater::parse_checksums(&text);

    assert_eq!(checksums.len(), 1);
    assert!(checksums.contains_key("file.tar.gz"));
}

#[test]
fn test_parse_checksums_empty_input() {
    let checksums = AutoUpdater::parse_checksums("");
    assert!(checksums.is_empty());
}

#[test]
fn test_parse_checksums_invalid_hash_length() {
    // Hash too short (not 64 hex chars)
    let text = "abc123  file.tar.gz";
    let checksums = AutoUpdater::parse_checksums(text);
    assert!(checksums.is_empty());
}

#[test]
fn test_parse_checksums_non_hex_chars() {
    // 64 chars but contains non-hex characters
    let text = "zzzz567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef  file.tar.gz";
    let checksums = AutoUpdater::parse_checksums(text);
    assert!(checksums.is_empty());
}

#[test]
fn test_parse_checksums_normalizes_to_lowercase() {
    let text = "ABCDEF12ABCDEF12ABCDEF12ABCDEF12ABCDEF12ABCDEF12ABCDEF12ABCDEF12  file.bin";
    let checksums = AutoUpdater::parse_checksums(text);

    assert_eq!(checksums.len(), 1);
    let hash = checksums.get("file.bin").unwrap();
    assert_eq!(
        hash, "abcdef12abcdef12abcdef12abcdef12abcdef12abcdef12abcdef12abcdef12",
        "hash should be lowercased"
    );
}

#[test]
fn test_parse_checksums_only_comments() {
    let text = "# comment 1\n# comment 2\n# comment 3";
    let checksums = AutoUpdater::parse_checksums(text);
    assert!(checksums.is_empty());
}

// --- verify_checksum tests ---

#[tokio::test]
async fn test_verify_checksum_matching() {
    use sha2::{Digest, Sha256};

    let temp_dir = tempfile::tempdir().unwrap();
    let file_path = temp_dir.path().join("test_file.bin");
    let content = b"hello world";
    tokio::fs::write(&file_path, content).await.unwrap();

    // Compute the expected SHA-256
    let expected = hex::encode(Sha256::digest(content));

    let result = AutoUpdater::verify_checksum(&file_path.to_path_buf(), &expected).await;
    assert!(result.is_ok());
    assert!(result.unwrap(), "checksum should match");
}

#[tokio::test]
async fn test_verify_checksum_mismatch() {
    let temp_dir = tempfile::tempdir().unwrap();
    let file_path = temp_dir.path().join("test_file.bin");
    tokio::fs::write(&file_path, b"hello world").await.unwrap();

    let wrong_hash = "0000000000000000000000000000000000000000000000000000000000000000";

    let result = AutoUpdater::verify_checksum(&file_path.to_path_buf(), wrong_hash).await;
    assert!(result.is_ok());
    assert!(!result.unwrap(), "checksum should not match");
}

#[tokio::test]
async fn test_verify_checksum_case_insensitive() {
    use sha2::{Digest, Sha256};

    let temp_dir = tempfile::tempdir().unwrap();
    let file_path = temp_dir.path().join("test_file.bin");
    let content = b"test data";
    tokio::fs::write(&file_path, content).await.unwrap();

    let expected = hex::encode(Sha256::digest(content)).to_uppercase();

    let result = AutoUpdater::verify_checksum(&file_path.to_path_buf(), &expected).await;
    assert!(result.is_ok());
    assert!(result.unwrap(), "checksum should match case-insensitively");
}

#[tokio::test]
async fn test_verify_checksum_nonexistent_file() {
    let path = PathBuf::from("/tmp/does_not_exist_at_all_12345.bin");
    let hash = "0000000000000000000000000000000000000000000000000000000000000000";

    let result = AutoUpdater::verify_checksum(&path, hash).await;
    assert!(result.is_err(), "should error for nonexistent file");
}

#[tokio::test]
async fn test_verify_checksum_empty_file() {
    use sha2::{Digest, Sha256};

    let temp_dir = tempfile::tempdir().unwrap();
    let file_path = temp_dir.path().join("empty.bin");
    tokio::fs::write(&file_path, b"").await.unwrap();

    let expected = hex::encode(Sha256::digest(b""));

    let result = AutoUpdater::verify_checksum(&file_path.to_path_buf(), &expected).await;
    assert!(result.is_ok());
    assert!(result.unwrap(), "checksum of empty file should match");
}

// --- asset matching edge cases ---

#[test]
fn test_asset_matching_all_platforms() {
    let assets = vec![
        GitHubAsset {
            name: "chatty-macos-aarch64.dmg".to_string(),
            browser_download_url: "https://example.com/1".to_string(),
        },
        GitHubAsset {
            name: "chatty-macos-x86_64.dmg".to_string(),
            browser_download_url: "https://example.com/2".to_string(),
        },
        GitHubAsset {
            name: "chatty-linux-x86_64.AppImage".to_string(),
            browser_download_url: "https://example.com/3".to_string(),
        },
        GitHubAsset {
            name: "chatty-linux-aarch64.AppImage".to_string(),
            browser_download_url: "https://example.com/4".to_string(),
        },
        GitHubAsset {
            name: "chatty-windows-x86_64.exe".to_string(),
            browser_download_url: "https://example.com/5".to_string(),
        },
    ];

    assert_eq!(
        find_matching_asset(&assets, "macos", "aarch64")
            .unwrap()
            .name,
        "chatty-macos-aarch64.dmg"
    );
    assert_eq!(
        find_matching_asset(&assets, "macos", "x86_64")
            .unwrap()
            .name,
        "chatty-macos-x86_64.dmg"
    );
    assert_eq!(
        find_matching_asset(&assets, "linux", "x86_64")
            .unwrap()
            .name,
        "chatty-linux-x86_64.AppImage"
    );
    assert_eq!(
        find_matching_asset(&assets, "linux", "aarch64")
            .unwrap()
            .name,
        "chatty-linux-aarch64.AppImage"
    );
    assert_eq!(
        find_matching_asset(&assets, "windows", "x86_64")
            .unwrap()
            .name,
        "chatty-windows-x86_64.exe"
    );
}

#[test]
fn test_asset_matching_unsupported_platform() {
    let assets = vec![GitHubAsset {
        name: "chatty-linux-x86_64.AppImage".to_string(),
        browser_download_url: "https://example.com/1".to_string(),
    }];

    assert!(find_matching_asset(&assets, "freebsd", "x86_64").is_none());
}

#[test]
fn test_asset_matching_empty_assets() {
    assert!(find_matching_asset(&[], "linux", "x86_64").is_none());
}

// --- dismiss_error test ---

#[test]
fn test_dismiss_error() {
    let mut updater = AutoUpdater::new("1.0.0");
    updater.status = AutoUpdateStatus::Error("something went wrong".to_string());

    updater.dismiss_error();
    assert_eq!(*updater.status(), AutoUpdateStatus::Idle);
}

#[test]
fn test_dismiss_error_noop_when_not_error() {
    let mut updater = AutoUpdater::new("1.0.0");
    updater.status = AutoUpdateStatus::Checking;

    updater.dismiss_error();
    assert_eq!(*updater.status(), AutoUpdateStatus::Checking);
}

#[test]
fn test_auto_updater_invalid_version_fallback() {
    let updater = AutoUpdater::new("not-a-version");
    assert_eq!(updater.current_version().to_string(), "0.0.0");
    assert!(matches!(updater.status(), AutoUpdateStatus::Idle));
}

#[test]
fn should_poll_retries_after_error_but_not_while_busy() {
    // AGE-552: a failed check must not stop polling for the session.
    assert!(should_poll(&AutoUpdateStatus::Idle));
    assert!(should_poll(&AutoUpdateStatus::Error("offline".to_string())));

    assert!(!should_poll(&AutoUpdateStatus::Checking));
    assert!(!should_poll(&AutoUpdateStatus::Downloading(0.5)));
    assert!(!should_poll(&AutoUpdateStatus::Ready(
        "1.0.0".to_string(),
        PathBuf::from("/tmp/update")
    )));
    assert!(!should_poll(&AutoUpdateStatus::Installing));
}

// --- Download and request time limits (AGE-3475) ---

mod timeouts {
    use super::*;
    use std::future::Future;
    use std::time::Instant;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    /// Test-sized silence limit for the download client. Generous, because a
    /// loaded CI box or a swapping VM can stall a test process for ~1 s.
    const READ_TIMEOUT: Duration = Duration::from_millis(1500);
    /// Gap between two pieces of the slow download: well inside READ_TIMEOUT.
    const PIECE_GAP: Duration = Duration::from_millis(300);
    /// Pieces of the slow download: 15 x 300 ms = 4.5 s, 3x READ_TIMEOUT.
    const PIECES: usize = 15;
    /// How long a test waits for a failure it expects.
    const TEST_LIMIT: Duration = Duration::from_secs(6);
    /// How long a silent server stays silent: far past TEST_LIMIT.
    const SILENCE: Duration = Duration::from_secs(30);

    /// Serve one connection on a local port: read the request, then hand the
    /// stream to `handler`. Returns the URL.
    async fn serve<F, Fut>(handler: F) -> String
    where
        F: FnOnce(TcpStream) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf).await;
                handler(stream).await;
            }
        });
        format!("http://{addr}/file")
    }

    async fn head(stream: &mut TcpStream, len: usize) {
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\n\r\n");
        let _ = stream.write_all(head.as_bytes()).await;
        let _ = stream.flush().await;
    }

    fn client() -> reqwest::Client {
        build_download_client(Duration::from_secs(5), READ_TIMEOUT).unwrap()
    }

    #[tokio::test]
    async fn slow_download_in_small_pieces_completes() {
        // Many pieces, each well inside the read timeout, several read
        // timeouts in all: a whole-request `timeout` would cut this off.
        let url = serve(|mut s| async move {
            head(&mut s, PIECES * 100).await;
            for _ in 0..PIECES {
                tokio::time::sleep(PIECE_GAP).await;
                let _ = s.write_all(&[7u8; 100]).await;
                let _ = s.flush().await;
            }
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.bin");
        let mut last = 0.0f32;
        download_to_file(&client(), &url, &path, |p| last = p)
            .await
            .expect("slow but steady download must finish");
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            (PIECES * 100) as u64
        );
        assert_eq!(last, 1.0);
    }

    #[tokio::test]
    async fn silent_server_stops_download() {
        let url = serve(|mut s| async move {
            head(&mut s, 1000).await;
            let _ = s.write_all(&[1u8; 500]).await;
            let _ = s.flush().await;
            tokio::time::sleep(SILENCE).await;
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let start = Instant::now();
        let res = download_to_file(&client(), &url, &dir.path().join("f.bin"), |_| {}).await;
        let elapsed = start.elapsed();
        assert!(res.is_err(), "a stalled download must fail");
        assert!(elapsed >= READ_TIMEOUT, "failed before the read timeout");
        assert!(elapsed < TEST_LIMIT, "failed too late: {elapsed:?}");
    }

    #[tokio::test]
    async fn short_body_is_an_error() {
        let url = serve(|mut s| async move {
            head(&mut s, 1000).await;
            let _ = s.write_all(&[1u8; 500]).await;
            let _ = s.flush().await;
            // dropped here: the connection closes after 500 bytes
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let err = download_to_file(&client(), &url, &dir.path().join("f.bin"), |_| {})
            .await
            .expect_err("500 of 1000 bytes must not be success");
        let msg = err.to_string();
        assert!(msg.contains("truncated"), "{msg}");
        assert!(msg.contains("500 of 1000"), "{msg}");
        assert!(!msg.to_lowercase().contains("checksum"), "{msg}");
    }

    #[tokio::test]
    async fn api_client_gives_up_on_a_server_that_never_answers() {
        let url = serve(|_s| async move {
            tokio::time::sleep(SILENCE).await;
        })
        .await;
        let client = build_api_client(
            reqwest::header::HeaderMap::new(),
            Duration::from_secs(5),
            READ_TIMEOUT,
        )
        .unwrap();
        let start = Instant::now();
        let res = client.get(&url).send().await;
        assert!(res.is_err(), "an unanswered request must fail");
        assert!(start.elapsed() < TEST_LIMIT, "failed too late");
    }
}
