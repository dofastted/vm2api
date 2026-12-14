"""Exercise the real blue/green cutover with a stub HAProxy socket."""

import os
from pathlib import Path
import subprocess
import tempfile
import unittest


SCRIPT = Path(__file__).resolve().parents[2] / "deploy/bluegreen/bg-deploy.sh"
DEFS, MARKER, _ = SCRIPT.read_text().partition('\nactive=$(cat ')
if not MARKER:
    raise RuntimeError("blue/green dispatch marker not found")


class CutoverTests(unittest.TestCase):
    def cutover(self, reject):
        with tempfile.TemporaryDirectory() as root:
            state = Path(root)
            (state / "active").write_text("green\n")
            (state / "container").write_text("vm2api-green\n")
            script = DEFS + r'''
socat() {
  local cmd
  read -r cmd
  echo "$cmd" >> calls
  if [[ $cmd == "set server app/$REJECT state "* ]]; then
    printf 'No such server.\n\n'
  else
    printf '\n'
  fi
}
sleep() { :; }
docker() { echo "docker $*" >> calls; }
cutover green blue
'''
            result = subprocess.run(
                ["bash", "-s"], input=script, cwd=root, capture_output=True,
                text=True, timeout=10, env={
                    "PATH": os.environ["PATH"], "BG_PROJECT_DIR": ".",
                    "BG_STATE_DIR": ".", "BG_HAPROXY_STATE": "saved", "REJECT": reject,
                },
            )
            return (result, (state / "calls").read_text(),
                    (state / "active").read_text().strip(),
                    (state / "container").read_text().strip())

    def test_rejected_command_preserves_old_instance(self):
        for color in ("blue", "green"):
            with self.subTest(color=color):
                result, calls, active, container = self.cutover(color)
                self.assertEqual(result.returncode, 3, result.stderr)
                self.assertIn("No such server", result.stderr)
                self.assertEqual(calls.count(f"set server app/{color} "), 5)
                self.assertNotIn("docker ", calls)
                self.assertEqual((active, container), ("green", "vm2api-green"))

    def test_empty_reply_allows_cutover(self):
        result, calls, active, container = self.cutover("none")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("docker kill --signal=TERM vm2api-green", calls)
        self.assertEqual((active, container), ("blue", "vm2api-blue"))
