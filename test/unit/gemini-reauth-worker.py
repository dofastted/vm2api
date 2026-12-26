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
    """Network I/O and the fsync run lock-free; every state change and the snapshot that is
    saved happen under host.lock, and the snapshot is on disk before the call returns."""
    with make_host() as host:
        env = host.environments[ENV_ID]
        probing = threading.Event()
        release_probe = threading.Event()
        steps = []
        views = []
        real_snapshot, real_flush = host._snapshot_for_save_locked, host._flush_saved_state

        def slow_read_account(uid, proxy_url, mode, **kwargs):
            assert not host.lock._is_owned(), "read_account ran under host.lock"
            probing.set()
            assert release_probe.wait(timeout=5.0)
            return {"state": "ok", "checked_at": "2030-01-02T00:00:00+00:00"}

        def checked_snapshot():
            steps.append(("snapshot", host.lock._is_owned()))
            return real_snapshot()

        def checked_flush(seq, snapshot):
            steps.append(("flush", host.lock._is_owned()))
            real_flush(seq, snapshot)

        def refresh():
            view = host.refresh_account(env, PROXY, auto_pull_models=False)
            views.append((view, json.loads(host.state_file.read_bytes())))

        worker = threading.Thread(target=refresh)
        with (
            patch.object(impl, "read_account", side_effect=slow_read_account),
            patch.object(host, "_profile_token_state", return_value=(False, False)),
            patch.object(host, "_snapshot_for_save_locked", side_effect=checked_snapshot),
            patch.object(host, "_flush_saved_state", side_effect=checked_flush),
        ):
            worker.start()
            assert probing.wait(timeout=3.0)
            acquired = host.lock.acquire(blocking=False)
            assert acquired is True, "host.lock was held during the network probe"
            host.lock.release()
            release_probe.set()
            worker.join(timeout=3.0)
            assert not worker.is_alive()

        assert steps == [("snapshot", True), ("flush", False)]
        (view, on_disk), = views
        assert view["account"]["checked_at"] == "2030-01-02T00:00:00+00:00"
        assert on_disk == host.environments
        assert env["account"]["checked_at"] == "2030-01-02T00:00:00+00:00"
        assert env["auth_state"] == "authorized"


def test_refresh_account_flush_never_replaces_a_newer_state():
    """A snapshot waiting for its fsync loses to any state written after it was taken."""

    def save_environment(host, env):
        host.save_environment(env, {**env, "proxy_id": "px-2"})

    def delete(host, _env):
        del host.environments[ENV_ID]
        host.save()

    for write_newer in (save_environment, delete):
        with make_host() as host:
            env = host.environments[ENV_ID]
            real_flush = host._flush_saved_state

            def late_flush(seq, snapshot):
                with host.lock:
                    write_newer(host, env)
                real_flush(seq, snapshot)

            with (
                patch.object(
                    impl,
                    "read_account",
                    return_value={"state": "ok", "checked_at": "2030-01-02T00:00:00+00:00"},
                ),
                patch.object(host, "_profile_token_state", return_value=(False, False)),
                patch.object(host, "_flush_saved_state", side_effect=late_flush),
            ):
                host.refresh_account(env, PROXY, auto_pull_models=False)
            assert json.loads(host.state_file.read_bytes()) == host.environments, write_newer.__name__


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
            patch.object(host, "_flush_saved_state") as save,
        ):
            host.refresh_account(env, PROXY, auto_pull_models=False)

        save.assert_not_called()
        assert env["auth_state"] == "authorized"
        assert ENV_ID not in host.environments


for _name, _case in sorted(globals().items()):
    if _name.startswith("test_"):
        _case()
print("gemini-reauth-worker: ALL PASS")
