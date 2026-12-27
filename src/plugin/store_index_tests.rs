use super::*;
use axum::body::Body;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Redirect};
use axum::{Router, routing::get};
use std::sync::atomic::{AtomicUsize, Ordering};
use tempfile::tempdir;
use tokio::net::TcpListener;

fn mk_art(os: &str, arch: &str, url: &str, data: &[u8]) -> StoreArtifact {
    StoreArtifact {
        os: os.into(),
        arch: arch.into(),
        url: url.into(),
        sha256: sha256_hex(data),
        size_bytes: data.len() as u64,
    }
}

fn mk_ver(
    ver: &str,
    ts: &str,
    compat: &str,
    pv: u32,
    arts: Vec<StoreArtifact>,
) -> StorePluginVersion {
    StorePluginVersion {
        version: ver.into(),
        published_at: ts.into(),
        scheduler_compatibility: compat.into(),
        protocol_version: pv,
        capabilities: PluginCapabilities::default(),
        upstream_compatibility: None,
        artifacts: arts,
    }
}

async fn spawn_server(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

#[test]
fn validates_download_urls_and_enforces_host_and_scheme_rules() {
    let allowed = vec!["github.com".into(), "objects.githubusercontent.com".into()];
    assert!(
        validate_download_url(
            "https://GitHub.com/o/r/releases/download/v1/p.zip",
            &allowed
        )
        .is_ok()
    );
    assert!(matches!(
        validate_download_url("http://github.com/o/p.zip", &allowed),
        Err(StoreError::InsecureUrl { .. })
    ));
    assert!(matches!(
        validate_download_url("https://evil.example.com/p.zip", &allowed),
        Err(StoreError::DisallowedHost { .. })
    ));
    assert!(matches!(
        validate_download_url("http://127.0.0.1:8080/p.zip", &allowed),
        Err(StoreError::DisallowedHost { .. })
    ));
    assert!(matches!(
        validate_download_url("https://u:p@github.com/p.zip", &allowed),
        Err(StoreError::InvalidUrl { .. })
    ));

    let local = vec!["127.0.0.1".into(), "localhost".into()];
    assert!(validate_download_url("http://127.0.0.1:9000/p.zip", &local).is_ok());
    assert!(validate_download_url("http://localhost:9000/p.zip", &local).is_ok());
    assert!(validate_download_url("file:///tmp/p.zip", &local).is_err());
}

#[test]
fn selects_highest_compatible_semver_not_by_date_and_supports_universal_artifacts() {
    let a_exact = mk_art("linux", "x86_64", "https://github.com/a/1.zip", b"zip");
    let a_any = mk_art("any", "any", "https://github.com/a/any.zip", b"zip");
    let entry = StorePluginEntry {
        id: "demo-plugin".into(),
        name: "Demo".into(),
        description: String::new(),
        homepage: None,
        versions: vec![
            mk_ver(
                "0.2.0",
                "2026-12-27T09:00:00Z",
                ">=0.2.0, <1.0.0",
                1,
                vec![a_exact.clone()],
            ),
            mk_ver(
                "0.3.0",
                "2026-01-01T00:00:00Z",
                ">=0.2.0, <1.0.0",
                1,
                vec![a_any.clone(), a_exact],
            ),
            mk_ver(
                "1.0.0",
                "2026-12-28T00:00:00Z",
                ">=0.2.0, <1.0.0",
                2,
                vec![a_any.clone()],
            ),
            mk_ver("0.9.0", "2026-12-28T00:00:00Z", ">=1.0.0", 1, vec![a_any]),
        ],
    };
    let r1 = select_best_version(&entry, "0.2.0", "linux", "x86_64", None).unwrap();
    assert_eq!(
        (r1.version.version.as_str(), r1.artifact.os.as_str()),
        ("0.3.0", "linux")
    );
    let r2 = select_best_version(&entry, "0.2.0", "macos", "aarch64", None).unwrap();
    assert_eq!(
        (r2.version.version.as_str(), r2.artifact.os.as_str()),
        ("0.3.0", "any")
    );
    assert!(matches!(
        select_best_version(&entry, "0.2.0", "linux", "x86_64", Some("1.0.0")),
        Err(StoreError::UnsupportedProtocolVersion { actual: 2, .. })
    ));
    assert!(matches!(
        select_best_version(&entry, "0.2.0", "linux", "x86_64", Some("0.9.0")),
        Err(StoreError::IncompatibleVersion { .. })
    ));
}

#[test]
fn validates_catalog_schema_utc_and_hash_constraints() {
    let valid = StoreCatalog {
        schema_version: 1,
        updated_at: "2026-12-27T08:00:00Z".into(),
        plugins: vec![StorePluginEntry {
            id: "demo".into(),
            name: "Demo".into(),
            description: String::new(),
            homepage: None,
            versions: vec![mk_ver(
                "0.1.0",
                "2026-12-27T08:00:00Z",
                ">=0.2.0",
                1,
                vec![mk_art("any", "any", "https://github.com/d.zip", b"ok")],
            )],
        }],
    };
    validate_catalog(&valid).unwrap();

    let mut bad_schema = valid.clone();
    bad_schema.schema_version = 2;
    let mut non_utc = valid.clone();
    non_utc.updated_at = "2026-12-27T08:00:00+08:00".into();
    let mut bad_hash = valid.clone();
    bad_hash.plugins[0].versions[0].artifacts[0].sha256 = "NOT_HEX".into();
    let mut dup_plugin = valid.clone();
    dup_plugin.plugins.push(valid.plugins[0].clone());

    for bad in [bad_schema, non_utc, bad_hash, dup_plugin] {
        assert!(matches!(
            validate_catalog(&bad),
            Err(StoreError::InvalidCatalog(_))
        ));
    }
}

#[tokio::test]
async fn downloads_verified_artifact_and_rejects_mismatches_redirects_and_cancel() {
    let good = b"hello-verified-plugin-archive".to_vec();
    let bad = b"hello-TAMPERED-plugin-archive".to_vec();
    let over = vec![b'X'; 64];
    let (p1, p2, p3) = (good.clone(), bad.clone(), over);
    let base = spawn_server(
        Router::new()
            .route(
                "/good.zip",
                get(move || {
                    let d = p1.clone();
                    async move { d }
                }),
            )
            .route(
                "/bad.zip",
                get(move || {
                    let d = p2.clone();
                    async move { d }
                }),
            )
            .route(
                "/over.zip",
                get(move || {
                    let d = p3.clone();
                    async move {
                        Body::from_stream(futures_util::stream::iter(vec![
                            Ok::<_, std::io::Error>(d),
                        ]))
                        .into_response()
                    }
                }),
            )
            .route(
                "/redir.zip",
                get(|| async { Redirect::temporary("https://evil.example.com/x.zip") }),
            ),
    )
    .await;

    let (dir, check_dir) = (tempdir().unwrap(), tempdir().unwrap());
    let client = StoreIndexClient::new(None, vec!["127.0.0.1".into()]);
    let art = mk_art("any", "any", &format!("{base}/good.zip"), &good);
    let dl = client
        .download_verified_artifact(&art, dir.path(), None)
        .await
        .unwrap();
    assert_eq!(
        (fs::read(&dl.path).unwrap(), dl.sha256, dl.size_bytes),
        (good.clone(), art.sha256.clone(), good.len() as u64)
    );

    let bad_hash = StoreArtifact {
        url: format!("{base}/bad.zip"),
        ..art.clone()
    };
    let over_art = StoreArtifact {
        url: format!("{base}/over.zip"),
        size_bytes: 16,
        ..art.clone()
    };
    let redir_art = StoreArtifact {
        url: format!("{base}/redir.zip"),
        ..art.clone()
    };
    assert!(matches!(
        client
            .download_verified_artifact(&bad_hash, check_dir.path(), None)
            .await,
        Err(StoreError::Sha256Mismatch { .. })
    ));
    assert!(matches!(
        client
            .download_verified_artifact(&over_art, check_dir.path(), None)
            .await,
        Err(StoreError::SizeExceeded { .. })
    ));
    assert!(matches!(
        client
            .download_verified_artifact(&redir_art, check_dir.path(), None)
            .await,
        Err(StoreError::DisallowedHost { .. })
    ));
    let restricted = StoreIndexClient::new(None, vec!["github.com".into()]);
    assert!(matches!(
        restricted
            .download_verified_artifact(&art, check_dir.path(), None)
            .await,
        Err(StoreError::DisallowedHost { .. })
    ));
    let (_tx, rx) = watch::channel(true);
    assert!(matches!(
        client
            .download_verified_artifact(&art, check_dir.path(), Some(rx))
            .await,
        Err(StoreError::Cancelled)
    ));
    assert_eq!(fs::read_dir(check_dir.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn unreachable_or_corrupt_index_preserves_cache_and_exposes_error() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hc = Arc::clone(&hits);
    let cat_json = serde_json::to_string(&StoreCatalog {
        schema_version: 1,
        updated_at: "2026-12-27T08:00:00Z".into(),
        plugins: vec![StorePluginEntry {
            id: "cached-plugin".into(),
            name: "Cached".into(),
            description: String::new(),
            homepage: None,
            versions: vec![mk_ver(
                "0.1.0",
                "2026-12-27T08:00:00Z",
                ">=0.2.0",
                1,
                vec![mk_art("any", "any", "https://github.com/c.zip", b"zip")],
            )],
        }],
    })
    .unwrap();
    let base = spawn_server(Router::new().route(
        "/index.json",
        get(move || {
            let (n, body) = (hc.fetch_add(1, Ordering::SeqCst), cat_json.clone());
            async move {
                match n {
                    0 => (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "application/json")],
                        body,
                    )
                        .into_response(),
                    1 => (StatusCode::SERVICE_UNAVAILABLE, "down").into_response(),
                    _ => (StatusCode::OK, "{corrupt json").into_response(),
                }
            }
        }),
    ))
    .await;

    let unconfigured = StoreIndexClient::new(None, vec![]);
    assert!(matches!(
        unconfigured.fetch_catalog().await,
        Err(StoreError::NotConfigured)
    ));

    let dir = tempdir().unwrap();
    let cache = dir.path().join("store-cache.json");
    let client = StoreIndexClient::with_cache_path(
        Some(format!("{base}/index.json")),
        vec!["127.0.0.1".into()],
        Some(cache.clone()),
    );
    let first = client.fetch_catalog().await.unwrap();
    assert_eq!(first.plugins[0].id, "cached-plugin");

    assert!(matches!(
        client.fetch_catalog().await,
        Err(StoreError::HttpStatus { status: 503, .. })
    ));
    assert_eq!(client.cached_catalog().unwrap(), first);
    assert!(matches!(
        client.fetch_catalog().await,
        Err(StoreError::InvalidCatalog(_))
    ));
    assert_eq!(client.cached_catalog().unwrap(), first);

    let reloaded = StoreIndexClient::with_cache_path(
        Some(format!("{base}/index.json")),
        vec!["127.0.0.1".into()],
        Some(cache),
    );
    assert_eq!(reloaded.cached_catalog().unwrap(), first);
}

#[test]
fn parses_official_store_catalog_with_upstream_compatibility() {
    let raw = r#"{
        "schemaVersion": 1,
        "updatedAt": "2026-12-27T21:20:25Z",
        "plugins": [
            {
                "id": "codex",
                "name": "Codex Native App-Server Plugin",
                "description": "First-party Codex plugin",
                "homepage": "https://github.com/eucli-projects/eucli-agent-scheduler-plugins/tree/main/plugins/codex",
                "versions": [
                    {
                        "version": "0.1.0",
                        "publishedAt": "2026-12-27T21:20:25Z",
                        "schedulerCompatibility": ">=0.2.0, <1.0.0",
                        "protocolVersion": 1,
                        "capabilities": { "resume": true, "steering": true },
                        "upstreamCompatibility": {
                            "target": "codex-cli",
                            "protocol": "codex-app-server-v2",
                            "verifiedVersion": "0.172.0",
                            "testedRange": ">=0.172.0, <0.173.0",
                            "policy": "warn-on-untested"
                        },
                        "artifacts": [
                            {
                                "os": "windows",
                                "arch": "x86_64",
                                "url": "https://github.com/eucli-projects/eucli-agent-scheduler-plugins/releases/download/codex-v0.1.0/codex-0.1.0-windows-x86_64.zip",
                                "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                                "sizeBytes": 123456
                            }
                        ]
                    }
                ]
            }
        ]
    }"#;
    let catalog: StoreCatalog = serde_json::from_str(raw).unwrap();
    validate_catalog(&catalog).unwrap();
    let upstream = catalog.plugins[0].versions[0]
        .upstream_compatibility
        .as_ref()
        .expect("upstreamCompatibility must be preserved");
    assert_eq!(upstream.target, "codex-cli");
    assert_eq!(upstream.verified_version, "0.172.0");
    assert_eq!(upstream.policy, "warn-on-untested");
}
