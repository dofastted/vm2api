#!/usr/bin/env python3
"""Offline systemd smoke for the host component sync (`sync_host`).

Run: python3 test/deploy/gemini-host-sync-systemd-smoke.py --broker-image IMAGE
IMAGE is a cached Linux/amd64 image with systemd, Python 3, util-linux, passwd, curl and
openssl, for example:

    FROM debian:trixie-slim
    RUN apt-get update && apt-get install -y systemd python3 passwd curl openssl ca-certificates

The container has no network. raw.githubusercontent.com resolves to a server inside it with
releases made from this checkout, and the real daemon, installer, systemd-run and systemctl do
the rest. Use disposable Docker Desktop only (see gemini-maintenance-systemd-smoke.py).
"""

import argparse
import importlib.util
import json
from pathlib import Path
import signal
import sys

HERE = Path(__file__).resolve().parent


def load(name):
    spec = importlib.util.spec_from_file_location(name.replace("-", "_"), HERE / (name + ".py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


base = load("gemini-maintenance-systemd-smoke")
FILES = load("gemini-maintenance-bootstrap-smoke").FILES
docker, require, REPO = base.docker, base.require, base.REPO

UNIT = "vm2api-gemini-maintenance.service"
RUNTIME_UNIT = "vm2api-gemini.service"
SYNC_UNIT = "vm2api-gemini-host-sync.service"
INSTALL = "/opt/vm2api"
CONFIG = "/etc/vm2api/gemini-maintenance.json"
RECORD = "/var/lib/vm2api-gemini/host-sync.json"
BUNDLES = "/usr/local/lib/vm2api-gemini-maintenance/bundles"
OLD, NEW, NEXT, BROKEN = "2.0.301", "2.0.302", "2.0.303", "2.0.304"

# Serves /fixture/releases and nothing else; a path listed in /fixture/missing is a 404.
GITHUB = """
import http.server, os, pathlib, ssl
class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        with open('/fixture/downloads.log', 'a') as log:
            log.write(self.headers['Host'] + self.path + '\\n')
        prefix = '/dofastted/vm2api/v'
        missing = pathlib.Path('/fixture/missing')
        file = pathlib.Path('/fixture/releases/' + self.path[len(prefix):])
        blocked = missing.exists() and self.path.endswith(missing.read_text().strip())
        if blocked or not self.path.startswith(prefix) or not file.is_file():
            self.send_error(404)
            return
        data = file.read_bytes()
        self.send_response(200)
        self.send_header('Content-Length', str(len(data)))
        self.end_headers()
        self.wfile.write(data)
    def log_message(self, *_):
        pass
server = http.server.ThreadingHTTPServer(('127.0.0.1', 443), Handler)
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain('/fixture/cert.pem', '/fixture/key.pem')
server.socket = context.wrap_socket(server.socket, server_side=True)
server.serve_forever()
"""

# The runtime service: one request that stays open for the whole test and a stream of short
# ones, all admitted by the real gemini-host.py.
REQUESTS = """
import importlib.util, json, os, pathlib, threading, time
spec = importlib.util.spec_from_file_location('gemini_host', '/fixture/host/scripts/gemini-host.py')
host = importlib.util.module_from_spec(spec)
spec.loader.exec_module(host)
runtime = host.Host.__new__(host.Host)
runtime.directory = pathlib.Path('/var/lib/vm2api-gemini')
counts = {'long': 'open', 'served': 0, 'refused': 0}
stop = pathlib.Path('/fixture/finish-long')
def long_request():
    while not stop.exists():
        time.sleep(0.05)
    return 'finished'
def run_long():
    try:
        counts['long'] = runtime._run_with_maintenance_lock(long_request)
    except Exception as error:
        counts['long'] = repr(error)
threading.Thread(target=run_long, daemon=True).start()
while True:
    try:
        runtime._run_with_maintenance_lock(lambda: time.sleep(0.01))
        counts['served'] += 1
    except host.Failure:
        counts['refused'] += 1
    pathlib.Path('/fixture/requests.tmp').write_text(json.dumps(counts))
    os.replace('/fixture/requests.tmp', '/fixture/requests.json')
    time.sleep(0.01)
"""

ASK = """
import http.client, socket, sys
class Client(http.client.HTTPConnection):
    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.settimeout(10)
        self.sock.connect('/run/vm2api-gemini-maintenance/control.sock')
client = Client('localhost')
client.request('POST', sys.argv[1], sys.argv[2].encode(), {'Content-Type': 'application/json'})
answer = client.getresponse()
print(answer.status, answer.read().decode())
"""

UNIT_FILE = "[Unit]\nDefaultDependencies=no\n[Service]\nExecStart=/usr/bin/python3 -I {}\n"


def pause_before(installer, marker):
    """The same installer, waiting for good right before it runs `marker`."""
    require(installer.count(marker) == 1, f"installer changed: {marker}")
    return installer.replace(marker, "{ touch /fixture/paused; sleep 600; } && " + marker)


class Fixture(base.Fixture):
    def __init__(self, image, mount_security):
        super().__init__(image, None, mount_security)

    def sh(self, script, *args):
        return docker("exec", self.broker, "/bin/sh", "-ec", script, "sh", *args, timeout=60)

    def boot(self):
        self.volume_attempted = True
        label = f"vm2api.gemini-systemd-smoke={self.prefix}"
        docker("volume", "create", "--driver=local", "--label", label, self.volume)
        self.create(
            self.broker,
            "--user=0:0",
            "--tty",
            "--add-host=raw.githubusercontent.com:127.0.0.1",
            "--cap-add=SYS_ADMIN",
            "--cap-drop=NET_RAW",
            "--cap-drop=MKNOD",
            *self.mount_security,
            "--mount",
            f"type=volume,source={self.volume},target=/run,volume-nocopy",
            "--entrypoint=/bin/sh",
            self.broker_image,
            "/fixture/init.sh",
            str(base.GID),
            base.BOOT_TARGET,
        )
        self.installer = (REPO / "deploy/install.sh").read_text()
        files = {
            # /run does not survive a power cut; the volume behind it would.
            "/fixture/init.sh": base.INIT.replace(
                "mountpoint -q /run ||", "find /run -mindepth 1 -delete; mountpoint -q /run ||"
            ),
            f"/etc/systemd/system/{base.BOOT_TARGET}": "[Unit]\nDefaultDependencies=no\n",
            "/etc/systemd/system/smoke-github.service": UNIT_FILE.format("/fixture/github.py"),
            f"/etc/systemd/system/{RUNTIME_UNIT}": UNIT_FILE.format("/fixture/requests.py"),
            "/fixture/github.py": GITHUB,
            "/fixture/requests.py": REQUESTS,
            "/fixture/ask.py": ASK,
            f"{INSTALL}/VERSION": OLD + "\n",
        }
        for relative in FILES:
            files["/fixture/host/" + relative] = (REPO / relative).read_bytes()
        for version in (OLD, NEW, NEXT, BROKEN):
            files.update(self.release(version))
        copy = base.copy_archive
        copy(
            self.broker,
            directories=("/fixture", "/fixture/no-generators", INSTALL),
            masks=base.MASKS,
            files=files,
        )
        self.start()
        self.sh(
            "openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 "
            "-subj /CN=smoke -addext subjectAltName=DNS:raw.githubusercontent.com "
            "-keyout /fixture/key.pem -out /fixture/cert.pem 2>/dev/null; "
            "cat /fixture/cert.pem >> /etc/ssl/certs/ca-certificates.crt"
        )
        self.systemctl("start", "smoke-github.service")

    def release(self, version, installer=None, broken=False):
        root = f"/fixture/releases/{version}/"
        files = {root + "deploy/install.sh": installer or self.installer}
        for relative in FILES:
            files[root + relative] = (REPO / relative).read_bytes()
        daemon = files[root + "scripts/gemini-maintenance.py"].decode()
        if broken or version == BROKEN:
            # Loads and passes --check, then dies while systemd waits for it.
            daemon = daemon.replace("def serve(daemon,", "def serve(*_, **__):\n    raise OSError\n\n\ndef _serve(daemon,")
        files[root + "scripts/gemini-maintenance.py"] = daemon + f"# release {version}\n"
        return files

    def publish(self, version, installer=None):
        base.copy_archive(self.broker, files=self.release(version, installer))

    def start(self):
        docker("start", self.broker)
        base.wait_for(
            "isolated systemd target", lambda: self.systemctl("is-active", base.BOOT_TARGET)
        )

    def crash(self):
        """Everything in the container dies at once; only the disk is left."""
        docker("kill", "--signal=KILL", self.broker)
        self.start()
        self.systemctl("start", "smoke-github.service", UNIT, "--no-block")
        self.sh("rm -f /fixture/paused")

    def ask(self, path, body):
        raw = body if isinstance(body, str) else json.dumps(body)
        status, _, answer = docker(
            "exec", self.broker, "/usr/bin/python3", "-I", "/fixture/ask.py", path, raw
        ).partition(" ")
        return int(status), json.loads(answer)

    def sync(self, version):
        status, answer = self.ask("/jobs", {"action": "sync_host", "version": version})
        require(status == 202, f"sync to {version} refused: {status} {answer}")
        require(answer["job"] is None, "old control planes would reject this job")

    def status(self):
        status, answer = self.ask("/status", {})
        require(status == 200, f"status: {answer}")
        return answer

    def settled(self):
        """The status once no sync runs; the daemon is away for a moment in between."""
        found = {}

        def probe():
            found.update(self.status())
            last = found["host_sync"]["last"]
            require(last and last["status"] != "running", f"still running: {last}")

        base.wait_for("host sync", probe)
        return found

    def paused(self):
        base.wait_for("paused installer", lambda: self.sh("test -e /fixture/paused"))

    def expect(self, what, version, status, code=None, attempts=1):
        """What the host says it runs must be what it runs."""
        answer = self.settled()
        last = answer["host_sync"]["last"]
        code = code and "gemini_maintenance_" + code
        require(
            (last["status"], last["error_code"], last["attempts"]) == (status, code, attempts),
            f"{what}: {last}",
        )
        require(
            answer["host_bundle_version"] == version,
            f"{what}: reports {answer['host_bundle_version']}, expected {version}",
        )
        self.runs(what, version)
        print(f"PASS {what}", flush=True)

    def runs(self, what, version):
        script = self.sh(
            f"tr '\\0' '\\n' < /proc/$(systemctl show -P MainPID {UNIT})/cmdline | grep '[.]py$'"
        )
        require(f"/bundles/bundle-v{version}." in script, f"{what}: runs {script}")
        require(
            self.sh(f"tail -n 1 {script}") == f"# release {version}",
            f"{what}: {script} is not the {version} code",
        )
        # The configuration names the running bundle, so a reboot starts the same code.
        config = json.loads(self.sh(f"cat {CONFIG}"))
        require(script.startswith(config["bundle_dir"] + "/"), f"{what}: {config}")

    def files(self):
        """Everything the sync may replace, for "nothing changed" checks."""
        return self.sh(
            f"sha256sum {CONFIG} /etc/systemd/system/{UNIT} "
            "/usr/local/lib/vm2api-gemini-maintenance/scripts/*; "
            f"ls {BUNDLES}; systemctl show -P MainPID {UNIT}"
        )

    def requests(self):
        counts = json.loads(self.sh("cat /fixture/requests.json"))
        return counts, self.systemctl("show", "-P", "MainPID", RUNTIME_UNIT)

    def exercise(self):
        self.boot()
        # The last manual sync: the installer of a release that knows `sync_host`.
        self.sh(
            f"VM2API_GITHUB_REPO=someone/fork bash /fixture/releases/{OLD}/deploy/install.sh sync-gemini-maintenance "
            f"--version v{OLD} --dir {INSTALL} >/fixture/manual.log 2>&1 "
            "|| { cat /fixture/manual.log >&2; exit 1; }"
        )
        self.runs("manual sync", OLD)
        require(self.status()["host_sync"]["last"] is None, "unexpected sync record")
        self.systemctl("start", RUNTIME_UNIT)
        base.wait_for("requests", lambda: self.sh("test -s /fixture/requests.json"))
        self.sh("rm -f /fixture/downloads.log")

        before = self.files()
        for body, expected in (
            ({"action": "sync_host", "version": "2.0.300"}, "sync_downgrade_blocked"),
            ({"action": "sync_host", "version": NEW + "-rc.1"}, "invalid_request"),
            ({"action": "sync_host", "version": "v" + NEW}, "invalid_request"),
            ({"action": "sync_host", "version": "../" + NEW}, "invalid_request"),
            ({"action": "sync_host", "version": "https://example.org/x"}, "invalid_request"),
            ({"action": "sync_host", "version": NEW, "url": "https://example.org"}, "invalid_request"),
            ({"action": "sync_host", "version": NEW, "force": True}, "invalid_request"),
            ({"action": "sync_host", "version": [NEW]}, "invalid_request"),
            ({"action": "sync_host"}, "invalid_request"),
        ):
            status, answer = self.ask("/jobs", body)
            require(
                status in (400, 409) and answer == {"code": "gemini_maintenance_" + expected},
                f"{body}: {status} {answer}",
            )
        self.sh(f"mkdir {INSTALL}/.git")
        status, answer = self.ask("/jobs", {"action": "sync_host", "version": NEW})
        require(answer == {"code": "gemini_maintenance_sync_source_install"}, f"{answer}")
        self.sh(f"rmdir {INSTALL}/.git; test ! -e /fixture/downloads.log")
        require(self.files() == before, "a refused request changed the host")
        print("PASS refused requests download and change nothing", flush=True)

        for missing in ("/deploy/install.sh", "/deploy/payload.json"):
            self.sh('printf %s "$1" > /fixture/missing', missing)
            self.sync(NEW)
            attempts = 1 if missing.endswith(".sh") else 2
            self.expect(f"download failure at {missing}", OLD, "failed", "sync_download_failed", attempts)
            require(self.files() == before, "a failed download changed the host")
        self.sh("rm /fixture/missing")

        counts, pid = self.requests()
        require(counts["long"] == "open" and counts["served"], f"no request in flight: {counts}")
        self.sync(NEW)
        self.expect("sync with requests in flight", NEW, "completed", attempts=3)
        after, same = self.requests()
        require(same == pid, "the runtime service was restarted")
        require(
            after["long"] == "open" and after["refused"] == 0 and after["served"] > counts["served"],
            f"requests were disturbed: {after}",
        )

        self.sync(BROKEN)
        self.expect("new daemon does not start", NEW, "failed", "sync_apply_failed")
        require(BROKEN not in self.sh(f"ls {BUNDLES}"), "the failed bundle was left behind")

        # The scripts next to bundles/ are new by then, the unit and the configuration are not.
        halfway = 'atomic_maintenance_file "$bundle/deploy/gemini-maintenance.service.example" "$unit" 644 &&'
        self.publish(NEXT, pause_before(self.installer, halfway))
        self.sync(NEXT)
        self.paused()
        self.systemctl("kill", "--signal=KILL", SYNC_UNIT)
        self.expect("killed halfway through the replacement", NEW, "failed", "sync_interrupted")
        self.systemctl("restart", UNIT)
        self.runs("restart after the kill", NEW)
        self.sh("rm /fixture/paused")

        self.sync(NEXT)
        self.paused()
        self.crash()
        self.expect("power cut halfway through the replacement", NEW, "failed", "sync_interrupted", 2)
        self.systemctl("start", RUNTIME_UNIT)

        restart = f"systemctl daemon-reload && systemctl enable {UNIT} && systemctl restart {UNIT}; then"
        self.publish(NEXT, pause_before(self.installer, restart))
        self.sync(NEXT)
        self.paused()
        self.crash()
        self.expect("power cut right after the replacement", NEXT, "completed", attempts=3)

        hosts = set(self.sh("cut -d/ -f1-3 /fixture/downloads.log").splitlines())
        require(hosts == {"raw.githubusercontent.com/dofastted/vm2api"}, f"downloads: {hosts}")
        self.sh("touch /fixture/finish-long")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--broker-image", required=True)
    args = parser.parse_args()
    try:
        mount_security = base.preflight(args.broker_image)
    except RuntimeError as error:
        print(error, file=sys.stderr)
        return 1
    fixture = Fixture(args.broker_image, mount_security)
    signal.signal(signal.SIGINT, base.interrupted)
    signal.signal(signal.SIGTERM, base.interrupted)
    status = 0
    try:
        fixture.exercise()
    except (RuntimeError, ValueError, KeyError, OSError) as error:
        print(f"FAIL: {error}", file=sys.stderr)
        fixture.diagnostics()
        status = 1
    finally:
        signal.signal(signal.SIGINT, signal.SIG_IGN)
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        if not fixture.cleanup():
            status = 1
    return status


if __name__ == "__main__":
    sys.exit(main())
