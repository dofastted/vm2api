import json
import os
from pathlib import Path

health = json.loads(Path("/tmp/kin-health.json").read_text())
print("health_ok", health.get("ok"), "status", health.get("status") or health.get("runtime"))

root = Path(
    os.environ.get("KIN_PROJECT_ROOT")
    or ("/opt/vm2api" if Path("/opt/vm2api/src/server.mjs").exists() else "/opt/kin-gateway")
)
needles = {
    root / "src/lib/admin/pricing.mjs": "export function normalizeUsage",
    root / "src/lib/transport/go-worker-client.mjs": "export function usageFromSseEvent",
    root / "src/lib/admin/vm-test-chat.mjs": "function beginTestLog",
    root / "src/server.mjs": "requestLog,",
}
for path, needle in needles.items():
    text = path.read_text()
    print(str(path), "OK" if needle in text else "MISSING")
