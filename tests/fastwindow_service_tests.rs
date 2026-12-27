use std::fs;
use std::io::{BufRead, BufReader};
use std::net::TcpListener as StdTcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use reqwest::Client;
use serde_json::Value;
use tempfile::tempdir;

const SERVER_BIN: &str = env!("CARGO_BIN_EXE_eucli-agent-scheduler");
const READY_WAIT_TIMEOUT: Duration = Duration::from_secs(15);

struct ChildGuard(Child);

impl ChildGuard {
    fn kill_and_wait(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_and_wait();
    }
}

fn free_local_port() -> u16 {
    let listener = StdTcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().unwrap().port()
}

fn spawn_server_with_env(envs: &[(&str, String)]) -> (ChildGuard, mpsc::Receiver<String>) {
    let mut cmd = Command::new(SERVER_BIN);
    cmd.env_remove("EUCLI_AGENT_SCHEDULER_HOST")
        .env_remove("EUCLI_AGENT_SCHEDULER_PORT")
        .env_remove("EUCLI_AGENT_SCHEDULER_DATA_DIR")
        .env_remove("EUCLI_AGENT_SCHEDULER_API_KEY")
        .env_remove("EUCLI_AGENT_SCHEDULER_INSTANCE_SUFFIX")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn eucli-agent-scheduler binary");
    let stdout = child.stdout.take().expect("capture stdout");
    let stderr = child.stderr.take().expect("capture stderr");
    let (tx, rx) = mpsc::channel::<String>();

    for stream in [
        Box::new(BufReader::new(stdout)) as Box<dyn BufRead + Send>,
        Box::new(BufReader::new(stderr)) as Box<dyn BufRead + Send>,
    ] {
        let tx = tx.clone();
        std::thread::spawn(move || {
            for line in stream.lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
    }

    (ChildGuard(child), rx)
}

fn wait_for_ready_line(rx: &mpsc::Receiver<String>, marker: &str) -> Result<String, Vec<String>> {
    let deadline = Instant::now() + READY_WAIT_TIMEOUT;
    let mut seen = Vec::new();
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(remaining.min(Duration::from_millis(200))) {
            Ok(line) => {
                let matched = line.contains(marker);
                seen.push(line.clone());
                if matched {
                    return Ok(line);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    Err(seen)
}

fn read_manifest(rel: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    let raw = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

#[test]
fn manifests_declare_fastwindow_service_app_and_cli_with_cargo_ssot() {
    let fw = read_manifest("fw-app.json");
    assert_eq!(fw["type"], "service-app");
    assert_eq!(fw["id"], "eucli-agent-scheduler");
    assert_eq!(fw["versionSource"], "Cargo.toml");
    assert_eq!(
        fw["package"]["windowsExecutable"],
        "eucli-agent-scheduler.exe"
    );
    let icon_rel = fw["package"]["icon"].as_str().expect("package.icon string");
    let icon_path = Path::new(env!("CARGO_MANIFEST_DIR")).join(icon_rel);
    let icon_svg = fs::read_to_string(&icon_path).expect("read package icon");
    assert!(icon_svg.contains("<svg"), "icon must be valid SVG");
    assert_eq!(fw["service"]["ready"]["type"], "log");
    assert_eq!(fw["service"]["ready"]["match"], "is ready");
    assert_eq!(fw["service"]["stop"]["type"], "terminate");
    assert_eq!(fw["commands"].as_array().map(Vec::len), Some(0));

    let cli = read_manifest(".eucli-cli-release/eucli-cli.json");
    assert_eq!(cli["id"], "eucli-as");
    assert_eq!(cli["versionSource"], "Cargo.toml");
    assert_eq!(cli["package"]["windowsExecutable"], "eucli-as.exe");
    assert_eq!(cli["package"]["linuxExecutable"], "eucli-as");
    assert_eq!(
        cli["verify"]["versionArgs"],
        serde_json::json!(["--version"])
    );
}

#[test]
fn server_binary_prints_version_and_exits_zero() {
    let out = Command::new(SERVER_BIN)
        .arg("--version")
        .output()
        .expect("run --version");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    let expected = format!("eucli-agent-scheduler {}", env!("CARGO_PKG_VERSION"));
    assert_eq!(stdout.trim(), expected);
}

#[tokio::test]
async fn server_emits_fastwindow_ready_signal_and_honors_service_profile_edits() {
    let fw = read_manifest("fw-app.json");
    let ready_marker = fw["service"]["ready"]["match"]
        .as_str()
        .unwrap()
        .to_string();

    let tmp = tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let initial_port = free_local_port();

    // 1. Cold start bootstraps canonical FastWindow service-profile.json {"port", "key"}.
    let (mut child, rx) = spawn_server_with_env(&[
        (
            "EUCLI_AGENT_SCHEDULER_DATA_DIR",
            data_dir.to_string_lossy().into_owned(),
        ),
        ("EUCLI_AGENT_SCHEDULER_PORT", initial_port.to_string()),
    ]);

    let ready_line = wait_for_ready_line(&rx, &ready_marker).unwrap_or_else(|lines| {
        panic!(
            "server did not emit ready marker {ready_marker:?}; output:\n{}",
            lines.join("\n")
        )
    });
    assert!(ready_line.contains(&format!("http://127.0.0.1:{initial_port}")));

    let profile_path = data_dir.join("service-profile.json");
    let profile: Value =
        serde_json::from_str(&fs::read_to_string(&profile_path).expect("read service-profile"))
            .unwrap();
    assert_eq!(profile["port"], initial_port);
    let generated_key = profile["key"].as_str().expect("canonical key").to_string();
    assert_eq!(generated_key.len(), 64);
    assert!(profile.get("api_key").is_none());

    let client = Client::new();
    let health = client
        .get(format!("http://127.0.0.1:{initial_port}/health"))
        .send()
        .await
        .expect("GET /health");
    assert_eq!(health.status(), 200);

    let plugins = client
        .get(format!("http://127.0.0.1:{initial_port}/v1/plugins"))
        .bearer_auth(&generated_key)
        .send()
        .await
        .expect("GET /v1/plugins");
    assert_eq!(plugins.status(), 200);

    child.kill_and_wait();

    // 2. Simulate FastWindow UI editing port & key in service-profile.json, then restart WITHOUT port/key env.
    let edited_port = free_local_port();
    let edited_key = ["fastwindow", "edited", "token", "check"].join("-");
    fs::write(
        &profile_path,
        serde_json::json!({ "port": edited_port, "key": &edited_key }).to_string(),
    )
    .unwrap();

    let (mut child2, rx2) = spawn_server_with_env(&[(
        "EUCLI_AGENT_SCHEDULER_DATA_DIR",
        data_dir.to_string_lossy().into_owned(),
    )]);
    let ready_line2 = wait_for_ready_line(&rx2, &ready_marker).unwrap_or_else(|lines| {
        panic!(
            "restarted server did not emit ready marker; output:\n{}",
            lines.join("\n")
        )
    });
    assert!(ready_line2.contains(&format!("http://127.0.0.1:{edited_port}")));

    let auth_ok = client
        .get(format!("http://127.0.0.1:{edited_port}/v1/plugins"))
        .bearer_auth(&edited_key)
        .send()
        .await
        .expect("GET /v1/plugins with edited key");
    assert_eq!(auth_ok.status(), 200);

    let auth_old = client
        .get(format!("http://127.0.0.1:{edited_port}/v1/plugins"))
        .bearer_auth(&generated_key)
        .send()
        .await
        .expect("GET /v1/plugins with old key");
    assert_eq!(auth_old.status(), 401);

    child2.kill_and_wait();
}

#[test]
fn server_port_conflict_and_corrupt_profile_never_emit_ready_signal() {
    // Case A: port already occupied -> must exit non-zero without emitting "is ready".
    let occupied = StdTcpListener::bind("127.0.0.1:0").expect("hold busy port");
    let busy_port = occupied.local_addr().unwrap().port();
    let tmp = tempdir().unwrap();

    let conflict_out = Command::new(SERVER_BIN)
        .env_remove("EUCLI_AGENT_SCHEDULER_API_KEY")
        .env("EUCLI_AGENT_SCHEDULER_DATA_DIR", tmp.path())
        .env("EUCLI_AGENT_SCHEDULER_PORT", busy_port.to_string())
        .output()
        .expect("run server against busy port");
    assert!(!conflict_out.status.success());
    let conflict_combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&conflict_out.stdout),
        String::from_utf8_lossy(&conflict_out.stderr)
    );
    assert!(
        !conflict_combined.contains("is ready"),
        "port-conflict failure must never emit ready marker:\n{conflict_combined}"
    );
    drop(occupied);

    // Case B: corrupt service-profile.json -> must fail fast without overwriting file or emitting "is ready".
    let tmp_bad = tempdir().unwrap();
    let bad_profile_path: PathBuf = tmp_bad.path().join("service-profile.json");
    let bad_content = r#"{"port": 0, "key": ""}"#;
    fs::write(&bad_profile_path, bad_content).unwrap();

    let bad_out = Command::new(SERVER_BIN)
        .env_remove("EUCLI_AGENT_SCHEDULER_PORT")
        .env_remove("EUCLI_AGENT_SCHEDULER_API_KEY")
        .env("EUCLI_AGENT_SCHEDULER_DATA_DIR", tmp_bad.path())
        .output()
        .expect("run server against corrupt profile");
    assert!(!bad_out.status.success());
    let bad_combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&bad_out.stdout),
        String::from_utf8_lossy(&bad_out.stderr)
    );
    assert!(
        !bad_combined.contains("is ready"),
        "corrupt profile must never emit ready marker:\n{bad_combined}"
    );
    assert_eq!(fs::read_to_string(&bad_profile_path).unwrap(), bad_content);
}
