import hashlib
import json
import math
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time

from cases import QUICK


BINARY = Path("target/debug/kin-gateway")
IMAGES = ("postgres:18-alpine", "redis:8-alpine", "haproxy:3.0-alpine", "python:3.13-slim-trixie")
FIELDS = r"(?:PG|client|upstream|gateway|scheduler|active)(?:\.[A-Za-z0-9_]+){1,4}|arrived"
VALUE = r"(?:-?\d{1,20}|True|False|None)"


def public_difference(message):
    if re.fullmatch(rf"({FIELDS}) (?:missing|expected {VALUE}, received {VALUE})", message):
        return message
    field = re.match(rf"({FIELDS}) expected ", message)
    if field:
        return f"{field[1]} mismatch (values omitted)"
    if message.startswith("Redis "):
        return "Redis residual keys"
    if message in ("missing prerequisite tool call", "unattributed upstream calls"):
        return message
    if " invalid payload (" in message:
        return "invalid response payload"
    return "validation mismatch (replay locally for details)"


def project(data, code, identity):
    rows = data["results"]
    if (
        data["tier"] != "quick"
        or data["board"] != "local"
        or data["identity"] != identity
        or len(rows) != 40
        or {r["case"] for r in rows} != set(QUICK)
        or any(not re.fullmatch(r"[a-z0-9-]+", r["case"]) for r in rows)
        or type(data["seconds"]) not in (float, int)
        or not math.isfinite(data["seconds"])
    ):
        raise ValueError("invalid quick report")
    results = []
    for row in rows:
        errors = row["errors"]
        missing_tool = errors == ["missing prerequisite tool call"] and "state" not in row
        if not isinstance(errors, list) or row.get("environment"):
            raise ValueError("invalid case observations")
        if not missing_tool and row["state"]["board"] != "local":
            raise ValueError("unexpected execution board")
        item = {"case": row["case"], "errors": [public_difference(e) for e in errors]}
        if errors:
            item["replay"] = (
                f"python3 tools/bench/closed-loop/run.py --binary {BINARY} --board local --case {row['case']}"
            )
        for name in ("status", "calls", "panics"):
            if type(row.get(name)) is int:
                item[name] = row[name]
        for name in ("usage", "ops", "attempts", "holds"):
            if name in row:
                item[name] = len(row[name])
        debit = row.get("debit", {})
        item["debit"] = {k: debit[k] for k in ("requests", "debited", "cost") if type(debit.get(k)) is int}
        results.append(item)
    passed = sum(not row["errors"] for row in results)
    if data["passed"] != passed or code != int(passed != 40):
        raise ValueError("inconsistent quick result")
    return dict(outcome="failed" if code else "passed", passed=passed, seconds=data["seconds"], results=results)


def summary(report):
    if report["outcome"] == "environment":
        return f"🔴 Environment error · {report['stage']} · no complete result"
    mark = "🔴" if report["outcome"] == "failed" else "🟢"
    lines = [f"{mark} {report['passed']}/40 · {report['seconds']}s"]
    for row in report["results"]:
        if row["errors"]:
            differences = list(dict.fromkeys(row["errors"]))[:3]
            lines.append(f"- `{row['case']}` — `{' · '.join(differences)}`")
    return "\n".join(lines)


def main():
    stage = "gateway artifact"
    report = {"tier": "quick", "board": "local", "cost_unit": "0.000000001 USD", "exit_code": None}
    for name in ("head", "base", "merge"):
        report[name] = os.environ[f"LOOP_{name.upper()}"]
    try:
        BINARY.chmod(0o755)
        with BINARY.open("rb") as stream:
            report["identity"] = "sha256:" + hashlib.file_digest(stream, "sha256").hexdigest()
        for image in IMAGES:
            stage = f"docker pull {image}"
            present = subprocess.run(["docker", "image", "inspect", "--format", "{{.Id}}", image], capture_output=True)
            if present.returncode:
                subprocess.run(["docker", "pull", "-q", image], check=True, timeout=90)
        with tempfile.TemporaryDirectory() as tmp:
            raw = Path(tmp) / "quick.json"
            stage = "quick runner"
            command = [sys.executable, "-B", "tools/bench/closed-loop/run.py", "--binary", BINARY, "--report", raw]
            code = subprocess.run(command, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode
            report["exit_code"] = code
            stage = f"quick report validation (runner exit {code})"
            report.update(project(json.loads(raw.read_text()), code, report["identity"]))
    except (OSError, subprocess.SubprocessError, ValueError, TypeError, KeyError):
        report.update(outcome="environment", stage=stage)
    report["total_seconds"] = round(time.time() - float(os.environ["LOOP_STARTED"]), 3)
    Path("closed-loop-quick.json").write_text(json.dumps(report, indent=2) + "\n")
    text = summary(report)
    with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as stream:
        print(f"## closed-loop-quick · local · advisory · {report['total_seconds']}s total\n\n{text}", file=stream)
    print(text)
    if report["outcome"] != "passed":
        print(f"::error title=closed-loop-quick (advisory)::{text.replace(chr(10), '%0A')}")
        return 2 if report["outcome"] == "environment" else 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
