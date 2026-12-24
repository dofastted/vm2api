"""Check account read and commit locking."""

import json
import tempfile
import threading
from contextlib import contextmanager
from importlib.util import module_from_spec, spec_from_file_location
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
spec = spec_from_file_location("gemini_host_reauth_test", ROOT / "scripts/gemini-host.py")
impl = module_from_spec(spec)
spec.loader.exec_module(impl)

ENV_ID = "gemini-" + "d" * 24
PROFILE = "e" * 32
PROXY = "socks5h://u1:secret-pass@192.0.2.19:1080"
EXPIRED_RAW = json.dumps(
    {
        "token": {
            "access_token": "ya29.expired",
            "refresh_token": "1//refresh-token",
            "expiry": "2020-01-01T00:00:00Z",
        }
    }
).encode()


class FixtureHost(impl.Host):
    def payload_config(self):
        return self.payload, True, self.public_key, None, "fixture-reauth-1"

    def payload_identity(self, source, public_key, digest):
        return digest

    def verify_payload(self, source, public_key, install=False):
        return "fixture-reauth-1"

    def recover_network(self, env_dir, slot):
        pass

    def oauth_runtime_issue(self):
        return None


@contextmanager
def make_host():
    with tempfile.TemporaryDirectory(prefix="gemini-reauth-") as temporary:
        directory = Path(temporary)
        args = SimpleNamespace(
            state=directory,
            uid_base=2000,
            payload=directory / "payload",
            payload_source=None,
            public_key=None,
            default_public_key=None,
            default_release_verifier=None,
            release_verifier=None,
            egress=Path("/bin/true"),
        )
        records = {
            ENV_ID: {
                "id": ENV_ID,
                "name": "ReauthEnv",
                "proxy_id": "px-1",
                "auth_state": "authorized",
                "auth_method": "oauth",
                "profile": PROFILE,
                "max_concurrency": 1,
                "call_models": ["gemini-3-flash"],
                "updated_at": "2030-01-01T00:00:00+00:00",
                "slot": 0,
            }
        }
        (directory / "environments.json").write_text(json.dumps(records), encoding="utf-8")
        (directory / ENV_ID / PROFILE).mkdir(parents=True)
        with (
            patch.object(impl, "check_root_owned"),
            patch.object(impl, "read_root_file", side_effect=lambda path, limit: path.read_bytes()),
            patch.object(
                impl,
                "profile_secrets",
                side_effect=lambda _p, _u, *, include_raw=False, allow_refresh_only=False: (
                    (("ya29.expired",), EXPIRED_RAW) if include_raw else ("ya29.expired",)
                ),
            ),
        ):
            host = FixtureHost(args)
            host._remember_runtime_proxy(host.environments[ENV_ID], PROXY)
            yield host


def test_refresh_account_probes_without_lock_and_applies_under_lock():
    """State changes and their snapshot require host.lock; network and disk I/O run outside it."""
    with make_host() as host:
        env = host.environments[ENV_ID]
        probing = threading.Event()
        release_probe = threading.Event()
        save_steps = []
        initial_seq = host._save_seq
        real_next_seq = host._next_save_seq_locked
        real_snapshot = host._snapshot_for_save_locked
        real_write = impl.private_json

        def slow_read_account(uid, proxy_url, mode, **kwargs):
            assert not host.lock._is_owned(), "read_account ran under host.lock"
            probing.set()
            assert release_probe.wait(timeout=5.0)
            return {"state": "ok", "checked_at": "2030-01-02T00:00:00+00:00"}

        def checked_next_seq():
            save_steps.append(("sequence", host.lock._is_owned()))
            return real_next_seq()

        def checked_snapshot():
            save_steps.append(("snapshot", host.lock._is_owned()))
            return real_snapshot()

        def checked_write(path, data):
            if path == host.state_file:
                save_steps.append(("write", host.lock._is_owned()))
            real_write(path, data)

        worker = threading.Thread(target=host.refresh_account, args=(env, PROXY), kwargs={"auto_pull_models": False})
        with (
            patch.object(impl, "read_account", side_effect=slow_read_account),
            patch.object(host, "_profile_token_state", return_value=(False, False)),
            patch.object(host, "_next_save_seq_locked", side_effect=checked_next_seq),
            patch.object(host, "_snapshot_for_save_locked", side_effect=checked_snapshot),
            patch.object(impl, "private_json", side_effect=checked_write),
        ):
            worker.start()
            assert probing.wait(timeout=3.0)
            acquired = host.lock.acquire(blocking=False)
            assert acquired is True, "host.lock was held during the network probe"
            host.lock.release()
            release_probe.set()
            worker.join(timeout=3.0)
            assert not worker.is_alive()

        assert save_steps == [("snapshot", True), ("sequence", True), ("write", False)]
        assert host._flushed_save_seq == host._save_seq == initial_seq + 1
        stored = json.loads(host.state_file.read_bytes())[ENV_ID]
        assert stored == env
        assert stored["account"]["checked_at"] == "2030-01-02T00:00:00+00:00"
        assert env["auth_state"] == "authorized"


def test_refresh_account_skips_apply_when_environment_was_removed_during_probe():
    """An environment deleted while its probe ran is not written back or saved."""
    with make_host() as host:
        env = host.environments[ENV_ID]

        def read_then_delete(uid, proxy_url, mode, **kwargs):
            with host.lock:
                del host.environments[ENV_ID]
            return {"state": "reauth_required", "checked_at": "2030-01-02T00:00:00+00:00"}

        with (
            patch.object(impl, "read_account", side_effect=read_then_delete),
            patch.object(host, "_profile_token_state", return_value=(False, False)),
            patch.object(host, "_snapshot_for_save_locked") as snapshot,
            patch.object(host, "_next_save_seq_locked") as next_seq,
            patch.object(impl, "private_json") as write,
        ):
            host.refresh_account(env, PROXY, auto_pull_models=False)

        snapshot.assert_not_called()
        next_seq.assert_not_called()
        write.assert_not_called()
        assert env["auth_state"] == "authorized"
        assert ENV_ID not in host.environments


for _name, _case in sorted(globals().items()):
    if _name.startswith("test_"):
        _case()
print("gemini-reauth-worker: ALL PASS")
