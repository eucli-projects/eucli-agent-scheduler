#!/usr/bin/env python3
"""eucli-cf contract=3 adapter for eucli-agent-scheduler."""

from __future__ import annotations

import json
import os
import re
import shutil
import socket
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

SUFFIX_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]*$")
IS_WINDOWS = os.name == "nt"
# Formal build targets; every one of them is published to <build_dir>/bin/.
BUILD_BINARIES = ("eucli-agent-scheduler", "eucli-as", "mock_acp_agent")
# Upper bound for a single `eucli-as` smoke invocation.
CLI_SMOKE_TIMEOUT_SECS = 30
# Run-scoped client config used by the `eucli-as` smoke (never the user's own).
CLI_SMOKE_CONFIG = "smoke-client.json"


def emit(payload: dict, code: int) -> None:
    sys.stdout.write(json.dumps(payload, ensure_ascii=False) + "\n")
    sys.stdout.flush()
    raise SystemExit(code)


def ok(data: dict | None = None) -> None:
    out: dict = {"status": "ok"}
    if data is not None:
        out["data"] = data
    emit(out, 0)


def fail(reason: str) -> None:
    emit({"status": "failed", "reason": reason}, 1)


def require_env(name: str) -> str:
    val = os.environ.get(name, "").strip()
    if not val:
        fail(f"缺少必需环境变量 {name}")
    return val


def require_suffix() -> str:
    suffix = require_env("EUCLI_CF_INSTANCE_SUFFIX")
    if not SUFFIX_RE.match(suffix):
        fail(f"实例身份后缀 {suffix!r} 非法，拒绝启动")
    return suffix


def require_port() -> int:
    raw = require_env("EUCLI_CF_PORT_BASE")
    try:
        port = int(raw)
    except ValueError:
        fail(f"端口基址 {raw!r} 非法")
    if port < 1 or port > 65535:
        fail(f"端口基址 {raw!r} 超出范围")
    return port


def exe_name(base: str) -> str:
    return f"{base}.exe" if IS_WINDOWS else base


def cargo_env(deps_store: str, target_dir: Path | None = None) -> dict[str, str]:
    env = os.environ.copy()
    cargo_home = Path(deps_store) / "cargo"
    cargo_home.mkdir(parents=True, exist_ok=True)
    env["CARGO_HOME"] = str(cargo_home)
    if target_dir is not None:
        target_dir.mkdir(parents=True, exist_ok=True)
        env["CARGO_TARGET_DIR"] = str(target_dir)
    return env


def run_cmd(cmd: list[str], cwd: Path, env: dict[str, str]) -> None:
    sys.stderr.write(f"[cf-adapter] ({cwd}) {' '.join(cmd)}\n")
    sys.stderr.flush()
    proc = subprocess.run(cmd, cwd=str(cwd), env=env, stdout=sys.stderr, stderr=sys.stderr)
    if proc.returncode != 0:
        fail(f"命令执行失败 (exit={proc.returncode}): {' '.join(cmd)}")


def bin_dir(build_dir: Path) -> Path:
    return build_dir / "bin"


def bin_path(build_dir: Path) -> Path:
    return bin_dir(build_dir) / exe_name("eucli-agent-scheduler")


def mock_bin_path(build_dir: Path) -> Path:
    return bin_dir(build_dir) / exe_name("mock_acp_agent")


def cli_bin_path(build_dir: Path) -> Path:
    return bin_dir(build_dir) / exe_name("eucli-as")


def pid_path(data_root: Path) -> Path:
    return data_root / "eucli-agent-scheduler.pid"


def probe_health(port: int) -> dict:
    url = f"http://127.0.0.1:{port}/health"
    req = urllib.request.Request(url, method="GET")
    with urllib.request.urlopen(req, timeout=2) as resp:
        if resp.status != 200:
            raise RuntimeError(f"GET /health 返回 {resp.status}")
        return json.loads(resp.read().decode("utf-8"))


def http_get_json(url: str, headers: dict[str, str] | None = None) -> tuple[int, dict]:
    req = urllib.request.Request(url, method="GET", headers=headers or {})
    try:
        with urllib.request.urlopen(req, timeout=3) as resp:
            body = resp.read().decode("utf-8")
            return resp.status, json.loads(body) if body else {}
    except urllib.error.HTTPError as exc:
        body = exc.read().decode("utf-8", errors="replace")
        try:
            parsed = json.loads(body) if body else {}
        except json.JSONDecodeError:
            parsed = {"raw": body}
        return exc.code, parsed


def is_port_open(port: int) -> bool:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.settimeout(0.5)
        return s.connect_ex(("127.0.0.1", port)) == 0


def cmd_deps() -> None:
    worktree = Path(require_env("EUCLI_CF_WORKTREE"))
    deps_dir = Path(require_env("EUCLI_CF_DEPS_DIR"))
    deps_store = require_env("EUCLI_CF_DEPS_STORE")
    deps_dir.mkdir(parents=True, exist_ok=True)
    env = cargo_env(deps_store)
    run_cmd(["cargo", "fetch", "--locked"], worktree, env)
    ok()


def cmd_build() -> None:
    worktree = Path(require_env("EUCLI_CF_WORKTREE"))
    build_dir = Path(require_env("EUCLI_CF_BUILD_DIR"))
    deps_store = require_env("EUCLI_CF_DEPS_STORE")
    target_dir = build_dir / "cargo-target"
    env = cargo_env(deps_store, target_dir)

    build_cmd = ["cargo", "build", "--locked"]
    for binary in BUILD_BINARIES:
        build_cmd += ["--bin", binary]
    run_cmd(build_cmd, worktree, env)

    out_dir = bin_dir(build_dir)
    out_dir.mkdir(parents=True, exist_ok=True)

    copied: dict[str, str] = {}
    for binary in BUILD_BINARIES:
        filename = exe_name(binary)
        src = target_dir / "debug" / filename
        if not src.is_file():
            fail(f"未找到构建产物: {src}")
        dst = out_dir / filename
        shutil.copy2(src, dst)
        copied[binary] = str(dst)

    # `binary` / `mock_agent` / `mock_binary` stay for existing consumers;
    # `cli_binary` and the `binaries` map describe the newly published set.
    ok(
        {
            "binaries": copied,
            "binary": copied["eucli-agent-scheduler"],
            "mock_agent": copied["mock_acp_agent"],
            "mock_binary": copied["mock_acp_agent"],
            "cli_binary": copied["eucli-as"],
        }
    )


def cmd_start() -> None:
    suffix = require_suffix()
    port = require_port()
    build_dir = Path(require_env("EUCLI_CF_BUILD_DIR"))
    data_root = Path(require_env("EUCLI_CF_DATA_ROOT"))

    exe = bin_path(build_dir)
    if not exe.is_file():
        fail(f"正式构建产物不存在: {exe}")

    mock_exe = mock_bin_path(build_dir)
    if not mock_exe.is_file():
        fail(f"mock_acp_agent 构建产物不存在: {mock_exe}")

    data_root.mkdir(parents=True, exist_ok=True)
    log_path = data_root / "eucli-agent-scheduler.log"

    agents_toml_path = data_root / "agents.toml"
    agents_toml_content = (
        "# Auto-generated by cf-adapter for eucli-cf instance isolation\n"
        "[agents.mock-acp]\n"
        'kind = "acp"\n'
        f"command = [{json.dumps(str(mock_exe), ensure_ascii=False)}]\n"
    )
    agents_toml_path.write_text(agents_toml_content, encoding="utf-8")

    creationflags = 0
    if IS_WINDOWS:
        creationflags = (
            getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0)
            | getattr(subprocess, "DETACHED_PROCESS", 0)
            | getattr(subprocess, "CREATE_NO_WINDOW", 0)
        )

    env = os.environ.copy()
    env["EUCLI_AGENT_SCHEDULER_HOST"] = "127.0.0.1"
    env["EUCLI_AGENT_SCHEDULER_PORT"] = str(port)
    env["EUCLI_AGENT_SCHEDULER_DATA_DIR"] = str(data_root)
    env["EUCLI_AGENT_SCHEDULER_INSTANCE_SUFFIX"] = suffix
    if not env.get("EUCLI_AGENT_SCHEDULER_AGENTS_FILE", "").strip():
        env["EUCLI_AGENT_SCHEDULER_AGENTS_FILE"] = str(agents_toml_path)

    with log_path.open("ab") as log_file:
        proc = subprocess.Popen(
            [str(exe)],
            cwd=str(data_root),
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=log_file,
            stderr=log_file,
            close_fds=True,
            creationflags=creationflags,
        )

    pid_path(data_root).write_text(str(proc.pid), encoding="utf-8")
    sys.stderr.write(
        f"[cf-adapter] started eucli-agent-scheduler ({suffix}) pid={proc.pid} port={port}\n"
    )
    ok(
        {
            "pid": proc.pid,
            "port": port,
            "suffix": suffix,
            "log": str(log_path),
            "agents_file": env["EUCLI_AGENT_SCHEDULER_AGENTS_FILE"],
        }
    )


def cmd_health() -> None:
    port = require_port()
    try:
        payload = probe_health(port)
    except Exception as exc:
        fail(f"实例尚未就绪: {exc}")
    if payload.get("status") != "ok":
        fail(f"/health 返回异常: {payload}")
    ok()


def cmd_stop() -> None:
    port = require_port()
    data_root = Path(require_env("EUCLI_CF_DATA_ROOT"))
    pfile = pid_path(data_root)
    if not pfile.is_file():
        ok()

    try:
        pid = int(pfile.read_text(encoding="utf-8").strip())
    except ValueError:
        pfile.unlink(missing_ok=True)
        ok()

    if IS_WINDOWS:
        subprocess.run(
            ["taskkill", "/F", "/T", "/PID", str(pid)],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
    else:
        try:
            os.kill(pid, 15)
        except ProcessLookupError:
            pass

    for _ in range(50):
        if not is_port_open(port):
            pfile.unlink(missing_ok=True)
            ok()
        time.sleep(0.1)

    fail(f"实例 pid={pid} 在超时内未停止（端口 {port} 仍被占用）")


def run_cli_json(cli: Path, args: list[str], cwd: Path) -> dict:
    """Run `eucli-as` and return its single stdout JSON document.

    Diagnostics are forwarded to stderr only, so the adapter's own stdout keeps
    carrying exactly one JSON object.
    """
    cmd = [str(cli), *args]
    sys.stderr.write(f"[cf-adapter] smoke: {' '.join(cmd)}\n")
    sys.stderr.flush()
    try:
        proc = subprocess.run(
            cmd,
            cwd=str(cwd),
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            encoding="utf-8",
            timeout=CLI_SMOKE_TIMEOUT_SECS,
        )
    except subprocess.TimeoutExpired:
        fail(f"eucli-as 冒烟命令超时 ({CLI_SMOKE_TIMEOUT_SECS}s): {' '.join(cmd)}")
    if proc.stderr.strip():
        sys.stderr.write(proc.stderr if proc.stderr.endswith("\n") else proc.stderr + "\n")
        sys.stderr.flush()
    if proc.returncode != 0:
        fail(
            f"eucli-as 冒烟命令失败 (exit={proc.returncode}): {' '.join(cmd)}; "
            f"stdout={proc.stdout.strip()!r}"
        )
    try:
        payload = json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        fail(f"eucli-as 输出不是合法 JSON: {exc}; stdout={proc.stdout!r}")
    if not isinstance(payload, dict):
        fail(f"eucli-as 输出不是 JSON 对象: {payload!r}")
    return payload


def smoke_cli(
    build_dir: Path, data_root: Path, port: int, api_key: str, suffix: str
) -> None:
    """Smoke the running instance through the real `eucli-as` binary.

    `eucli-as` is configured purely explicitly (`--server` / `--key`); a
    run-scoped client config keeps the smoke away from the user's own
    configuration and is removed afterwards to leave the data root clean.
    """
    cli = cli_bin_path(build_dir)
    if not cli.is_file():
        fail(f"eucli-as 构建产物不存在: {cli}")

    smoke_config = data_root / CLI_SMOKE_CONFIG
    smoke_config.write_text("{}\n", encoding="utf-8")
    base_args = [
        "--config",
        str(smoke_config),
        "--server",
        f"http://127.0.0.1:{port}",
    ]
    try:
        health = run_cli_json(cli, [*base_args, "ping"], data_root)
        if health.get("status") != "ok" or health.get("instance_suffix") != suffix:
            fail(f"eucli-as ping 响应不符合预期: {health}")

        listing = run_cli_json(cli, [*base_args, "--key", api_key, "agents"], data_root)
        agents = listing.get("agents")
        if not isinstance(agents, list) or not any(
            isinstance(agent, dict) and agent.get("id") == "mock-acp" for agent in agents
        ):
            fail(f"eucli-as agents 响应未包含 mock-acp: {listing}")
    finally:
        smoke_config.unlink(missing_ok=True)


def cmd_test() -> None:
    worktree = Path(require_env("EUCLI_CF_WORKTREE"))
    build_dir = Path(require_env("EUCLI_CF_BUILD_DIR"))
    data_root = Path(require_env("EUCLI_CF_DATA_ROOT"))
    deps_store = require_env("EUCLI_CF_DEPS_STORE")
    port = require_port()
    suffix = require_suffix()

    # 1. 运行中正式实例 /health 冒烟检查
    sys.stderr.write(f"[cf-adapter] smoke: GET http://127.0.0.1:{port}/health\n")
    try:
        payload = probe_health(port)
    except Exception as exc:
        fail(f"运行中实例健康校验失败: {exc}")
    if payload.get("status") != "ok" or payload.get("instance_suffix") != suffix:
        fail(f"运行中实例响应不符合预期: {payload}")

    # 2. 读取 service-profile.json 校验 Bearer 鉴权与 mock-acp 注册
    profile_path = data_root / "service-profile.json"
    if not profile_path.is_file():
        fail(f"缺少服务鉴权配置文件: {profile_path}")
    try:
        profile = json.loads(profile_path.read_text(encoding="utf-8"))
    except Exception as exc:
        fail(f"解析 service-profile.json 失败: {exc}")
    api_key = str(profile.get("api_key", "")).strip()
    if not api_key:
        fail(f"service-profile.json 缺少有效的 api_key: {profile_path}")

    agents_url = f"http://127.0.0.1:{port}/v1/agents"
    sys.stderr.write(f"[cf-adapter] smoke: GET {agents_url} (unauthenticated -> 401)\n")
    unauth_status, unauth_body = http_get_json(agents_url)
    if unauth_status != 401:
        fail(f"未鉴权请求 {agents_url} 期望 401，实际返回 {unauth_status}: {unauth_body}")

    sys.stderr.write(f"[cf-adapter] smoke: GET {agents_url} (authenticated -> 200 & mock-acp)\n")
    auth_status, auth_body = http_get_json(
        agents_url,
        headers={"Authorization": f"Bearer {api_key}"},
    )
    if auth_status != 200:
        fail(f"携带 Bearer token 请求 {agents_url} 期望 200，实际返回 {auth_status}: {auth_body}")
    agents = auth_body.get("agents")
    if not isinstance(agents, list) or not any(
        isinstance(item, dict) and item.get("id") == "mock-acp" for item in agents
    ):
        fail(f"/v1/agents 响应未包含 mock-acp: {auth_body}")

    # 3. 运行中正式实例 eucli-as CLI 冒烟（运行区临时配置，显式 server/key）
    smoke_cli(build_dir, data_root, port, api_key, suffix)

    # 4. 全套单元测试、驱动/状态机/HTTP/E2E 集成测试（隔离 target 到运行区）
    env = cargo_env(deps_store, build_dir / "cargo-target")
    run_cmd(["cargo", "test", "--locked"], worktree, env)
    ok()


def main() -> None:
    if len(sys.argv) < 2:
        fail("缺少适配器子命令")
    sub = sys.argv[1]
    handlers = {
        "deps": cmd_deps,
        "build": cmd_build,
        "start": cmd_start,
        "health": cmd_health,
        "stop": cmd_stop,
        "seed": lambda: emit({"status": "not-applicable"}, 0),
        "test": cmd_test,
    }
    fn = handlers.get(sub)
    if fn is None:
        fail(f"未知适配器子命令: {sub}")
    try:
        fn()
    except SystemExit:
        raise
    except Exception as exc:
        fail(f"适配器执行异常: {exc}")


if __name__ == "__main__":
    main()
