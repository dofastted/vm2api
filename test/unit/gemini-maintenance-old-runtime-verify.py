"""A runtime installed by a Node-era release must stay verifiable after upgrade.

Its scripts/gemini_agy_patch.py has no verify-payload action, so verification has
to fall back to the verifier shipped in the new bundle.
"""

import importlib.util
import json
import tempfile
import threading
import unittest
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location(
    "gemini_maintenance_old_runtime", ROOT / "scripts/gemini-maintenance.py"
)
assert spec and spec.loader
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)

# What an argparse CLI without the action does: exit 2.
OLD_VERIFIER = """import argparse
parser = argparse.ArgumentParser()
parser.add_argument("action", choices=("status", "patch", "restore"))
parser.parse_known_args()
"""


class OldRuntimeVerifierTests(unittest.TestCase):
    def test_verify_existing_falls_back_to_the_bundle_verifier(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            runtime, bundle, payload = root / "runtime", root / "bundle", root / "payload"
            for directory in (runtime / "scripts", bundle / "scripts", payload):
                directory.mkdir(parents=True)
            (runtime / module.VERIFIER).write_text(OLD_VERIFIER)
            (bundle / module.VERIFIER).write_text(
                'print("Gemini payload 0.6.15 verified")\n'
            )
            key = root / "key.pem"
            key.write_text("key")
            (payload / "manifest.json").write_text(
                json.dumps({"files": [], "cli_version": "1.6.0"})
            )
            for name in module.MEMBERS[1:]:
                (payload / name).write_text(name)

            host = module.Maintenance.__new__(module.Maintenance)
            host.runtime, host.bundle = runtime, bundle
            host.current = root / "current"
            host.guard = threading.Lock()
            host.verified = {}
            host.release = None
            host.known_cli_digests = set()
            digest = "0" * 64
            metadata = (
                (payload / "manifest.json").read_bytes(),
                digest,
                key,
                None,
            )
            with (
                patch.object(module, "require_root", side_effect=lambda p, k: p.lstat()),
                patch.object(module, "read_root", side_effect=lambda p, n: p.read_bytes()),
                patch.object(host, "payload_metadata", return_value=metadata),
            ):
                result = host.verify_existing(payload, None)

            self.assertEqual(result["version"], "0.6.15")
            self.assertEqual(result["verifier_root"], bundle)


class VerifierSelectionTests(unittest.TestCase):
    """The verifier is also a host module, so it must move with the host files."""

    def chosen_verifier(self, *, installed, keep_existing, verifier_root):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            host = module.Maintenance.__new__(module.Maintenance)
            for name in ("runtime", "bundle", "transaction", "backup"):
                setattr(host, name, root / name)
                (root / name / "scripts").mkdir(parents=True)
            (host.runtime / module.VERIFIER).write_text(installed)
            (host.bundle / module.VERIFIER).write_text('"install-payload"')
            copied = {}
            with (
                patch.object(module, "require_root", side_effect=lambda p, k: p.lstat()),
                patch.object(module, "read_root", side_effect=lambda p, n: p.read_bytes()),
                patch.object(
                    module,
                    "copy_file",
                    side_effect=lambda source, target, *a, **k: copied.__setitem__(target, source),
                ),
                patch.object(host, "phase"),
                patch.object(host, "prepare_egress"),
                patch.object(host, "egress_matches", return_value=False),
            ):
                host.prepare_runtime(
                    keep_existing=keep_existing,
                    verifier_root=getattr(host, verifier_root),
                )
            source = copied[host.transaction / "after/runtime" / module.VERIFIER]
            return source.parent.parent.name

    def test_replaced_host_takes_the_bundle_module(self):
        for installed in (OLD_VERIFIER, '"install-payload"'):
            self.assertEqual(
                self.chosen_verifier(
                    installed=installed, keep_existing=False, verifier_root="runtime"
                ),
                "bundle",
            )

    def test_kept_node_era_host_keeps_its_own_module(self):
        self.assertEqual(
            self.chosen_verifier(
                installed=OLD_VERIFIER, keep_existing=True, verifier_root="bundle"
            ),
            "runtime",
        )

    def test_kept_host_takes_a_newer_verification_policy(self):
        self.assertEqual(
            self.chosen_verifier(
                installed='"install-payload"', keep_existing=True, verifier_root="bundle"
            ),
            "bundle",
        )


if __name__ == "__main__":
    unittest.main()
