from http.client import HTTPConnection, HTTPException
import json
import os
from pathlib import Path
import secrets
import socket
import socketserver
import signal
import struct
import subprocess
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from http.server import BaseHTTPRequestHandler, HTTPServer

from cases import CASES, PAIRS, PAIRED, HOST_MODEL, key_id, reply, request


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


def require_injection(condition, description):
    if not condition:
        raise RuntimeError(f"injection unproven: {description}")


def fragments(data):
    cuts = {}
    for i, byte in enumerate(data[:-1]):
        if 0xE4 <= byte <= 0xE9:
            cuts.setdefault("cjk", i + 1)
        elif byte == 0xF0:
            cuts.setdefault("emoji", i + 2)
        elif byte == 92 and data[i + 1] in (34, 92):
            cuts.setdefault("escape", i + 1)
    offsets = sorted({0, len(data), len(data) // 2, *cuts.values()})
    return [data[a:b] for a, b in zip(offsets, offsets[1:])], cuts


def configure(profile):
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
            "policy": {"maxConcurrency": 1 if profile in ("slot-queue", "queue-cancel", "impact-slot") else 4},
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


class Server(HTTPServer):
    def process_request(self, request, address):
        self.pool.submit(self.handle, request, address)

    def handle(self, request, address):
        try:
            self.finish_request(request, address)
        except (OSError, ValueError, TypeError, KeyError, IndexError) as error:
            self.failure = type(error).__name__
        finally:
            self.shutdown_request(request)


class Upstream(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def respond(self, media, data, call=None, status=200, interrupt=None):
        self.send_response(status)
        self.send_header("Content-Type", media)
        self.send_header("Connection", "close")
        if media == "text/event-stream":
            self.send_header("Transfer-Encoding", "chunked")
            self.end_headers()
            if interrupt:
                data = b"\n\n".join(data.split(b"\n\n")[:3]) + b"\n\n"
            pieces, cuts = fragments(data)
            call["wire"] = {"cuts": cuts, "lengths": []}
            for part in pieces:
                self.wfile.write(f"{len(part):x}\r\n".encode() + part + b"\r\n")
                self.wfile.flush()
                call["wire"]["lengths"].append(len(part))
            if interrupt:
                if not self.server.partial.wait(4):
                    return
                if interrupt == "client-cancel":
                    self.connection.settimeout(4)
                    try:
                        call["peer_closed"] = self.connection.recv(1) == b""
                    except ConnectionResetError:
                        call["peer_closed"] = True
                    except TimeoutError:
                        call["peer_closed"] = False
                else:
                    self.connection.shutdown(socket.SHUT_WR)
                    call["truncated"] = True
                self.server.cut.set()
                return
            self.wfile.write(b"0\r\n\r\n")
            return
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
        if isinstance(self.server, socketserver.UnixStreamServer):
            if self.path != "/list":
                self.send_error(404)
                return
            env = {
                "id": "env-loop",
                "name": "Gemini lab",
                "email": "gemini@example.invalid",
                "proxy_id": "px-loop",
                "auth_state": "authorized",
                "auth_method": "oauth",
                "models_discovered": True,
                "enabled": True,
                "healthy": True,
                "schedulable": True,
                "models": [HOST_MODEL],
                "account": {"state": "ok"},
            }
            self.respond("application/json", json.dumps({"ok": True, "environments": [env]}).encode())
            return
        lab = self.server
        case = lab.case
        call = {"path": self.path, "body": body, "at": time.monotonic()}
        with lab.lock:
            index = len(lab.calls) - lab.offset
            lab.calls.append(call)
        second = case in PAIRED and index == 1
        (lab.next_arrived if second else lab.arrived).set()
        if not (lab.next_release if second else lab.release).wait(20):
            self.send_error(504)
            return
        if case in ("upstream-429", "upstream-503") and index == 0:
            status = int(case.split("-")[1])
            call["injected"] = status
            kind = "rate_limit_error" if status == 429 else "api_error"
            self.respond(
                "application/json",
                json.dumps({"type": "error", "error": {"type": kind, "message": "lab unavailable"}}).encode(),
                call,
                status,
            )
            return
        if case == "kill-gateway":
            self.close_connection = True
            return
        self.respond(*reply(case, body), call, interrupt=case if case in ("stream-drop", "client-cancel") else None)


def http(path, payload=None, headers=None, port=13800, upstream=None, second=False):
    conn = HTTPConnection("localhost", 13801 if payload is not None else port, timeout=20)
    try:
        conn.request("GET" if payload is None else "POST", path, payload, headers or {})
        if upstream:
            if second:
                upstream.pending = conn.sock
            upstream.sent.set()
        response = conn.getresponse()
        if upstream and upstream.case in ("client-cancel", "stream-drop") and response.status == 200:
            buf = bytearray()
            while len(buf) < 65536:
                line = response.readline()
                if not line:
                    break
                buf.extend(line)
                if line in (b"\n", b"\r\n") and b"text_delta" in buf:
                    upstream.partial.set()
                    break
            if upstream.case == "client-cancel":
                response.close()
                conn.close()
            else:
                buf.extend(response.read())
            raw = buf.decode()
        else:
            raw = response.read().decode()
        return {
            "status": response.status,
            "media": response.getheader("Content-Type", "").split(";")[0],
            "raw": raw,
            "server": response.getheader("X-Loop-Server"),
        }
    finally:
        conn.close()


def stats(port=13800):
    response = http("/internal/v1/gateway/stats", headers={"x-kin-internal-token": "local-only"}, port=port)
    if response["status"] != 200:
        raise RuntimeError(f"gateway stats HTTP {response['status']}")
    data = json.loads(response["raw"])
    return {k: data[k] for k in BUSY + CONNECTED + ("role",)}


def board_env(board, profile):
    if board == "local":
        return {}
    if board != "redis":
        raise ValueError("unknown execution board")
    env = {"KIN_EXECUTION_BOARD": "redis"}
    if profile in ("slot-queue", "queue-cancel"):
        env["KIN_EXECUTION_MATCH"] = "queue"
    return env


class LocalScheduler:
    def __init__(self):
        self.password = secrets.token_urlsafe(24)
        self.token = None

    def snapshot(self, port):
        conn = HTTPConnection("localhost", port, timeout=3)
        try:
            if self.token is None:
                body = json.dumps({"username": "admin", "password": self.password})
                conn.request("POST", "/api/panel/login", body, {"Content-Type": "application/json"})
                response = conn.getresponse()
                require_injection(response.status == 200, f"lab panel login HTTP {response.status}")
                self.token = json.loads(response.read())["token"]
            conn.request("GET", "/api/panel/pool/stream", headers={"x-panel-token": self.token})
            response = conn.getresponse()
            require_injection(response.status == 200, f"pool stream HTTP {response.status}")
            for _ in range(16):
                line = response.readline(131072)
                if not line:
                    break
                if not line.startswith(b"data:"):
                    continue
                data = json.loads(line[5:])
                if "seats" not in data:
                    continue
                seat = data["seats"]["vm-loop-a"]
                current = stats(port)
                return dict(
                    active_leases=current["active_leases"],
                    active_session_gates=current["active_session_gates"],
                    global_queue_depth=data["global_queue_depth"],
                    inflight=seat["inflight"],
                    session_waiters=seat["queue_depth"],
                    limit=seat["effective_max_concurrency"],
                )
            raise RuntimeError("missing live seat snapshot")
        finally:
            conn.close()


def start(binary, log, profile, board, scheduler, port=13800):
    env = dict(
        PATH=os.environ["PATH"],
        HOST=socket.gethostbyname("localhost"),
        PORT=str(port),
        KIN_PROJECT_ROOT=str(ROOT),
        KIN_DATA_DIR=str(ROOT / "data"),
        KIN_ROUTING_FILE=str(ROOT / "routing.json"),
        KIN_GATEWAY_MANAGE_NODE="0",
        KIN_SCHEDULER_TOPOLOGY_OWNER="rust",
        KIN_CRS_MOCK="1",
        KIN_CRAG_MOCK_HTTP_URL="http://localhost:41873",
        KIN_TOKIO_WORKER_THREADS="4",
        KIN_CODEX_MOCK_HTTP_URL="http://localhost:41873/codex",
        KIN_GEMINI_MOCK_HTTP_URL="http://localhost:41873/host",
        KIN_GEMINI_HOST_SOCKET=str(ROOT / "health.sock"),
        KIN_SCHEDULER_TOKEN="local-only",
        KIN_API_KEY="local-lab",
        KIN_API_KEY_HASH_SECRET="fixture",
        VM2API_API_KEY_HASH_SECRET="fixture",
        VM2API_DB_DRIVER="postgres",
        DATABASE_URL="postgresql://postgres@localhost/postgres?sslmode=disable",
        REDIS_URL="redis://localhost:6379/0",
        REDIS_STATE_URL="redis://localhost:6380/0",
        **board_env(board, profile),
        VM2API_REDIS_KEY_PREFIX="loop:",
        VM2API_DASHBOARD_AGGREGATOR_DISABLED="1",
        RUST_LOG="warn",
    )
    if scheduler:
        env["VM2API_ADMIN_PASSWORD"] = scheduler.password
        scheduler.token = None
    if os.environ.get("VM2API_QUOTA_WAIT") == "1":
        env["VM2API_QUOTA_WAIT"] = "1"
    if profile == "blue-green":
        env["KIN_STANDBY"] = "1"
        marker = ROOT / f"active-{port}"
        if port == 13800:
            marker.touch()
        env["KIN_STANDBY_ACTIVE_FILE"] = str(marker)
    gateway = subprocess.Popen([binary], env=env, cwd=ROOT, stdout=log, stderr=log)
    until = time.monotonic() + 20
    while time.monotonic() < until and gateway.poll() is None:
        try:
            if http("/healthz", port=port)["status"] == 200 or (port == 13802 and stats(port)["role"] == "standby"):
                return gateway
        except ConnectionRefusedError:
            pass
        time.sleep(0.05)
    raise RuntimeError(f"gateway unavailable (exit {gateway.poll()})")


def send(case, tool, upstream, second=False, session_override=None, probe_id=None):
    platform = CASES[case][0]
    path, body = request(case, tool)
    session = PAIRS.get(case, case)
    if session_override:
        session = session_override
        if case == "kill-gateway":
            body["messages"][:0] = [{"role": "user", "content": "开始测试"}, {"role": "assistant", "content": "好"}]
    if second:
        body["messages"][-1]["content"] += " second"
        if case != "same-session":
            session += "-second"
    key = key_id(case)
    headers = {
        "Content-Type": "application/json",
        "x-request-id": "loop-" + (probe_id or case) + ("-second" if second else ""),
        "x-session-id": "loop-" + session,
    }
    if platform == "anthropic":
        headers.update({"x-api-key": "sk-lab-" + key, "anthropic-version": "2023-06-01"})
        body["metadata"] = {"user_id": "loop-" + session}
    elif platform == "gemini":
        headers["x-goog-api-key"] = "sk-lab-" + key
    else:
        headers["Authorization"] = "Bearer sk-lab-" + key
    try:
        return http(path, json.dumps(body, ensure_ascii=False).encode(), headers, upstream=upstream, second=second)
    except (OSError, HTTPException) as exc:
        return {"status": 0, "media": "", "raw": type(exc).__name__}


def emit(**data):
    print(json.dumps(data), flush=True)


def wait_role(port, role):
    until = time.monotonic() + 7
    while time.monotonic() < until:
        if stats(port)["role"] == role:
            return role
        time.sleep(0.04)
    raise RuntimeError(f"missing role transition to {role}")


def switch_gateway(blue, green):
    roles = [stats()["role"], stats(13802)["role"]]
    require_injection(roles == ["leader", "standby"], "leader and standby")
    blue.send_signal(signal.SIGUSR1)
    roles.append(wait_role(13800, "draining"))
    green.send_signal(signal.SIGUSR2)
    roles.append(wait_role(13802, "leader"))
    with socket.create_connection(("localhost", 13803), timeout=2) as control:
        control.sendall(b"set server ingress/green state ready;set server ingress/gateway state maint\n")
        require_injection(not control.recv(2048).strip(), "HAProxy switch")
    return roles


def serve(binary, profile, board):
    configure(profile)
    scheduler = LocalScheduler() if board == "local" else None
    upstream = Server(("localhost", 41873), Upstream)
    upstream.pool = ThreadPoolExecutor(4)
    upstream.failure = None
    upstream.calls = []
    upstream.lock = threading.Lock()
    flags = ("release", "arrived", "next_release", "next_arrived", "sent", "partial", "cut")
    for flag in flags:
        setattr(upstream, flag, threading.Event())
    health = socketserver.UnixStreamServer(str(ROOT / "health.sock"), Upstream)
    for server in (upstream, health):
        threading.Thread(target=server.serve_forever, daemon=True).start()
    with (ROOT / "gateway.log").open("wb") as log, ThreadPoolExecutor(2) as pool:
        gateway = start(binary, log, "schema", board, scheduler)
        gateway.terminate()
        gateway.wait(timeout=10)
        emit(schema=True)
        if input() != "seeded":
            raise RuntimeError("seed missing")
        gateway = start(binary, log, profile, board, scheduler)
        green = start(binary, log, profile, board, scheduler, 13802) if profile == "blue-green" else None
        port = 13800

        def control():
            while True:
                message = sys.stdin.readline()
                if message.strip() != "scheduler":
                    return message.strip()
                emit(**scheduler.snapshot(port))

        emit(
            ready=stats(), slot_limit=json.loads((ROOT / "vms/vm-loop-a.json").read_text())["policy"]["maxConcurrency"]
        )
        while command := control():
            cmd = json.loads(command)
            case = cmd["case"]
            if case == "stats":
                emit(stats=stats(port), calls=len(upstream.calls), old=stats() if port == 13802 else None)
                continue
            upstream.case = case
            for flag in flags:
                getattr(upstream, flag).clear()
            upstream.offset = offset = len(upstream.calls)
            start_pos = log.tell()
            sent_at = time.monotonic()
            future = pool.submit(send, case, cmd.get("tool"), upstream, False, cmd.get("session"), cmd.get("probe_id"))
            if case in ("pg-pause", "slow-disk"):
                require_injection(upstream.sent.wait(2), "request delivery")
                emit(sent=True)
                while control() == "blocked":
                    emit(pending=not future.done(), calls=len(upstream.calls) - offset)
            while not future.done() and not upstream.arrived.wait(0.02):
                pass
            emit(active=stats(port), arrived=upstream.arrived.is_set(), sent_at=sent_at, observed_at=time.monotonic())
            proof = {}
            if case in PAIRED:
                require_injection(control() == "second", "second client")
                upstream.sent.clear()
                other = pool.submit(send, case, None, upstream, True)
                require_injection(upstream.sent.wait(2), "second request sent")
                emit(sent=True)
                while True:
                    action = control()
                    if action == "observe":
                        emit(active=stats(), pending=not other.done(), calls=len(upstream.calls) - offset)
                    elif action == "cancel":
                        upstream.pending.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
                        upstream.pending.shutdown(socket.SHUT_RDWR)
                        upstream.pending.close()
                        emit(cancelled=other.result(timeout=3))
                    elif action == "advance":
                        proof["pre_release_calls"] = len(upstream.calls) - offset
                        upstream.release.set()
                        response = future.result(timeout=10)
                        if case != "queue-cancel":
                            while not other.done() and not upstream.next_arrived.wait(0.02):
                                pass
                        emit(response=response, arrived=upstream.next_arrived.is_set())
                        break
                    else:
                        raise RuntimeError("invalid pair action")
            if control() != "release":
                raise RuntimeError("release missing")
            if case == "kill-gateway":
                gateway.kill()
                proof["exit"] = gateway.wait(timeout=5)
                gateway = start(binary, log, profile, board, scheduler)
                proof["restarted"] = stats()["role"]
                proof["ready_at"] = time.monotonic()
            if case == "blue-green":
                proof["roles"] = switch_gateway(gateway, green)
                port = 13802
                if scheduler:
                    scheduler.token = None
            upstream.release.set()
            upstream.next_release.set()
            response = future.result(timeout=22)
            if case in PAIRED:
                proof["second"] = other.result(timeout=10)
            if case in ("client-cancel", "stream-drop"):
                proof["partial"] = upstream.partial.is_set()
                proof["cut"] = upstream.cut.wait(5)
            log_bytes = (ROOT / "gateway.log").read_bytes()[start_pos:]
            emit(
                response=response,
                calls=upstream.calls[offset:],
                panics=log_bytes.count(b"panicked at"),
                proof=proof,
                failure=upstream.failure,
            )
        if green:
            green.terminate()
            green.wait(timeout=10)
        gateway.terminate()
        gateway.wait(timeout=10)
        upstream.pool.shutdown()


if __name__ == "__main__":
    serve(*sys.argv[1:])
