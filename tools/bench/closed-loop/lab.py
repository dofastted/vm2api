from http.client import HTTPConnection, HTTPException
import json
import os
from pathlib import Path
import socket
import socketserver
import subprocess
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from http.server import BaseHTTPRequestHandler, HTTPServer

from cases import CASES, key_id, reply, request


ROOT = Path("/tmp/loop")
BUSY = (
    "inflight_streams",
    "active_leases",
    "active_session_gates",
    "dirty_deltas",
    "log_queue_depth",
    "log_inflight",
    "billing_pending",
    "billing_uncharged_requests",
    "billing_staged_bills",
)
CONNECTED = ("redis_connected", "redis_state_connected", "redis_state_separate")


def configure():
    ROOT.mkdir()
    (ROOT / "data").mkdir()
    routing = {
        "health_probe": {"enabled": False},
        "proxy_probe": {"enabled": False},
        "credential_refresh": {"enabled": False},
        "sticky": {"enabled": True, "mode": "conversation"},
        "compatibility": {"home_path_unify": True, "persona_inject": "off"},
        "failover": {"max_accounts_per_request": 2, "max_account_switches": 1, "max_total_attempts": 2},
    }
    (ROOT / "routing.json").write_text(json.dumps(routing))
    (ROOT / "health.token").write_text("synthetic")
    for slot in ("vm-loop-a", "vm-loop-b"):
        directory = ROOT / "vms" / slot
        (directory / "run").mkdir(parents=True)
        (directory / "run/internal.token").write_text("synthetic")
        home = directory / "cli-home/.claude"
        home.mkdir(parents=True)
        (home / ".credentials.json").write_text(json.dumps({"claudeAiOauth": {"accessToken": "synthetic"}}))
        vm = {
            "id": slot,
            "name": slot,
            "status": "running",
            "platform": "anthropic",
            "dataplane": "crag",
            "crag_kernel_version": "v2",
            "schedulable": True,
            "proxy_cli_enabled": True,
            "proxy": {"scheme": "local", "host": "local"},
            "proxy_ready": True,
            "runtime": {
                "type": "docker",
                "worker": "crag",
                "kernel_socket": str(ROOT / "health.sock"),
                "worker_token_file": str(ROOT / "health.token"),
            },
            "fingerprint": {"username": "demo", "device_id": slot},
            "machine_profile": {"os_family": "linux", "username": "demo", "work_root": "/home/demo/work"},
            "kernel_capabilities": ["caller_paths_verbatim_v1", "caller_cwd_env_passthrough_v1"],
            "claude": {
                "access_token": "synthetic",
                "account_uuid": "acct-" + slot,
                "org_uuid": "org-" + slot,
                "email": slot + "@example.invalid",
                "subscription_type": "pro",
                "rate_limit_tier": "default_claude_max_5x",
            },
        }
        (ROOT / "vms" / f"{slot}.json").write_text(json.dumps(vm))
    (ROOT / "vms/active.json").write_text(json.dumps({"active_vm": "vm-loop-a"}))
    codex = {
        "id": "vm-loop-c",
        "name": "vm-loop-c",
        "platform": "openai",
        "codex_kernel": True,
        "dataplane": "http_mock",
        "status": "running",
        "schedulable": True,
        "proxy_ready": True,
        "proxy": {"scheme": "local", "host": "local"},
        "codex": {"access_token": "synthetic", "chatgpt_account_id": "acct-vm-loop-c", "plan_type": "plus"},
    }
    (ROOT / "vms/vm-loop-c.json").write_text(json.dumps(codex))


class Upstream(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def respond(self, media, data):
        self.send_response(200)
        self.send_header("Content-Type", media)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if self.path != "/internal/health":
            self.send_error(404)
            return
        self.respond(
            "application/json",
            json.dumps(
                {
                    "ok": True,
                    "ready": True,
                    "healthy": True,
                    "credential": {"has_access": True},
                    "runtime_variant": "crag-v2",
                    "dataplane": "crag",
                    "kernel_version": "v2",
                    "capabilities": ["caller_paths_verbatim_v1", "caller_cwd_env_passthrough_v1"],
                }
            ).encode(),
        )

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        lab = self.server
        lab.calls.append({"path": self.path, "body": body})
        lab.arrived.set()
        if not lab.release.wait(10):
            self.send_error(504)
            return
        self.respond(*reply(lab.case, body))


def http(path, payload=None, headers=None):
    conn = HTTPConnection("localhost", 13801 if payload is not None else 13800, timeout=20)
    try:
        conn.request("GET" if payload is None else "POST", path, payload, headers or {})
        response = conn.getresponse()
        return {
            "status": response.status,
            "media": response.getheader("Content-Type", "").split(";")[0],
            "raw": response.read().decode(),
        }
    finally:
        conn.close()


def stats():
    response = http("/internal/v1/gateway/stats", headers={"x-kin-internal-token": "local-only"})
    if response["status"] != 200:
        raise RuntimeError(f"gateway stats HTTP {response['status']}")
    data = json.loads(response["raw"])
    return {k: data[k] for k in BUSY + CONNECTED}


def start(binary, log):
    env = dict(
        PATH=os.environ["PATH"],
        HOST=socket.gethostbyname("localhost"),
        PORT="13800",
        KIN_PROJECT_ROOT=str(ROOT),
        KIN_DATA_DIR=str(ROOT / "data"),
        KIN_ROUTING_FILE=str(ROOT / "routing.json"),
        KIN_GATEWAY_MANAGE_NODE="0",
        KIN_SCHEDULER_TOPOLOGY_OWNER="rust",
        KIN_CRS_MOCK="1",
        KIN_CRAG_MOCK_HTTP_URL="http://localhost:41873",
        KIN_TOKIO_WORKER_THREADS="4",
        KIN_CODEX_MOCK_HTTP_URL="http://localhost:41873/codex",
        KIN_SCHEDULER_TOKEN="local-only",
        KIN_API_KEY="local-lab",
        KIN_API_KEY_HASH_SECRET="fixture",
        VM2API_API_KEY_HASH_SECRET="fixture",
        VM2API_DB_DRIVER="postgres",
        DATABASE_URL="postgresql://postgres@localhost/postgres?sslmode=disable",
        REDIS_URL="redis://localhost:6379/0",
        REDIS_STATE_URL="redis://localhost:6380/0",
        KIN_EXECUTION_BOARD="redis",
        VM2API_REDIS_KEY_PREFIX="loop:",
        VM2API_DASHBOARD_AGGREGATOR_DISABLED="1",
        RUST_LOG="warn",
    )
    gateway = subprocess.Popen([binary], env=env, cwd=ROOT, stdout=log, stderr=log)
    until = time.monotonic() + 20
    while time.monotonic() < until and gateway.poll() is None:
        try:
            if http("/healthz")["status"] == 200:
                return gateway
        except ConnectionRefusedError:
            pass
        time.sleep(0.05)
    raise RuntimeError(f"gateway unavailable (exit {gateway.poll()})")


def send(case, tool):
    platform = CASES[case][0]
    path, body = request(case, tool)
    session = "claude-tool" if case == "claude-resume" else case
    key = key_id(case)
    headers = {"Content-Type": "application/json", "x-request-id": "loop-" + case, "x-session-id": "loop-" + session}
    if platform == "anthropic":
        headers.update({"x-api-key": "sk-lab-" + key, "anthropic-version": "2023-06-01"})
        body["metadata"] = {"user_id": "loop-" + session}
    elif platform == "gemini":
        headers["x-goog-api-key"] = "sk-lab-" + key
    else:
        headers["Authorization"] = "Bearer sk-lab-" + key
    try:
        return http(path, json.dumps(body, ensure_ascii=False).encode(), headers)
    except (OSError, HTTPException) as exc:
        return {"status": 0, "media": "", "raw": type(exc).__name__}


def emit(**data):
    print(json.dumps(data), flush=True)


def serve(binary):
    configure()
    upstream = HTTPServer(("localhost", 41873), Upstream)
    upstream.calls = []
    upstream.release = threading.Event()
    upstream.arrived = threading.Event()
    health = socketserver.UnixStreamServer(str(ROOT / "health.sock"), Upstream)
    for server in (upstream, health):
        threading.Thread(target=server.serve_forever, daemon=True).start()
    with (ROOT / "gateway.log").open("wb") as log, ThreadPoolExecutor(1) as pool:
        gateway = start(binary, log)
        gateway.terminate()
        gateway.wait(timeout=10)
        emit(schema=True)
        if input() != "seeded":
            raise RuntimeError("seed missing")
        gateway = start(binary, log)
        emit(ready=stats())
        for command in sys.stdin:
            cmd = json.loads(command)
            case = cmd["case"]
            if case == "stats":
                emit(stats=stats(), calls=len(upstream.calls))
                continue
            upstream.case = case
            upstream.release.clear()
            upstream.arrived.clear()
            offset = len(upstream.calls)
            start_pos = log.tell()
            future = pool.submit(send, case, cmd.get("tool"))
            while not future.done() and not upstream.arrived.wait(0.02):
                pass
            emit(active=stats(), arrived=upstream.arrived.is_set())
            if input() != "release":
                raise RuntimeError("release missing")
            upstream.release.set()
            response = future.result(timeout=22)
            log_bytes = (ROOT / "gateway.log").read_bytes()[start_pos:]
            emit(response=response, calls=upstream.calls[offset:], panics=log_bytes.count(b"panicked at"))
        gateway.terminate()
        gateway.wait(timeout=10)


if __name__ == "__main__":
    serve(sys.argv[1])
