use super::*;
use crate::plugin::store_index::{
    StoreArtifact, StoreCatalog, StorePluginEntry, StorePluginVersion,
};
use axum::{Router, routing::get};
use serde_json::json;
use std::io::{Cursor, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use tempfile::tempdir;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use zip::write::SimpleFileOptions;

#[derive(Default)]
struct MockHooks {
    events: Mutex<Vec<String>>,
    last_cfg: Mutex<Option<BTreeMap<String, Value>>>,
    fail_probe: Mutex<Option<String>>,
    fail_migrate: Mutex<Option<String>>,
    fail_refresh: AtomicUsize,
    probe_gate: Option<(Arc<Notify>, Arc<Notify>)>,
    refresh_gate: Option<(Arc<Notify>, Arc<Notify>)>,
}

impl PluginLifecycleHooks for MockHooks {
    fn drain_and_stop(&self, id: &str) -> BoxFuture<'_, Result<(), String>> {
        self.events.lock().unwrap().push(format!("drain:{id}"));
        Box::pin(async { Ok(()) })
    }

    fn probe_staged_binary(
        &self,
        m: &PluginManifest,
        _d: &Path,
        cfg: &BTreeMap<String, Value>,
    ) -> BoxFuture<'_, Result<(), String>> {
        self.events
            .lock()
            .unwrap()
            .push(format!("probe:{}:{}", m.id, m.version));
        *self.last_cfg.lock().unwrap() = Some(cfg.clone());
        let fail = self.fail_probe.lock().unwrap().clone();
        let gate = self.probe_gate.clone();
        Box::pin(async move {
            if let Some((e, r)) = gate {
                e.notify_one();
                r.notified().await;
            }
            fail.map_or(Ok(()), Err)
        })
    }

    fn migrate_plugin_data(
        &self,
        m: &PluginManifest,
        _d: &Path,
        data: &Path,
    ) -> BoxFuture<'_, Result<(), String>> {
        self.events.lock().unwrap().push(format!(
            "migrate:{}:{}:{}",
            m.id,
            m.version,
            data.exists()
        ));
        let fail = self.fail_migrate.lock().unwrap().clone();
        Box::pin(async move { fail.map_or(Ok(()), Err) })
    }

    fn refresh_plugin(&self, id: &str) -> BoxFuture<'_, Result<(), String>> {
        let rem = self.fail_refresh.load(Ordering::SeqCst);
        let fail = rem > 0
            && self
                .fail_refresh
                .compare_exchange(rem, rem - 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok();
        self.events
            .lock()
            .unwrap()
            .push(format!("refresh:{id}:{}", if fail { "err" } else { "ok" }));
        let gate = self.refresh_gate.clone();
        Box::pin(async move {
            if let Some((e, r)) = gate {
                e.notify_one();
                r.notified().await;
            }
            if fail {
                Err("refresh failed".into())
            } else {
                Ok(())
            }
        })
    }

    fn remove_plugin(&self, id: &str) -> BoxFuture<'_, Result<(), String>> {
        self.events.lock().unwrap().push(format!("remove:{id}"));
        Box::pin(async { Ok(()) })
    }
}

fn build_zip(id: &str, ver: &str, compat: &str, cfg: Value) -> Vec<u8> {
    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    let bin = if os == "windows" {
        "bin/plugin.exe"
    } else {
        "bin/plugin"
    };
    let m = json!({
        "protocolVersion": 1, "id": id, "name": format!("Plugin {id}"), "version": ver,
        "schedulerCompatibility": compat,
        "hosting": { "resident": true, "start": "lazy", "restart": "on-failure", "stopTimeoutMs": 2000 },
        "binaries": [{ "os": os, "arch": arch, "path": bin }],
        "capabilities": { "resume": true },
        "configSchema": { "type": "object", "properties": { "mode": { "type": "string", "enum": ["fast", "accurate"] } } }
    });
    raw_zip(&[
        ("manifest.json", m.to_string().as_bytes()),
        ("config.json", cfg.to_string().as_bytes()),
        (bin, format!("bin-{ver}").as_bytes()),
    ])
}

fn raw_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut buf = Cursor::new(Vec::new());
    {
        let mut z = zip::ZipWriter::new(&mut buf);
        let opts = SimpleFileOptions::default();
        for (name, data) in entries {
            z.start_file(*name, opts).unwrap();
            z.write_all(data).unwrap();
        }
        z.finish().unwrap();
    }
    buf.into_inner()
}

fn symlink_zip(name: &str, target: &str) -> Vec<u8> {
    let mut buf = Cursor::new(Vec::new());
    {
        let mut z = zip::ZipWriter::new(&mut buf);
        z.add_symlink(name, target, SimpleFileOptions::default())
            .unwrap();
        z.finish().unwrap();
    }
    buf.into_inner()
}

fn mk_mgr(dir: &Path, store: StoreIndexClient, hooks: Arc<MockHooks>) -> PluginLifecycleManager {
    PluginLifecycleManager::new(dir.to_path_buf(), "0.2.0".into(), store, hooks)
}

#[tokio::test]
async fn imports_valid_zip_and_sets_up_current_state_and_runtime_dir() {
    let (dir, hooks) = (tempdir().unwrap(), Arc::new(MockHooks::default()));
    let mgr = mk_mgr(
        dir.path(),
        StoreIndexClient::new(None, vec![]),
        hooks.clone(),
    );
    let zip = build_zip("alpha", "0.1.0", ">=0.2.0, <1.0.0", json!({"mode":"fast"}));
    let res = mgr.import_zip_bytes(&zip).await.unwrap();
    assert_eq!(
        (
            res.plugin_id.as_str(),
            res.version.as_str(),
            res.state.stage
        ),
        ("alpha", "0.1.0", InstallStage::Completed)
    );
    assert_eq!(
        mgr.read_current_record("alpha").unwrap().unwrap().version,
        "0.1.0"
    );
    assert!(mgr.read_state_record("alpha").unwrap().unwrap().enabled);
    assert!(dir.path().join("plugins-data/alpha/runtime").is_dir());
    assert_eq!(
        hooks.last_cfg.lock().unwrap().as_ref().unwrap()["mode"],
        json!("fast")
    );
    assert_eq!(
        *hooks.events.lock().unwrap(),
        vec![
            "drain:alpha",
            "probe:alpha:0.1.0",
            "migrate:alpha:0.1.0:true",
            "refresh:alpha:ok"
        ]
    );
}

#[test]
fn rejects_zip_slip_symlinks_and_archive_limits() {
    let dir = tempdir().unwrap();
    for bad_name in [
        "../escape.txt",
        "a/../../escape.txt",
        "/etc/passwd",
        r"C:\evil.txt",
    ] {
        let p = dir.path().join("bad.zip");
        fs::write(&p, raw_zip(&[(bad_name, b"evil")])).unwrap();
        assert!(
            matches!(
                extract_verified_zip(&p, tempdir().unwrap().path(), ZipLimits::default()),
                Err(LifecycleError::UnsafeArchiveEntry { .. })
            ),
            "expected zip-slip rejection for {bad_name}"
        );
    }

    let sym_path = dir.path().join("sym.zip");
    fs::write(&sym_path, symlink_zip("link.bin", "/etc/passwd")).unwrap();
    assert!(matches!(
        extract_verified_zip(&sym_path, tempdir().unwrap().path(), ZipLimits::default()),
        Err(LifecycleError::UnsafeArchiveEntry { .. })
    ));

    let lim_path = dir.path().join("lim.zip");
    fs::write(
        &lim_path,
        raw_zip(&[("a", &[b'A'; 128]), ("b", &[b'B'; 128])]),
    )
    .unwrap();
    assert!(matches!(
        extract_verified_zip(
            &lim_path,
            tempdir().unwrap().path(),
            ZipLimits {
                max_archive_bytes: 100,
                max_entries: 10
            }
        ),
        Err(LifecycleError::ArchiveTooLarge(..))
    ));
    assert!(matches!(
        extract_verified_zip(
            &lim_path,
            tempdir().unwrap().path(),
            ZipLimits {
                max_archive_bytes: 10_000,
                max_entries: 1
            }
        ),
        Err(LifecycleError::ArchiveTooManyEntries(..))
    ));
}

#[tokio::test]
async fn incompatibility_probe_migrate_and_refresh_failures_roll_back_cleanly() {
    let (dir, hooks) = (tempdir().unwrap(), Arc::new(MockHooks::default()));
    let mgr = mk_mgr(
        dir.path(),
        StoreIndexClient::new(None, vec![]),
        hooks.clone(),
    );
    let v1 = build_zip("beta", "0.1.0", ">=0.2.0, <1.0.0", json!({"mode":"fast"}));
    let v2 = build_zip("beta", "0.2.0", ">=0.2.0, <1.0.0", json!({"mode":"fast"}));

    // Fresh-install refresh failure leaves no ghost current.json or state.json
    hooks.fail_refresh.store(1, Ordering::SeqCst);
    assert!(matches!(
        mgr.import_zip_bytes(&v1).await,
        Err(LifecycleError::HookFailed {
            stage: "refreshing",
            ..
        })
    ));
    assert!(mgr.read_current_record("beta").unwrap().is_none());
    assert!(mgr.read_state_record("beta").unwrap().is_none());

    mgr.import_zip_bytes(&v1).await.unwrap();
    assert!(matches!(
        mgr.import_zip_bytes(&build_zip("beta", "0.2.0", ">=9.0.0", json!({})))
            .await,
        Err(LifecycleError::Manifest(
            ManifestError::IncompatibleHostVersion { .. }
        ))
    ));

    *hooks.fail_probe.lock().unwrap() = Some("boom".into());
    assert!(matches!(
        mgr.import_zip_bytes(&v2).await,
        Err(LifecycleError::HookFailed {
            stage: "probing",
            ..
        })
    ));
    // Same-version reinstall probe failure restores original v1 dir from backup
    assert!(matches!(
        mgr.import_zip_bytes(&v1).await,
        Err(LifecycleError::HookFailed {
            stage: "probing",
            ..
        })
    ));
    *hooks.fail_probe.lock().unwrap() = None;
    assert!(
        dir.path()
            .join("plugins/beta/versions/0.1.0/manifest.json")
            .exists()
    );
    assert!(!dir.path().join("plugins/beta/versions/0.2.0").exists());

    *hooks.fail_migrate.lock().unwrap() = Some("db".into());
    assert!(matches!(
        mgr.import_zip_bytes(&v2).await,
        Err(LifecycleError::HookFailed {
            stage: "migrating",
            ..
        })
    ));
    *hooks.fail_migrate.lock().unwrap() = None;

    hooks.events.lock().unwrap().clear();
    hooks.fail_refresh.store(1, Ordering::SeqCst);
    assert!(matches!(
        mgr.import_zip_bytes(&v2).await,
        Err(LifecycleError::HookFailed {
            stage: "refreshing",
            ..
        })
    ));
    assert_eq!(
        mgr.read_current_record("beta").unwrap().unwrap().version,
        "0.1.0"
    );
    assert!(!dir.path().join("plugins/beta/versions/0.2.0").exists());
    assert!(
        hooks
            .events
            .lock()
            .unwrap()
            .ends_with(&["refresh:beta:err".into(), "refresh:beta:ok".into()])
    );
}

#[tokio::test]
async fn cancels_before_switch_blocks_concurrent_ops_and_reconciles_stale_staging() {
    let dir = tempdir().unwrap();
    let (ent, rel) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (r_ent, r_rel) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let hooks = Arc::new(MockHooks {
        probe_gate: Some((ent.clone(), rel.clone())),
        refresh_gate: Some((r_ent.clone(), r_rel.clone())),
        ..MockHooks::default()
    });
    let mgr = Arc::new(mk_mgr(
        dir.path(),
        StoreIndexClient::new(None, vec![]),
        hooks,
    ));
    assert!(matches!(
        mgr.cancel_operation("gamma"),
        Err(LifecycleError::Conflict { .. })
    ));

    let zip = build_zip("gamma", "0.1.0", ">=0.2.0", json!({}));
    let (m1, z1) = (mgr.clone(), zip.clone());
    let h1 = tokio::spawn(async move { m1.import_zip_bytes(&z1).await });
    ent.notified().await;
    assert!(matches!(
        mgr.import_zip_bytes(&zip).await,
        Err(LifecycleError::Conflict { .. })
    ));
    assert_eq!(
        mgr.cancel_operation("gamma").unwrap().stage,
        InstallStage::Probing
    );
    rel.notify_one();
    assert!(matches!(
        h1.await.unwrap(),
        Err(LifecycleError::Cancelled(_))
    ));
    assert_eq!(mgr.install_state("gamma").stage, InstallStage::Cancelled);

    let m2 = mgr.clone();
    let h2 = tokio::spawn(async move { m2.import_zip_bytes(&zip).await });
    ent.notified().await;
    rel.notify_one();
    r_ent.notified().await;
    assert!(matches!(
        mgr.cancel_operation("gamma"),
        Err(LifecycleError::Conflict { .. })
    ));
    r_rel.notify_one();
    h2.await.unwrap().unwrap();

    let valid_ver = dir.path().join("plugins/healthy/versions/0.1.0");
    fs::create_dir_all(dir.path().join("plugins/healthy/.staging/op-crashed")).unwrap();
    fs::create_dir_all(&valid_ver).unwrap();
    fs::write(
        dir.path().join("plugins/healthy/current.json"),
        r#"{"pluginId":"healthy","version":"0.1.0","source":"import","installedAt":"2026-12-27T00:00:00Z","updatedAt":"2026-12-27T00:00:00Z"}"#,
    )
    .unwrap();
    assert!(
        !mgr.reconcile_interrupted_staging()
            .unwrap()
            .cleaned_paths
            .is_empty()
    );
    assert!(!dir.path().join("plugins/healthy/.staging").exists());
    assert!(valid_ver.exists());
    assert!(
        mgr.reconcile_interrupted_staging()
            .unwrap()
            .cleaned_paths
            .is_empty()
    );
}

#[tokio::test]
async fn online_store_install_update_preserves_user_state_and_uninstalls() {
    let v1 = build_zip("omega", "0.1.0", ">=0.2.0, <1.0.0", json!({"mode":"fast"}));
    let v2 = build_zip("omega", "0.2.0", ">=0.2.0, <1.0.0", json!({"mode":"fast"}));
    let cat_state = Arc::new(Mutex::new(String::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());

    let mk_cat = |vers: Vec<(&str, &Vec<u8>, &str)>| {
        serde_json::to_string(&StoreCatalog {
            schema_version: 1,
            updated_at: "2026-12-27T08:00:00Z".into(),
            plugins: vec![StorePluginEntry {
                id: "omega".into(),
                name: "Omega".into(),
                description: String::new(),
                homepage: None,
                versions: vers
                    .into_iter()
                    .map(|(v, z, p)| StorePluginVersion {
                        version: v.into(),
                        published_at: "2026-12-27T08:00:00Z".into(),
                        scheduler_compatibility: ">=0.2.0, <1.0.0".into(),
                        protocol_version: 1,
                        capabilities: Default::default(),
                        upstream_compatibility: None,
                        artifacts: vec![StoreArtifact {
                            os: "any".into(),
                            arch: "any".into(),
                            url: format!("{base}{p}"),
                            sha256: sha256_hex(z),
                            size_bytes: z.len() as u64,
                        }],
                    })
                    .collect(),
            }],
        })
        .unwrap()
    };

    *cat_state.lock().unwrap() = mk_cat(vec![("0.1.0", &v1, "/v1.zip")]);
    let (cr, z1, z2) = (cat_state.clone(), v1.clone(), v2.clone());
    let app = Router::new()
        .route(
            "/index.json",
            get(move || {
                let b = cr.lock().unwrap().clone();
                async move { b }
            }),
        )
        .route(
            "/v1.zip",
            get(move || {
                let b = z1.clone();
                async move { b }
            }),
        )
        .route(
            "/v2.zip",
            get(move || {
                let b = z2.clone();
                async move { b }
            }),
        );
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let (dir, hooks) = (tempdir().unwrap(), Arc::new(MockHooks::default()));
    let store = StoreIndexClient::with_cache_path(
        Some(format!("{base}/index.json")),
        vec!["127.0.0.1".into()],
        Some(dir.path().join("store-cache.json")),
    );
    let mgr = mk_mgr(dir.path(), store, hooks.clone());

    let inst = mgr.install_from_store("omega", None).await.unwrap();
    assert_eq!(
        (
            inst.version.as_str(),
            inst.current.source.as_str(),
            inst.current.sha256.as_deref()
        ),
        ("0.1.0", "store", Some(sha256_hex(&v1).as_str()))
    );

    let custom = PluginStateRecord {
        enabled: false,
        user_config: BTreeMap::from([("mode".into(), json!("accurate"))]),
        updated_at: "2026-12-27T08:05:00Z".into(),
    };
    fs::write(
        dir.path().join("plugins-data/omega/state.json"),
        serde_json::to_string(&custom).unwrap(),
    )
    .unwrap();

    *cat_state.lock().unwrap() = mk_cat(vec![("0.1.0", &v1, "/v1.zip"), ("0.2.0", &v2, "/v2.zip")]);
    let upd = mgr.update_from_store("omega", None).await.unwrap();
    assert_eq!(
        (
            upd.version.as_str(),
            upd.previous_version.as_deref(),
            upd.current.installed_at
        ),
        ("0.2.0", Some("0.1.0"), inst.current.installed_at)
    );
    let preserved = mgr.read_state_record("omega").unwrap().unwrap();
    assert!(!preserved.enabled && preserved.user_config["mode"] == json!("accurate"));
    assert_eq!(
        hooks.last_cfg.lock().unwrap().as_ref().unwrap()["mode"],
        json!("accurate")
    );

    mgr.uninstall_plugin("omega", false).await.unwrap();
    assert!(!dir.path().join("plugins/omega").exists());
    assert!(dir.path().join("plugins-data/omega/state.json").exists());

    // Corrupt state.json must fast-fail with CorruptState instead of silent fallback overwrite
    fs::write(dir.path().join("plugins-data/omega/state.json"), "{corrupt").unwrap();
    assert!(matches!(
        mgr.install_from_store("omega", Some("0.2.0")).await,
        Err(LifecycleError::CorruptState(..))
    ));
    fs::remove_file(dir.path().join("plugins-data/omega/state.json")).unwrap();

    mgr.install_from_store("omega", Some("0.2.0"))
        .await
        .unwrap();
    mgr.uninstall_plugin("omega", true).await.unwrap();
    assert!(!dir.path().join("plugins/omega").exists());
    assert!(!dir.path().join("plugins-data/omega").exists());
}
