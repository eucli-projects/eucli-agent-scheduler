use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use eucli_agent_scheduler::driver::{
    AgentDriver, DriverCommand, DriverContentBlock, DriverError, DriverLaunchConfig, DriverSignal,
    PermissionDecision,
};
use eucli_agent_scheduler::event::{
    ElicitationStatus, EventBody, OptionCategory, OptionType, PermissionPolicy, SteerOutcome,
    StopReason,
};
use eucli_agent_scheduler::plugin::driver::PluginAgentDriver;
use eucli_agent_scheduler::plugin::host::{PluginHealth, PluginHost, PluginHostError};
use eucli_agent_scheduler::plugin::manifest::{
    BinarySpec, HostingSpec, PLUGIN_PROTOCOL_VERSION, PluginCapabilities, PluginCurrentRecord,
    PluginManifest, RestartPolicy, StartPolicy,
};
use eucli_agent_scheduler::plugin::process::{
    DEFAULT_CONTROL_RPC_TIMEOUT, DEFAULT_HANDSHAKE_TIMEOUT, PluginProcessConfig,
    PluginProcessError, PluginProcessHandle, probe_plugin_binary, run_plugin_migration,
    run_plugin_migration_with_env,
};
use eucli_agent_scheduler::plugin::protocol::{MigrationState, MigrationStatus};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

fn mock_plugin_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_mock_agent_plugin"))
}

fn current_target_binary_rel() -> String {
    if cfg!(windows) {
        "bin/mock_agent_plugin.exe".to_string()
    } else {
        "bin/mock_agent_plugin".to_string()
    }
}

fn sample_manifest(id: &str, hosting: HostingSpec, config_schema: Option<Value>) -> PluginManifest {
    PluginManifest {
        protocol_version: PLUGIN_PROTOCOL_VERSION,
        id: id.to_string(),
        name: format!("Mock Plugin {id}"),
        description: "Full-capability mock plugin for runtime tests".to_string(),
        version: "0.1.0".to_string(),
        scheduler_compatibility: ">=0.2.0, <1.0.0".to_string(),
        hosting,
        binaries: vec![BinarySpec {
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            path: current_target_binary_rel(),
        }],
        capabilities: PluginCapabilities {
            resume: true,
            multimodal_image: true,
            steering: true,
            elicitation: true,
            config_options: true,
            commands: true,
            plan: true,
            usage: true,
        },
        upstream_compatibility: None,
        config_schema,
    }
}

fn install_mock_plugin(
    data_dir: &Path,
    id: &str,
    hosting: HostingSpec,
    default_config: Value,
    config_schema: Option<Value>,
) {
    let version = "0.1.0";
    let plugin_root = data_dir.join("plugins").join(id);
    let version_dir = plugin_root.join("versions").join(version);
    let bin_dest = version_dir.join(current_target_binary_rel());
    fs::create_dir_all(bin_dest.parent().unwrap()).unwrap();
    fs::copy(mock_plugin_bin(), &bin_dest).unwrap();

    let manifest = sample_manifest(id, hosting, config_schema);
    fs::write(
        version_dir.join("manifest.json"),
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();
    fs::write(
        version_dir.join("config.json"),
        serde_json::to_string_pretty(&default_config).unwrap(),
    )
    .unwrap();

    let current = PluginCurrentRecord {
        plugin_id: id.to_string(),
        version: version.to_string(),
        source: "local-test".to_string(),
        sha256: None,
        installed_at: "2026-12-27T08:00:00.000Z".to_string(),
        updated_at: "2026-12-27T08:00:00.000Z".to_string(),
    };
    fs::write(
        plugin_root.join("current.json"),
        serde_json::to_string_pretty(&current).unwrap(),
    )
    .unwrap();
}

fn resident_lazy_hosting() -> HostingSpec {
    HostingSpec {
        resident: true,
        start: StartPolicy::Lazy,
        restart: RestartPolicy::OnFailure,
        stop_timeout_ms: 2_000,
    }
}

fn resident_boot_hosting() -> HostingSpec {
    HostingSpec {
        resident: true,
        start: StartPolicy::Boot,
        restart: RestartPolicy::OnFailure,
        stop_timeout_ms: 2_000,
    }
}

fn ephemeral_hosting() -> HostingSpec {
    HostingSpec {
        resident: false,
        start: StartPolicy::Lazy,
        restart: RestartPolicy::Never,
        stop_timeout_ms: 2_000,
    }
}

fn default_launch_cfg(session_id: &str, plugin_id: &str, cwd: &Path) -> DriverLaunchConfig {
    DriverLaunchConfig {
        session_id: session_id.to_string(),
        plugin_id: plugin_id.to_string(),
        cwd: cwd.to_path_buf(),
        resume: false,
        external_session_id: None,
        options: BTreeMap::from([("model".into(), json!("mock-pro"))]),
        permission_policy: PermissionPolicy::Manual,
        permission_timeout_secs: 10,
        elicitation_timeout_secs: 10,
        env: BTreeMap::new(),
    }
}

async fn recv_signal(rx: &mut mpsc::UnboundedReceiver<DriverSignal>) -> DriverSignal {
    timeout(Duration::from_secs(10), rx.recv())
        .await
        .expect("timed out waiting for DriverSignal")
        .expect("DriverSignal channel closed unexpectedly")
}

async fn collect_until_turn_completed(
    rx: &mut mpsc::UnboundedReceiver<DriverSignal>,
    expected_turn: u64,
) -> Vec<DriverSignal> {
    let mut signals = Vec::new();
    loop {
        let sig = recv_signal(rx).await;
        let done = matches!(sig, DriverSignal::TurnCompleted { turn } if turn == expected_turn);
        signals.push(sig);
        if done {
            return signals;
        }
    }
}

fn joined_message_deltas(signals: &[DriverSignal]) -> String {
    let mut out = String::new();
    for sig in signals {
        if let DriverSignal::Event {
            body: EventBody::MessageDelta { text },
            ..
        } = sig
        {
            out.push_str(text);
        }
    }
    out
}

// =========================================================================
// 1. Process Layer: Migration, Probe, Heartbeat, Forced Kill
// =========================================================================

#[tokio::test]
async fn migration_transitions_from_migrated_to_data_unchanged() {
    let dir = tempdir().unwrap();
    let runtime_dir = dir.path().join("runtime");

    let first = run_plugin_migration(&mock_plugin_bin(), &runtime_dir, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(first.status, MigrationStatus::Success);
    assert_eq!(first.migration_state, Some(MigrationState::Migrated));
    assert!(first.is_allowed());

    let second = run_plugin_migration(&mock_plugin_bin(), &runtime_dir, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(second.status, MigrationStatus::Success);
    assert_eq!(second.migration_state, Some(MigrationState::DataUnchanged));
    assert!(second.is_allowed());
}

#[tokio::test]
async fn migration_rejects_failure_recovered_state_and_timeout() {
    let dir = tempdir().unwrap();
    let fail_env = BTreeMap::from([("MOCK_PLUGIN_MIGRATION_FAIL".into(), "1".into())]);
    let err = run_plugin_migration_with_env(
        &mock_plugin_bin(),
        &dir.path().join("fail"),
        &fail_env,
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, PluginProcessError::MigrationFailed { .. }));

    let recovered_env =
        BTreeMap::from([("MOCK_PLUGIN_MIGRATION_STATE".into(), "recovered".into())]);
    let err = run_plugin_migration_with_env(
        &mock_plugin_bin(),
        &dir.path().join("recovered"),
        &recovered_env,
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, PluginProcessError::MigrationFailed { .. }));

    let slow_env = BTreeMap::from([("MOCK_PLUGIN_MIGRATION_SLEEP_MS".into(), "5000".into())]);
    let err = run_plugin_migration_with_env(
        &mock_plugin_bin(),
        &dir.path().join("slow"),
        &slow_env,
        Duration::from_millis(200),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, PluginProcessError::MigrationTimeout { .. }));
}

#[tokio::test]
async fn probe_plugin_binary_succeeds_and_rejects_unclean_stop() {
    let manifest = sample_manifest("mock-probe", resident_lazy_hosting(), None);
    let ready = probe_plugin_binary(
        &mock_plugin_bin(),
        &manifest,
        &BTreeMap::new(),
        "0.2.0",
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(ready.plugin_id, "mock-probe");
    assert!(ready.capabilities.resume);
    assert!(ready.capabilities.multimodal_image);
    assert!(ready.capabilities.steering);
    assert!(ready.capabilities.elicitation);
    let option_ids: Vec<&str> = ready.options.iter().map(|o| o.id.as_str()).collect();
    assert!(option_ids.contains(&"model"));
    assert!(option_ids.contains(&"effort"));
    assert!(option_ids.contains(&"mode"));
    assert!(option_ids.contains(&"temperature"));

    // Probe must fail if plugin ignores stop and requires forced kill.
    let ignore_stop_cfg = BTreeMap::from([("ignoreStop".into(), json!(true))]);
    let mut short_stop_manifest = manifest.clone();
    short_stop_manifest.hosting.stop_timeout_ms = 250;
    let err = probe_plugin_binary(
        &mock_plugin_bin(),
        &short_stop_manifest,
        &ignore_stop_cfg,
        "0.2.0",
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, PluginProcessError::Protocol { .. }));

    // Verify MOCK_PLUGIN_CAPS_JSON env override works cleanly.
    let cap_dir = tempdir().unwrap();
    let cap_handle = PluginProcessHandle::spawn(PluginProcessConfig {
        plugin_id: "cap-env-test".into(),
        binary: mock_plugin_bin(),
        data_directory: cap_dir.path().join("rt"),
        host_version: "0.2.0".into(),
        plugin_config: BTreeMap::new(),
        extra_env: BTreeMap::from([(
            "MOCK_PLUGIN_CAPS_JSON".into(),
            r#"{"resume":false,"steering":false}"#.into(),
        )]),
        handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
        control_rpc_timeout: DEFAULT_CONTROL_RPC_TIMEOUT,
        heartbeat_interval: Duration::ZERO,
        heartbeat_timeout: Duration::from_secs(5),
    })
    .await
    .unwrap();
    assert!(!cap_handle.ready_info().capabilities.resume);
    assert!(!cap_handle.ready_info().capabilities.steering);
    assert!(cap_handle.ready_info().capabilities.multimodal_image);
    cap_handle
        .stop_gracefully(Duration::from_secs(2))
        .await
        .unwrap();
}

#[tokio::test]
async fn heartbeat_liveness_kills_unresponsive_plugin_and_closes_session_channels() {
    let dir = tempdir().unwrap();
    let handle = PluginProcessHandle::spawn(PluginProcessConfig {
        plugin_id: "hb-test".into(),
        binary: mock_plugin_bin(),
        data_directory: dir.path().join("rt"),
        host_version: "0.2.0".into(),
        plugin_config: BTreeMap::new(),
        extra_env: BTreeMap::from([("MOCK_PLUGIN_IGNORE_PING".into(), "1".into())]),
        handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
        control_rpc_timeout: DEFAULT_CONTROL_RPC_TIMEOUT,
        heartbeat_interval: Duration::from_millis(120),
        heartbeat_timeout: Duration::from_millis(150),
    })
    .await
    .unwrap();

    assert!(handle.is_alive());
    let mut sess_rx = handle.register_session_channel("sess-hb");

    // Heartbeat timeout should terminate process and close session channel.
    let next = timeout(Duration::from_secs(3), sess_rx.recv())
        .await
        .expect("session channel did not close on heartbeat failure");
    assert!(next.is_none());
    assert!(!handle.is_alive());
    let reason = handle.closed_reason().unwrap_or_default();
    assert!(
        reason.contains("heartbeat"),
        "expected heartbeat failure reason, got: {reason}"
    );
}

#[tokio::test]
async fn stop_gracefully_force_kills_when_stop_timeout_expires() {
    let dir = tempdir().unwrap();
    let handle = PluginProcessHandle::spawn(PluginProcessConfig {
        plugin_id: "stop-kill".into(),
        binary: mock_plugin_bin(),
        data_directory: dir.path().join("rt"),
        host_version: "0.2.0".into(),
        plugin_config: BTreeMap::new(),
        extra_env: BTreeMap::from([("MOCK_PLUGIN_IGNORE_STOP".into(), "1".into())]),
        handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
        control_rpc_timeout: DEFAULT_CONTROL_RPC_TIMEOUT,
        heartbeat_interval: Duration::from_secs(30),
        heartbeat_timeout: Duration::from_secs(5),
    })
    .await
    .unwrap();
    assert!(handle.is_alive());

    handle
        .stop_gracefully(Duration::from_millis(200))
        .await
        .unwrap();
    assert!(!handle.is_alive());
    let info = handle.exit_info().expect("exit_info should be recorded");
    assert!(!info.clean_stop);
}

// =========================================================================
// 2. Host Layer: Anti-Allergic-Collapse, Resident/Ephemeral, Config, Locks
// =========================================================================

#[tokio::test]
async fn host_isolates_corrupt_and_incompatible_plugins_without_allergic_collapse() {
    let dir = tempdir().unwrap();
    install_mock_plugin(
        dir.path(),
        "healthy-lazy",
        resident_lazy_hosting(),
        json!({}),
        None,
    );

    // Corrupt current.json
    let bad_cur = dir.path().join("plugins").join("corrupt-current");
    fs::create_dir_all(&bad_cur).unwrap();
    fs::write(bad_cur.join("current.json"), "{not-json").unwrap();

    // Corrupt manifest.json
    install_mock_plugin(
        dir.path(),
        "corrupt-manifest",
        resident_lazy_hosting(),
        json!({}),
        None,
    );
    fs::write(
        dir.path()
            .join("plugins/corrupt-manifest/versions/0.1.0/manifest.json"),
        "{bad-manifest",
    )
    .unwrap();

    // Incompatible schedulerCompatibility
    install_mock_plugin(
        dir.path(),
        "incompat-plugin",
        resident_lazy_hosting(),
        json!({}),
        None,
    );
    let mut incompat = sample_manifest("incompat-plugin", resident_lazy_hosting(), None);
    incompat.scheduler_compatibility = ">=9.0.0".into();
    fs::write(
        dir.path()
            .join("plugins/incompat-plugin/versions/0.1.0/manifest.json"),
        serde_json::to_string_pretty(&incompat).unwrap(),
    )
    .unwrap();

    // Missing binary
    install_mock_plugin(
        dir.path(),
        "missing-binary",
        resident_lazy_hosting(),
        json!({}),
        None,
    );
    fs::remove_file(
        dir.path()
            .join("plugins/missing-binary/versions/0.1.0")
            .join(current_target_binary_rel()),
    )
    .unwrap();

    // Corrupt config.json
    install_mock_plugin(
        dir.path(),
        "corrupt-config",
        resident_lazy_hosting(),
        json!({}),
        None,
    );
    fs::write(
        dir.path()
            .join("plugins/corrupt-config/versions/0.1.0/config.json"),
        "[not-an-object]",
    )
    .unwrap();

    // Corrupt state.json (must isolate WITHOUT overwriting original corrupt bytes)
    install_mock_plugin(
        dir.path(),
        "corrupt-state",
        resident_lazy_hosting(),
        json!({}),
        None,
    );
    let corrupt_state_path = dir.path().join("plugins-data/corrupt-state/state.json");
    fs::create_dir_all(corrupt_state_path.parent().unwrap()).unwrap();
    fs::write(&corrupt_state_path, "{broken-state").unwrap();

    let host = PluginHost::new(
        dir.path().to_path_buf(),
        "0.2.0".into(),
        Duration::from_secs(15),
        Duration::from_secs(5),
    )
    .unwrap();

    let plugins = host.list_plugins();
    assert_eq!(plugins.len(), 7);

    let healthy = host.get_plugin("healthy-lazy").unwrap();
    assert_eq!(healthy.health, PluginHealth::Ready);
    assert!(healthy.enabled);

    for broken_id in [
        "corrupt-current",
        "corrupt-manifest",
        "incompat-plugin",
        "missing-binary",
        "corrupt-config",
        "corrupt-state",
    ] {
        let summary = host.get_plugin(broken_id).unwrap();
        assert!(
            matches!(summary.health, PluginHealth::Unavailable { ref reason } if !reason.is_empty()),
            "expected {broken_id} to be Unavailable, got {:?}",
            summary.health
        );
        assert!(matches!(
            host.ensure_process(broken_id).await,
            Err(PluginHostError::Unavailable { .. })
        ));
    }
    assert_eq!(
        fs::read_to_string(&corrupt_state_path).unwrap(),
        "{broken-state"
    );

    // Healthy plugin still starts cleanly despite 5 broken siblings.
    let (proc_handle, _, _) = host.ensure_process("healthy-lazy").await.unwrap();
    assert!(proc_handle.is_alive());
    host.shutdown_all().await;
}

#[tokio::test]
async fn host_boot_lazy_restart_on_failure_and_ephemeral_isolation() {
    let dir = tempdir().unwrap();
    install_mock_plugin(
        dir.path(),
        "resident-boot",
        resident_boot_hosting(),
        json!({}),
        None,
    );
    install_mock_plugin(
        dir.path(),
        "resident-lazy",
        resident_lazy_hosting(),
        json!({}),
        None,
    );
    install_mock_plugin(
        dir.path(),
        "ephemeral-lazy",
        ephemeral_hosting(),
        json!({}),
        None,
    );
    install_mock_plugin(
        dir.path(),
        "resident-never",
        HostingSpec {
            resident: true,
            start: StartPolicy::Lazy,
            restart: RestartPolicy::Never,
            stop_timeout_ms: 2_000,
        },
        json!({}),
        None,
    );

    let host = PluginHost::new(
        dir.path().to_path_buf(),
        "0.2.0".into(),
        Duration::from_secs(15),
        Duration::from_secs(5),
    )
    .unwrap();
    host.start_boot_plugins().await;

    let boot_summary = host.get_plugin("resident-boot").unwrap();
    assert!(boot_summary.running);
    assert!(boot_summary.pid.is_some());
    assert!(!host.get_plugin("resident-lazy").unwrap().running);
    assert!(!host.get_plugin("ephemeral-lazy").unwrap().running);

    // Resident lazy: two ensure_process calls share one PID and run migration.
    let (h1, _, _) = host.ensure_process("resident-lazy").await.unwrap();
    let (h2, _, _) = host.ensure_process("resident-lazy").await.unwrap();
    assert_eq!(h1.pid(), h2.pid());
    assert!(
        dir.path()
            .join("plugins-data/resident-lazy/runtime/.mock-migrated")
            .exists()
    );

    // Kill resident-lazy and ensure_process restarts it because restart == OnFailure.
    let old_pid = h1.pid();
    h1.stop_gracefully(Duration::from_secs(2)).await.unwrap();
    assert!(!h1.is_alive());
    let (h3, _, _) = host.ensure_process("resident-lazy").await.unwrap();
    assert!(h3.is_alive());
    assert_ne!(h3.pid(), old_pid);

    // Resident with restart == Never must NOT auto-restart after exit.
    let (rn, _, _) = host.ensure_process("resident-never").await.unwrap();
    rn.stop_gracefully(Duration::from_secs(2)).await.unwrap();
    assert!(matches!(
        host.ensure_process("resident-never").await,
        Err(PluginHostError::Unavailable { .. })
    ));

    // Ephemeral: each ensure_process returns a dedicated process with distinct PID.
    let (e1, _, _) = host.ensure_process("ephemeral-lazy").await.unwrap();
    let (e2, _, _) = host.ensure_process("ephemeral-lazy").await.unwrap();
    assert!(e1.is_alive() && e2.is_alive());
    assert_ne!(e1.pid(), e2.pid());

    host.shutdown_all().await;
    assert!(!host.get_plugin("resident-boot").unwrap().running);
    assert!(!host.get_plugin("resident-lazy").unwrap().running);
    assert!(!e1.is_alive());
    assert!(!e2.is_alive());
}

#[tokio::test]
async fn host_set_enabled_update_user_config_schema_and_probe_options() {
    let dir = tempdir().unwrap();
    let schema = json!({
        "type": "object",
        "required": ["mode"],
        "additionalProperties": false,
        "properties": {
            "mode": { "type": "string", "enum": ["fast", "accurate"] },
            "echoConfig": { "type": "boolean" }
        }
    });
    install_mock_plugin(
        dir.path(),
        "cfg-boot",
        resident_boot_hosting(),
        json!({ "mode": "fast", "echoConfig": true }),
        Some(schema),
    );

    let host = PluginHost::new(
        dir.path().to_path_buf(),
        "0.2.0".into(),
        Duration::from_secs(15),
        Duration::from_secs(5),
    )
    .unwrap();
    host.start_boot_plugins().await;

    let initial_pid = host.get_plugin("cfg-boot").unwrap().pid.unwrap();

    // Invalid config must fail BEFORE persisting state.json and WITHOUT restarting process.
    let bad = BTreeMap::from([("mode".into(), json!("turbo"))]);
    assert!(matches!(
        host.update_user_config("cfg-boot", bad).await,
        Err(PluginHostError::Manifest { .. })
    ));
    assert!(!dir.path().join("plugins-data/cfg-boot/state.json").exists());
    assert_eq!(host.get_plugin("cfg-boot").unwrap().pid, Some(initial_pid));

    // Valid config persists state.json and restarts running resident process.
    let good = BTreeMap::from([
        ("mode".into(), json!("accurate")),
        ("echoConfig".into(), json!(true)),
    ]);
    let updated = host
        .update_user_config("cfg-boot", good.clone())
        .await
        .unwrap();
    assert!(updated.running);
    assert_ne!(updated.pid, Some(initial_pid));
    assert_eq!(updated.user_config, good);
    assert!(dir.path().join("plugins-data/cfg-boot/state.json").exists());

    // Probe options converts WireOptionDescriptor -> domain OptionDescriptor.
    let options = host
        .probe_plugin_options("cfg-boot", Some(dir.path().to_string_lossy().to_string()))
        .await
        .unwrap();
    let model_opt = options.iter().find(|o| o.id == "model").unwrap();
    assert_eq!(model_opt.category, OptionCategory::Model);
    assert_eq!(model_opt.option_type, OptionType::Select);

    // Disable stops resident process and blocks ensure_process.
    let disabled = host.set_enabled("cfg-boot", false).await.unwrap();
    assert!(!disabled.enabled);
    assert!(!disabled.running);
    assert_eq!(disabled.health, PluginHealth::Disabled);
    assert!(matches!(
        host.ensure_process("cfg-boot").await,
        Err(PluginHostError::Disabled(_))
    ));

    // Re-enabling a Boot plugin restarts it automatically.
    let enabled = host.set_enabled("cfg-boot", true).await.unwrap();
    assert!(enabled.enabled);
    assert!(enabled.running);
    assert_eq!(enabled.health, PluginHealth::Ready);

    host.shutdown_all().await;
}

#[tokio::test]
async fn host_maintenance_lock_drain_reload_and_remove_coordination() {
    let dir = tempdir().unwrap();
    install_mock_plugin(
        dir.path(),
        "maint-plugin",
        resident_lazy_hosting(),
        json!({}),
        None,
    );
    let host = PluginHost::new(
        dir.path().to_path_buf(),
        "0.2.0".into(),
        Duration::from_secs(15),
        Duration::from_secs(5),
    )
    .unwrap();

    let (handle, _, _) = host.ensure_process("maint-plugin").await.unwrap();
    assert!(handle.is_alive());

    let guard = host.acquire_maintenance_lock("maint-plugin").unwrap();
    assert!(matches!(
        host.acquire_maintenance_lock("maint-plugin"),
        Err(PluginHostError::UnderMaintenance(_))
    ));
    assert!(matches!(
        host.ensure_process("maint-plugin").await,
        Err(PluginHostError::UnderMaintenance(_))
    ));

    host.drain_and_stop_plugin("maint-plugin").await.unwrap();
    assert!(!handle.is_alive());
    assert!(!host.get_plugin("maint-plugin").unwrap().running);

    drop(guard);
    let reloaded = host.reload_plugin("maint-plugin").await.unwrap();
    assert_eq!(reloaded.health, PluginHealth::Ready);
    let (h2, _, _) = host.ensure_process("maint-plugin").await.unwrap();
    assert!(h2.is_alive());

    host.remove_plugin_state("maint-plugin").await.unwrap();
    assert!(!h2.is_alive());
    assert!(host.get_plugin("maint-plugin").is_none());
}

// =========================================================================
// 3. Driver Layer: Multimodal, Capabilities, Resume, Steer, Cancel, Perm, Form
// =========================================================================

#[tokio::test]
async fn driver_multimodal_streaming_and_resident_process_stays_alive_on_close() {
    let dir = tempdir().unwrap();
    install_mock_plugin(
        dir.path(),
        "mock-full",
        resident_lazy_hosting(),
        json!({}),
        None,
    );
    let host = PluginHost::new(
        dir.path().to_path_buf(),
        "0.2.0".into(),
        Duration::from_secs(15),
        Duration::from_secs(5),
    )
    .unwrap();
    let driver = PluginAgentDriver::new(host.clone());

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (sig_tx, mut sig_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(driver.spawn(
        default_launch_cfg("sess-mm", "mock-full", dir.path()),
        cmd_rx,
        sig_tx,
    ));

    let ready = recv_signal(&mut sig_rx).await;
    let resident_pid = match ready {
        DriverSignal::Ready {
            external_session_id,
            pid,
            plugin_version,
            options,
        } => {
            assert_eq!(external_session_id.as_deref(), Some("ext-sess-mm"));
            assert_eq!(plugin_version.as_deref(), Some("0.1.0"));
            assert!(options.iter().any(|o| o.id == "model"));
            pid.unwrap()
        }
        other => panic!("expected Ready, got {other:?}"),
    };

    let png_bytes = vec![0x89, b'P', b'N', b'G', 1, 2, 3, 4];
    cmd_tx
        .send(DriverCommand::Prompt {
            turn: 1,
            blocks: vec![
                DriverContentBlock::Text {
                    text: "inspect attachment".into(),
                },
                DriverContentBlock::Image {
                    mime_type: "image/png".into(),
                    data_base64: BASE64.encode(&png_bytes),
                    filename: Some("shot.png".into()),
                },
                DriverContentBlock::Resource {
                    uri: "file:///workspace/README.md".into(),
                    mime_type: Some("text/markdown".into()),
                    text: Some("# demo".into()),
                },
            ],
        })
        .unwrap();

    let signals = collect_until_turn_completed(&mut sig_rx, 1).await;
    assert!(signals.iter().any(|s| matches!(
        s,
        DriverSignal::Event {
            body: EventBody::ThoughtDelta { .. },
            ..
        }
    )));
    assert!(signals.iter().any(|s| matches!(
        s,
        DriverSignal::Event {
            body: EventBody::Plan { .. },
            ..
        }
    )));
    assert!(signals.iter().any(|s| matches!(
        s,
        DriverSignal::Event {
            body: EventBody::ToolStarted { .. },
            ..
        }
    )));
    assert!(signals.iter().any(|s| matches!(
        s,
        DriverSignal::Event {
            body: EventBody::ToolUpdated { .. },
            ..
        }
    )));
    assert!(signals.iter().any(|s| matches!(
        s,
        DriverSignal::Event {
            body: EventBody::ToolFinished { .. },
            ..
        }
    )));
    assert!(signals.iter().any(|s| matches!(
        s,
        DriverSignal::Event {
            body: EventBody::Usage(_),
            ..
        }
    )));
    assert!(signals.iter().any(|s| matches!(
        s,
        DriverSignal::Event {
            body: EventBody::TurnFinished {
                stop_reason: StopReason::EndTurn,
                ..
            },
            ..
        }
    )));

    let text = joined_message_deltas(&signals);
    assert!(text.contains("inspect attachment"), "text={text}");
    assert!(text.contains("image/png"), "text={text}");
    assert!(text.contains("8"), "expected byte count in text={text}");
    assert!(text.contains("file:///workspace/README.md"), "text={text}");

    cmd_tx.send(DriverCommand::Close).unwrap();
    let exited = recv_signal(&mut sig_rx).await;
    assert!(matches!(
        exited,
        DriverSignal::Exited {
            is_error: false,
            ..
        }
    ));
    task.await.unwrap().unwrap();

    // Resident process MUST still be alive for future sessions with same PID.
    let summary = host.get_plugin("mock-full").unwrap();
    assert!(summary.running);
    assert_eq!(summary.pid, Some(resident_pid));

    host.shutdown_all().await;
}

#[tokio::test]
async fn driver_enforces_capabilities_fail_fast_before_wire() {
    let dir = tempdir().unwrap();
    install_mock_plugin(
        dir.path(),
        "limited-plugin",
        resident_lazy_hosting(),
        json!({
            "capabilities": {
                "resume": false,
                "multimodalImage": false,
                "steering": false
            }
        }),
        None,
    );
    let host = PluginHost::new(
        dir.path().to_path_buf(),
        "0.2.0".into(),
        Duration::from_secs(15),
        Duration::from_secs(5),
    )
    .unwrap();
    let driver = PluginAgentDriver::new(host.clone());

    // 1) Resume rejected with UnsupportedCapability BEFORE session_open.
    let mut resume_cfg = default_launch_cfg("sess-res", "limited-plugin", dir.path());
    resume_cfg.resume = true;
    resume_cfg.external_session_id = Some("ext-old".into());
    let (_tx, rx) = mpsc::unbounded_channel();
    let (sig_tx, _sig_rx) = mpsc::unbounded_channel();
    let res = driver.spawn(resume_cfg, rx, sig_tx).await;
    assert!(matches!(res, Err(DriverError::UnsupportedCapability(_))));

    // 2) Open normal session, then test Steer & Image Prompt capability gates.
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (sig_tx, mut sig_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(driver.spawn(
        default_launch_cfg("sess-cap", "limited-plugin", dir.path()),
        cmd_rx,
        sig_tx,
    ));
    let _ = recv_signal(&mut sig_rx).await; // Ready

    let (steer_tx, steer_rx) = oneshot::channel();
    cmd_tx
        .send(DriverCommand::Steer {
            turn: 1,
            blocks: vec![DriverContentBlock::Text {
                text: "nudge".into(),
            }],
            reply: steer_tx,
        })
        .unwrap();
    let steer_res = steer_rx.await.unwrap();
    assert!(matches!(
        steer_res,
        Err(DriverError::UnsupportedCapability(_))
    ));

    // Image block in Prompt fails fast with TurnFailed mentioning unsupported capability,
    // without killing the session.
    cmd_tx
        .send(DriverCommand::Prompt {
            turn: 1,
            blocks: vec![DriverContentBlock::Image {
                mime_type: "image/png".into(),
                data_base64: BASE64.encode(b"img"),
                filename: None,
            }],
        })
        .unwrap();
    let signals = collect_until_turn_completed(&mut sig_rx, 1).await;
    assert!(signals.iter().any(|s| matches!(
        s,
        DriverSignal::Event {
            body: EventBody::TurnFailed { error, .. },
            ..
        } if error.to_lowercase().contains("unsupported")
    )));

    // Subsequent text-only prompt still succeeds cleanly!
    cmd_tx
        .send(DriverCommand::Prompt {
            turn: 2,
            blocks: vec![DriverContentBlock::Text {
                text: "text still works".into(),
            }],
        })
        .unwrap();
    let signals2 = collect_until_turn_completed(&mut sig_rx, 2).await;
    assert!(joined_message_deltas(&signals2).contains("text still works"));

    cmd_tx.send(DriverCommand::Close).unwrap();
    task.await.unwrap().unwrap();
    host.shutdown_all().await;
}

#[tokio::test]
async fn driver_resume_valid_and_missing_external_session() {
    let dir = tempdir().unwrap();
    install_mock_plugin(
        dir.path(),
        "resume-plugin",
        resident_lazy_hosting(),
        json!({}),
        None,
    );
    let host = PluginHost::new(
        dir.path().to_path_buf(),
        "0.2.0".into(),
        Duration::from_secs(15),
        Duration::from_secs(5),
    )
    .unwrap();
    let driver = PluginAgentDriver::new(host.clone());

    let mut ok_cfg = default_launch_cfg("sess-r1", "resume-plugin", dir.path());
    ok_cfg.resume = true;
    ok_cfg.external_session_id = Some("ext-history-99".into());
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (sig_tx, mut sig_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(driver.spawn(ok_cfg, cmd_rx, sig_tx));
    match recv_signal(&mut sig_rx).await {
        DriverSignal::Ready {
            external_session_id,
            ..
        } => assert_eq!(external_session_id.as_deref(), Some("ext-history-99")),
        other => panic!("expected Ready, got {other:?}"),
    }
    cmd_tx.send(DriverCommand::Close).unwrap();
    task.await.unwrap().unwrap();

    // Missing external session id rejected by plugin.
    let mut bad_cfg = default_launch_cfg("sess-r2", "resume-plugin", dir.path());
    bad_cfg.resume = true;
    bad_cfg.external_session_id = Some("missing-404".into());
    let (_tx, rx) = mpsc::unbounded_channel();
    let (sig_tx, _sig_rx) = mpsc::unbounded_channel();
    let err = driver.spawn(bad_cfg, rx, sig_tx).await.unwrap_err();
    assert!(matches!(err, DriverError::Protocol(_)));

    host.shutdown_all().await;
}

#[tokio::test]
async fn driver_slow_steer_injects_and_cancel_aborts_turn() {
    let dir = tempdir().unwrap();
    install_mock_plugin(
        dir.path(),
        "steer-plugin",
        resident_lazy_hosting(),
        json!({}),
        None,
    );
    let host = PluginHost::new(
        dir.path().to_path_buf(),
        "0.2.0".into(),
        Duration::from_secs(15),
        Duration::from_secs(5),
    )
    .unwrap();
    let driver = PluginAgentDriver::new(host.clone());

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (sig_tx, mut sig_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(driver.spawn(
        default_launch_cfg("sess-steer", "steer-plugin", dir.path()),
        cmd_rx,
        sig_tx,
    ));
    let _ = recv_signal(&mut sig_rx).await; // Ready

    // Turn 1: SLOW_STEER + Steer injection
    cmd_tx
        .send(DriverCommand::Prompt {
            turn: 1,
            blocks: vec![DriverContentBlock::Text {
                text: "SLOW_STEER initial task".into(),
            }],
        })
        .unwrap();

    // Wait for initial streaming delta before steering.
    let mut pre_signals = Vec::new();
    loop {
        let sig = recv_signal(&mut sig_rx).await;
        let saw_start = matches!(
            &sig,
            DriverSignal::Event {
                body: EventBody::MessageDelta { text },
                ..
            } if text.contains("slow-start")
        );
        pre_signals.push(sig);
        if saw_start {
            break;
        }
    }

    let (steer_tx, steer_rx) = oneshot::channel();
    cmd_tx
        .send(DriverCommand::Steer {
            turn: 1,
            blocks: vec![DriverContentBlock::Text {
                text: "switch to plan B".into(),
            }],
            reply: steer_tx,
        })
        .unwrap();
    let (outcome, _reason) = steer_rx.await.unwrap().unwrap();
    assert_eq!(outcome, SteerOutcome::Injected);

    let rest = collect_until_turn_completed(&mut sig_rx, 1).await;
    pre_signals.extend(rest);
    let reply = joined_message_deltas(&pre_signals);
    assert!(reply.contains("switch to plan B"), "reply={reply}");

    // Turn 2: SLOW_STEER + Cancel
    cmd_tx
        .send(DriverCommand::Prompt {
            turn: 2,
            blocks: vec![DriverContentBlock::Text {
                text: "SLOW_STEER cancel me".into(),
            }],
        })
        .unwrap();
    loop {
        let sig = recv_signal(&mut sig_rx).await;
        if matches!(
            &sig,
            DriverSignal::Event {
                body: EventBody::MessageDelta { text },
                ..
            } if text.contains("slow-start")
        ) {
            break;
        }
    }
    cmd_tx.send(DriverCommand::Cancel).unwrap();
    let cancel_signals = collect_until_turn_completed(&mut sig_rx, 2).await;
    assert!(cancel_signals.iter().any(|s| matches!(
        s,
        DriverSignal::Event {
            body: EventBody::TurnFinished {
                stop_reason: StopReason::Cancelled,
                ..
            },
            ..
        }
    )));

    cmd_tx.send(DriverCommand::Close).unwrap();
    task.await.unwrap().unwrap();
    host.shutdown_all().await;
}

#[tokio::test]
async fn driver_permission_policies_and_timeout_auto_deny() {
    let dir = tempdir().unwrap();
    install_mock_plugin(
        dir.path(),
        "perm-plugin",
        resident_lazy_hosting(),
        json!({}),
        None,
    );
    let host = PluginHost::new(
        dir.path().to_path_buf(),
        "0.2.0".into(),
        Duration::from_secs(15),
        Duration::from_secs(5),
    )
    .unwrap();
    let driver = PluginAgentDriver::new(host.clone());

    // 1) AutoApprove
    let mut cfg = default_launch_cfg("sess-p-auto", "perm-plugin", dir.path());
    cfg.permission_policy = PermissionPolicy::AutoApprove;
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (sig_tx, mut sig_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(driver.spawn(cfg, cmd_rx, sig_tx));
    let _ = recv_signal(&mut sig_rx).await;
    cmd_tx
        .send(DriverCommand::Prompt {
            turn: 1,
            blocks: vec![DriverContentBlock::Text {
                text: "ASK_PERMISSION".into(),
            }],
        })
        .unwrap();
    let sigs = collect_until_turn_completed(&mut sig_rx, 1).await;
    assert!(joined_message_deltas(&sigs).contains("permission=allowed"));
    cmd_tx.send(DriverCommand::Close).unwrap();
    task.await.unwrap().unwrap();

    // 2) AutoDeny
    let mut cfg = default_launch_cfg("sess-p-deny", "perm-plugin", dir.path());
    cfg.permission_policy = PermissionPolicy::AutoDeny;
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (sig_tx, mut sig_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(driver.spawn(cfg, cmd_rx, sig_tx));
    let _ = recv_signal(&mut sig_rx).await;
    cmd_tx
        .send(DriverCommand::Prompt {
            turn: 1,
            blocks: vec![DriverContentBlock::Text {
                text: "ASK_PERMISSION".into(),
            }],
        })
        .unwrap();
    let sigs = collect_until_turn_completed(&mut sig_rx, 1).await;
    assert!(joined_message_deltas(&sigs).contains("permission=denied"));
    cmd_tx.send(DriverCommand::Close).unwrap();
    task.await.unwrap().unwrap();

    // 3) AutoApproveReads: auto-approves READ_ONLY, prompts Manual for execute
    let mut cfg = default_launch_cfg("sess-p-reads", "perm-plugin", dir.path());
    cfg.permission_policy = PermissionPolicy::AutoApproveReads;
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (sig_tx, mut sig_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(driver.spawn(cfg, cmd_rx, sig_tx));
    let _ = recv_signal(&mut sig_rx).await;
    cmd_tx
        .send(DriverCommand::Prompt {
            turn: 1,
            blocks: vec![DriverContentBlock::Text {
                text: "ASK_PERMISSION READ_ONLY".into(),
            }],
        })
        .unwrap();
    let sigs = collect_until_turn_completed(&mut sig_rx, 1).await;
    assert!(joined_message_deltas(&sigs).contains("permission=allowed"));
    assert!(
        !sigs
            .iter()
            .any(|s| matches!(s, DriverSignal::PermissionPending(_)))
    );

    cmd_tx
        .send(DriverCommand::Prompt {
            turn: 2,
            blocks: vec![DriverContentBlock::Text {
                text: "ASK_PERMISSION".into(),
            }],
        })
        .unwrap();
    let req_id = loop {
        if let DriverSignal::PermissionPending(info) = recv_signal(&mut sig_rx).await {
            break info.request_id;
        }
    };
    let (ans_tx, ans_rx) = oneshot::channel();
    cmd_tx
        .send(DriverCommand::AnswerPermission {
            request_id: req_id.clone(),
            decision: PermissionDecision {
                option_id: Some("allow_once".into()),
                allow: true,
                reason: Some("ok".into()),
            },
            reply: ans_tx,
        })
        .unwrap();
    ans_rx.await.unwrap().unwrap();
    let sigs2 = collect_until_turn_completed(&mut sig_rx, 2).await;
    assert!(sigs2.iter().any(|s| matches!(
        s,
        DriverSignal::PermissionResolved { request_id } if request_id == &req_id
    )));
    assert!(joined_message_deltas(&sigs2).contains("permission=allowed"));
    cmd_tx.send(DriverCommand::Close).unwrap();
    task.await.unwrap().unwrap();

    // 4) Manual timeout -> auto-deny after 1s
    let mut cfg = default_launch_cfg("sess-p-timeout", "perm-plugin", dir.path());
    cfg.permission_policy = PermissionPolicy::Manual;
    cfg.permission_timeout_secs = 1;
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (sig_tx, mut sig_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(driver.spawn(cfg, cmd_rx, sig_tx));
    let _ = recv_signal(&mut sig_rx).await;
    cmd_tx
        .send(DriverCommand::Prompt {
            turn: 1,
            blocks: vec![DriverContentBlock::Text {
                text: "ASK_PERMISSION".into(),
            }],
        })
        .unwrap();
    let sigs = collect_until_turn_completed(&mut sig_rx, 1).await;
    assert!(sigs.iter().any(|s| matches!(
        s,
        DriverSignal::Event {
            body: EventBody::PermissionAnswered { allow: false, by, .. },
            ..
        } if by == "timeout"
    )));
    assert!(joined_message_deltas(&sigs).contains("permission=denied"));
    cmd_tx.send(DriverCommand::Close).unwrap();
    task.await.unwrap().unwrap();

    host.shutdown_all().await;
}

#[tokio::test]
async fn driver_elicitation_validation_submit_and_timeout_cancel() {
    let dir = tempdir().unwrap();
    install_mock_plugin(
        dir.path(),
        "form-plugin",
        resident_lazy_hosting(),
        json!({}),
        None,
    );
    let host = PluginHost::new(
        dir.path().to_path_buf(),
        "0.2.0".into(),
        Duration::from_secs(15),
        Duration::from_secs(5),
    )
    .unwrap();
    let driver = PluginAgentDriver::new(host.clone());

    let mut cfg = default_launch_cfg("sess-form", "form-plugin", dir.path());
    cfg.elicitation_timeout_secs = 1;
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (sig_tx, mut sig_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(driver.spawn(cfg, cmd_rx, sig_tx));
    let _ = recv_signal(&mut sig_rx).await;

    // Turn 1: ASK_FORM -> invalid submission rejected, then valid submission accepted.
    cmd_tx
        .send(DriverCommand::Prompt {
            turn: 1,
            blocks: vec![DriverContentBlock::Text {
                text: "ASK_FORM".into(),
            }],
        })
        .unwrap();
    let pending = loop {
        if let DriverSignal::ElicitationPending(info) = recv_signal(&mut sig_rx).await {
            break info;
        }
    };
    assert_eq!(pending.fields.len(), 3);

    // Invalid (missing required project_name)
    let (bad_tx, bad_rx) = oneshot::channel();
    cmd_tx
        .send(DriverCommand::AnswerElicitation {
            request_id: pending.request_id.clone(),
            submission: eucli_agent_scheduler::event::ElicitationSubmission {
                status: ElicitationStatus::Submitted,
                answers: BTreeMap::from([("env".into(), json!("prod"))]),
            },
            reply: bad_tx,
        })
        .unwrap();
    assert!(matches!(
        bad_rx.await.unwrap(),
        Err(DriverError::InvalidState(_))
    ));

    // Valid submission
    let (ok_tx, ok_rx) = oneshot::channel();
    cmd_tx
        .send(DriverCommand::AnswerElicitation {
            request_id: pending.request_id.clone(),
            submission: eucli_agent_scheduler::event::ElicitationSubmission {
                status: ElicitationStatus::Submitted,
                answers: BTreeMap::from([
                    ("project_name".into(), json!("eucli")),
                    ("env".into(), json!("prod")),
                    ("confirm".into(), json!(true)),
                ]),
            },
            reply: ok_tx,
        })
        .unwrap();
    ok_rx.await.unwrap().unwrap();
    let sigs1 = collect_until_turn_completed(&mut sig_rx, 1).await;
    assert!(sigs1.iter().any(|s| matches!(
        s,
        DriverSignal::ElicitationResolved { request_id } if request_id == &pending.request_id
    )));
    let text1 = joined_message_deltas(&sigs1);
    assert!(
        text1.contains("eucli") && text1.contains("prod"),
        "text1={text1}"
    );

    // Turn 2: ASK_FORM -> unanswered -> expires in 1s -> auto-cancelled
    cmd_tx
        .send(DriverCommand::Prompt {
            turn: 2,
            blocks: vec![DriverContentBlock::Text {
                text: "ASK_FORM".into(),
            }],
        })
        .unwrap();
    let sigs2 = collect_until_turn_completed(&mut sig_rx, 2).await;
    assert!(sigs2.iter().any(|s| matches!(
        s,
        DriverSignal::Event {
            body: EventBody::ElicitationResolved {
                status: ElicitationStatus::Cancelled,
                ..
            },
            ..
        }
    )));
    assert!(joined_message_deltas(&sigs2).contains("form=cancelled"));

    cmd_tx.send(DriverCommand::Close).unwrap();
    task.await.unwrap().unwrap();
    host.shutdown_all().await;
}

#[tokio::test]
async fn driver_fail_turn_crash_and_ephemeral_cleanup() {
    let dir = tempdir().unwrap();
    install_mock_plugin(
        dir.path(),
        "ephem-plugin",
        ephemeral_hosting(),
        json!({}),
        None,
    );
    let host = PluginHost::new(
        dir.path().to_path_buf(),
        "0.2.0".into(),
        Duration::from_secs(15),
        Duration::from_secs(5),
    )
    .unwrap();
    let driver = PluginAgentDriver::new(host.clone());

    // 1) FAIL_TURN + clean ephemeral Close
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (sig_tx, mut sig_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(driver.spawn(
        default_launch_cfg("sess-fail", "ephem-plugin", dir.path()),
        cmd_rx,
        sig_tx,
    ));
    let _ = recv_signal(&mut sig_rx).await;

    cmd_tx
        .send(DriverCommand::Prompt {
            turn: 1,
            blocks: vec![DriverContentBlock::Text {
                text: "FAIL_TURN".into(),
            }],
        })
        .unwrap();
    let sigs = collect_until_turn_completed(&mut sig_rx, 1).await;
    assert!(sigs.iter().any(|s| matches!(
        s,
        DriverSignal::Event {
            body: EventBody::TurnFailed { .. },
            ..
        }
    )));

    cmd_tx.send(DriverCommand::Close).unwrap();
    let exited = recv_signal(&mut sig_rx).await;
    assert!(matches!(
        exited,
        DriverSignal::Exited {
            is_error: false,
            ..
        }
    ));
    task.await.unwrap().unwrap();
    assert!(!host.get_plugin("ephem-plugin").unwrap().running);

    // 2) CRASH -> plugin exits non-zero -> DriverSignal::Exited { is_error: true }
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (sig_tx, mut sig_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(driver.spawn(
        default_launch_cfg("sess-crash", "ephem-plugin", dir.path()),
        cmd_rx,
        sig_tx,
    ));
    let _ = recv_signal(&mut sig_rx).await;

    cmd_tx
        .send(DriverCommand::Prompt {
            turn: 1,
            blocks: vec![DriverContentBlock::Text {
                text: "CRASH".into(),
            }],
        })
        .unwrap();
    let exited = loop {
        let sig = recv_signal(&mut sig_rx).await;
        if let DriverSignal::Exited { is_error, reason } = sig {
            break (is_error, reason);
        }
    };
    assert!(exited.0, "expected is_error=true on crash: {:?}", exited);
    assert!(task.await.unwrap().is_err());

    host.shutdown_all().await;
}
