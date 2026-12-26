#!/usr/bin/env python3
"""Safe, hot-deployable CLI for auditing and reaping vm2api account anomalies.

Stdlib-only (Python 3.8+) so it can be deployed directly onto control-plane
hosts such as lax-vm2api-control-01 without installing pip dependencies.

Covers four production cleanup categories:
  1. Gemini orphan directories (`gemini-*` not in `environments.json`)
  2. Confirmed A-class dead Gemini accounts (`gemini_account_suspended` / `TOS_VIOLATION`)
  3. Un-drained Claude dead accounts (`account_banned` / `credential_revoked`)
  4. Orphan `scheduler_credential_health_states` rows

Safety invariants:
  - Dry-run is the DEFAULT. Mutations require BOTH `--apply` AND `--confirm`.
  - Never disables or deletes any account with `ok_24h > 0`.
  - Never deletes any directory with active processes (`/proc` scan + `lsof` fallback).
  - Always writes a timestamped rollback snapshot (`manifest.json`, `environments.json.bak`,
    and `rollback.sql`) before mutating host files or PostgreSQL state.
"""

from __future__ import annotations

import argparse
import http.client
import json
import os
import re
import secrets
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import time
from dataclasses import dataclass, field
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any, Callable, Dict, Iterable, List, Optional, Sequence, Set, Tuple

GEMINI_DEAD_CODES = frozenset(
    {
        "gemini_account_suspended",
        "tos_violation",
        "TOS_VIOLATION",
        "account_banned",
        "credential_revoked",
    }
)
GEMINI_DEAD_PATTERNS = (
    "gemini_account_suspended",
    "tos_violation",
)
CLAUDE_DEAD_CODES = frozenset({"account_banned", "credential_revoked"})


def utc_now() -> datetime:
    return datetime.now(timezone.utc)


def utc_now_iso() -> str:
    return utc_now().isoformat(timespec="seconds").replace("+00:00", "Z")


def parse_iso_timestamp(raw: Optional[str]) -> Optional[datetime]:
    if not raw or not isinstance(raw, str):
        return None
    text = raw.strip()
    if not text:
        return None
    if text.endswith("Z"):
        text = text[:-1] + "+00:00"
    try:
        dt = datetime.fromisoformat(text)
    except ValueError:
        return None
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=timezone.utc)
    return dt.astimezone(timezone.utc)


def sql_quote(value: Any) -> str:
    if value is None:
        return "NULL"
    if isinstance(value, bool):
        return "TRUE" if value else "FALSE"
    if isinstance(value, (int, float)):
        return str(value)
    text = str(value).replace("'", "''")
    return f"'{text}'"


def format_bytes(num_bytes: int) -> str:
    value = float(max(0, num_bytes))
    for unit in ("B", "KiB", "MiB", "GiB", "TiB"):
        if value < 1024.0 or unit == "TiB":
            if unit == "B":
                return f"{int(value)} B"
            return f"{value:.2f} {unit}"
        value /= 1024.0
    return f"{num_bytes} B"


def dir_size_bytes(path: Path) -> int:
    total = 0
    stack = [path]
    while stack:
        current = stack.pop()
        try:
            with os.scandir(current) as entries:
                for entry in entries:
                    try:
                        if entry.is_symlink():
                            continue
                        if entry.is_dir(follow_symlinks=False):
                            stack.append(Path(entry.path))
                        else:
                            total += entry.stat(follow_symlinks=False).st_size
                    except OSError:
                        continue
        except OSError:
            continue
    return total


def atomic_write_json(target: Path, data: Any, mode: int = 0o600) -> None:
    target.parent.mkdir(parents=True, exist_ok=True)
    staging = target.with_name(f".{target.name}.{secrets.token_hex(8)}")
    try:
        fd = os.open(staging, os.O_WRONLY | os.O_CREAT | os.O_EXCL, mode)
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            json.dump(data, handle, indent=2, sort_keys=True)
            handle.write("\n")
            handle.flush()
            os.fsync(handle.fileno())
        staging.replace(target)
        try:
            dir_fd = os.open(target.parent, os.O_DIRECTORY | os.O_RDONLY)
            try:
                os.fsync(dir_fd)
            finally:
                os.close(dir_fd)
        except OSError:
            pass
    finally:
        if staging.exists():
            try:
                staging.unlink()
            except OSError:
                pass


def atomic_write_text(target: Path, content: str, mode: int = 0o600) -> None:
    target.parent.mkdir(parents=True, exist_ok=True)
    staging = target.with_name(f".{target.name}.{secrets.token_hex(8)}")
    try:
        fd = os.open(staging, os.O_WRONLY | os.O_CREAT | os.O_EXCL, mode)
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            handle.write(content)
            handle.flush()
            os.fsync(handle.fileno())
        staging.replace(target)
    finally:
        if staging.exists():
            try:
                staging.unlink()
            except OSError:
                pass


def find_active_pids_for_dir(
    identifier: str,
    path: Path,
    *,
    proc_root: Path = Path("/proc"),
    use_lsof: bool = True,
) -> List[int]:
    """Return sorted PIDs referencing `path` or `identifier` via /proc and lsof fallback."""
    path_str = os.fspath(path)
    path_prefix = path_str.rstrip(os.sep) + os.sep
    self_pid = os.getpid()
    pids: Set[int] = set()

    if proc_root.is_dir():
        try:
            with os.scandir(proc_root) as entries:
                for entry in entries:
                    if not entry.name.isdigit():
                        continue
                    pid = int(entry.name)
                    if pid == self_pid:
                        continue
                    matched = False
                    try:
                        raw = (proc_root / entry.name / "cmdline").read_bytes()
                        if raw:
                            cmdline = raw.replace(b"\x00", b" ").decode("utf-8", errors="ignore")
                            if path_str in cmdline or (identifier and identifier in cmdline):
                                matched = True
                    except OSError:
                        pass
                    if not matched:
                        try:
                            cwd = os.readlink(proc_root / entry.name / "cwd")
                            if cwd == path_str or cwd.startswith(path_prefix):
                                matched = True
                        except OSError:
                            pass
                    if matched:
                        pids.add(pid)
        except OSError:
            pass

    if use_lsof and not pids and path.is_dir():
        lsof_bin = shutil.which("lsof")
        if lsof_bin:
            try:
                proc = subprocess.run(
                    [lsof_bin, "-t", "+D", path_str],
                    capture_output=True,
                    text=True,
                    timeout=5,
                    check=False,
                )
                for line in proc.stdout.splitlines():
                    line = line.strip()
                    if line.isdigit():
                        pid = int(line)
                        if pid != self_pid:
                            pids.add(pid)
            except (OSError, subprocess.SubprocessError):
                pass

    return sorted(pids)


def is_gemini_host_running(
    socket_path: Optional[Path] = None,
    *,
    proc_root: Path = Path("/proc"),
) -> Tuple[bool, str]:
    """Return (running, reason) if gemini-host.py daemon or its socket is detected."""
    if socket_path is not None and socket_path.exists():
        return True, f"socket exists: {socket_path}"
    self_pid = os.getpid()
    if proc_root.is_dir():
        try:
            with os.scandir(proc_root) as entries:
                for entry in entries:
                    if not entry.name.isdigit():
                        continue
                    pid = int(entry.name)
                    if pid == self_pid:
                        continue
                    try:
                        raw = (proc_root / entry.name / "cmdline").read_bytes()
                        if raw:
                            cmdline = raw.replace(b"\x00", b" ").decode("utf-8", errors="ignore")
                            if "gemini-host.py" in cmdline:
                                return True, f"process pid={pid} running gemini-host.py"
                    except OSError:
                        continue
        except OSError:
            pass
    return False, ""


def terminate_pids(pids: Sequence[int], timeout_sec: float = 3.0) -> None:
    live = [pid for pid in pids if isinstance(pid, int) and pid > 1 and pid != os.getpid()]
    if not live:
        return
    for pid in live:
        try:
            os.kill(pid, signal.SIGTERM)
        except OSError:
            pass
    deadline = time.monotonic() + timeout_sec
    while time.monotonic() < deadline:
        remaining = []
        for pid in live:
            try:
                os.kill(pid, 0)
                remaining.append(pid)
            except OSError:
                pass
        if not remaining:
            return
        live = remaining
        time.sleep(0.1)
    for pid in live:
        try:
            os.kill(pid, signal.SIGKILL)
        except OSError:
            pass


class UnixHTTPConnection(http.client.HTTPConnection):
    def __init__(self, socket_path: str, timeout: float = 15.0) -> None:
        super().__init__("localhost", timeout=timeout)
        self._socket_path = socket_path

    def connect(self) -> None:
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(self.timeout)
        sock.connect(self._socket_path)
        self.sock = sock


class GeminiHostRpcClient:
    """Optional UNIX-socket RPC client for talking to a live gemini-host.py daemon."""

    def __init__(self, socket_path: Optional[Path]) -> None:
        self.socket_path = socket_path

    def available(self) -> bool:
        return bool(self.socket_path and self.socket_path.exists())

    def call(self, operation: str, body: Dict[str, Any]) -> Tuple[int, Dict[str, Any]]:
        if not self.socket_path or not self.socket_path.exists():
            raise FileNotFoundError(f"gemini-host socket not found: {self.socket_path}")
        payload = json.dumps(body).encode("utf-8")
        conn = UnixHTTPConnection(str(self.socket_path), timeout=20.0)
        try:
            conn.request(
                "POST",
                f"/{operation.lstrip('/')}",
                body=payload,
                headers={
                    "Content-Type": "application/json",
                    "Content-Length": str(len(payload)),
                },
            )
            resp = conn.getresponse()
            raw = resp.read()
            data = json.loads(raw.decode("utf-8")) if raw else {}
            return resp.status, data if isinstance(data, dict) else {"raw": data}
        finally:
            conn.close()


class PgClient:
    """Thin stdlib-only PostgreSQL client wrapping `psql` (direct or via `docker exec`)."""

    def __init__(self, base_cmd: List[str]) -> None:
        self.base_cmd = list(base_cmd)

    @classmethod
    def detect(
        cls,
        *,
        pg_cmd: Optional[str] = None,
        dsn: Optional[str] = None,
        pg_container: Optional[str] = None,
        pg_user: str = "vm2api",
        pg_db: str = "vm2api",
    ) -> Optional["PgClient"]:
        if pg_cmd:
            return cls(shlex.split(pg_cmd))
        if dsn:
            return cls(["psql", dsn])
        if pg_container:
            return cls(["docker", "exec", "-i", pg_container, "psql", "-U", pg_user, "-d", pg_db])
        env_dsn = os.environ.get("DATABASE_URL")
        if env_dsn:
            return cls(["psql", env_dsn])
        docker_bin = shutil.which("docker")
        if docker_bin:
            try:
                proc = subprocess.run(
                    [docker_bin, "ps", "--format", "{{.Names}}\t{{.Image}}"],
                    capture_output=True,
                    text=True,
                    timeout=5,
                    check=False,
                )
                if proc.returncode == 0:
                    for line in proc.stdout.splitlines():
                        parts = line.split("\t")
                        if len(parts) == 2:
                            name, image = parts[0].strip(), parts[1].strip().lower()
                            if "postgres" in image or "postgres" in name.lower() or "pg" in name.lower():
                                return cls(
                                    [docker_bin, "exec", "-i", name, "psql", "-U", pg_user, "-d", pg_db]
                                )
            except (OSError, subprocess.SubprocessError):
                pass
        if shutil.which("psql"):
            return cls(["psql", "-U", pg_user, "-d", pg_db])
        return None

    def query_json(self, sql: str) -> List[Dict[str, Any]]:
        wrapped = f"SELECT COALESCE(json_agg(row_to_json(_q)), '[]'::json) FROM ({sql.rstrip().rstrip(';')}) _q;"
        cmd = [*self.base_cmd, "-X", "-q", "-t", "-A", "-v", "ON_ERROR_STOP=1"]
        proc = subprocess.run(
            cmd,
            input=wrapped,
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )
        if proc.returncode != 0:
            raise RuntimeError(
                f"PostgreSQL query failed (rc={proc.returncode}): {proc.stderr.strip() or proc.stdout.strip()}"
            )
        output = proc.stdout.strip()
        if not output:
            return []
        parsed = json.loads(output)
        return parsed if isinstance(parsed, list) else []

    def execute_sql(self, sql: str) -> str:
        cmd = [*self.base_cmd, "-X", "-q", "-v", "ON_ERROR_STOP=1"]
        proc = subprocess.run(
            cmd,
            input=sql,
            capture_output=True,
            text=True,
            timeout=120,
            check=False,
        )
        if proc.returncode != 0:
            raise RuntimeError(
                f"PostgreSQL execute failed (rc={proc.returncode}): {proc.stderr.strip() or proc.stdout.strip()}"
            )
        return proc.stdout

    def table_exists(self, table_name: str) -> bool:
        rows = self.query_json(f"SELECT to_regclass({sql_quote(table_name)}) IS NOT NULL AS exists")
        return bool(rows and rows[0].get("exists"))


def _matches_gemini_dead_signal(text: Optional[str]) -> bool:
    if not text or not isinstance(text, str):
        return False
    lower = text.lower()
    return any(pat in lower for pat in GEMINI_DEAD_PATTERNS)


def _env_has_local_dead_signal(env: Dict[str, Any]) -> Tuple[bool, Optional[str]]:
    account = env.get("account")
    if isinstance(account, dict):
        for key in ("error_code", "code", "reason", "error_message", "message"):
            val = account.get(key)
            if isinstance(val, str) and (val in GEMINI_DEAD_CODES or _matches_gemini_dead_signal(val)):
                return True, f"env.account.{key}={val[:120]}"
    return False, None


def load_environments_json(gemini_dir: Path) -> Tuple[Optional[Dict[str, Any]], Optional[Path]]:
    state_file = gemini_dir / "environments.json"
    if not state_file.exists():
        return None, None
    data = json.loads(state_file.read_text(encoding="utf-8"))
    if not isinstance(data, dict):
        raise ValueError(f"Expected JSON object in {state_file}")
    return data, state_file


def fetch_ok_24h_counts(pg: PgClient) -> Dict[str, int]:
    """Compute per-account successful request counts in the last 24 hours.

    Checks both `usage_logs` and `request_attempts` when present and takes the
    maximum per account so any observed 24h success triggers the safety guard.
    """
    cutoff_iso = (utc_now() - timedelta(hours=24)).isoformat(timespec="seconds").replace("+00:00", "Z")
    counts: Dict[str, int] = {}

    if pg.table_exists("usage_logs"):
        rows = pg.query_json(
            f"""
            SELECT COALESCE(final_account_id, account_id) AS acc_id, COUNT(*)::bigint AS ok_cnt
            FROM usage_logs
            WHERE created_at >= {sql_quote(cutoff_iso)}
              AND COALESCE(final_account_id, account_id) IS NOT NULL
              AND (
                (status BETWEEN 200 AND 299)
                OR final_state IN ('completed', 'ok', 'success')
              )
            GROUP BY 1
            """
        )
        for row in rows:
            acc_id = row.get("acc_id")
            if acc_id:
                counts[str(acc_id)] = max(counts.get(str(acc_id), 0), int(row.get("ok_cnt") or 0))

    if pg.table_exists("request_attempts"):
        rows = pg.query_json(
            f"""
            SELECT account_id AS acc_id, COUNT(*)::bigint AS ok_cnt
            FROM request_attempts
            WHERE started_at >= {sql_quote(cutoff_iso)}
              AND account_id IS NOT NULL
              AND (
                (upstream_status BETWEEN 200 AND 299)
                OR terminal_state IN ('completed', 'ok', 'success')
              )
            GROUP BY 1
            """
        )
        for row in rows:
            acc_id = row.get("acc_id")
            if acc_id:
                counts[str(acc_id)] = max(counts.get(str(acc_id), 0), int(row.get("ok_cnt") or 0))

    return counts


def fetch_pg_dead_gemini_signals(pg: PgClient) -> Dict[str, List[str]]:
    signals: Dict[str, List[str]] = {}
    if pg.table_exists("scheduler_credential_health_states"):
        rows = pg.query_json(
            """
            SELECT node_id, code, source, history_json
            FROM scheduler_credential_health_states
            WHERE node_type = 'gemini_env'
              AND (
                code IN ('gemini_account_suspended', 'tos_violation', 'TOS_VIOLATION', 'account_banned', 'credential_revoked')
                OR history_json ILIKE '%TOS_VIOLATION%'
                OR history_json ILIKE '%gemini_account_suspended%'
              )
            """
        )
        for row in rows:
            node_id = str(row.get("node_id") or "")
            if not node_id:
                continue
            code = row.get("code") or ""
            source = row.get("source") or ""
            signals.setdefault(node_id, []).append(f"health_state(code={code},source={source})")

    if pg.table_exists("usage_logs"):
        cutoff_iso = (utc_now() - timedelta(days=7)).isoformat(timespec="seconds").replace("+00:00", "Z")
        rows = pg.query_json(
            f"""
            SELECT DISTINCT COALESCE(final_account_id, account_id) AS node_id,
                   COALESCE(error_code, '') AS error_code
            FROM usage_logs
            WHERE created_at >= {sql_quote(cutoff_iso)}
              AND COALESCE(final_account_id, account_id) LIKE 'gemini-%'
              AND (
                error_code IN ('gemini_account_suspended', 'tos_violation', 'TOS_VIOLATION')
                OR error_message ILIKE '%TOS_VIOLATION%'
                OR error_message ILIKE '%gemini_account_suspended%'
              )
            """
        )
        for row in rows:
            node_id = str(row.get("node_id") or "")
            if node_id:
                signals.setdefault(node_id, []).append(
                    f"usage_logs(error_code={row.get('error_code') or 'TOS_VIOLATION'})"
                )
    return signals


def fetch_undrained_claude_candidates(pg: PgClient) -> List[Dict[str, Any]]:
    if not (pg.table_exists("accounts") and pg.table_exists("scheduler_credential_health_states")):
        return []
    return pg.query_json(
        """
        SELECT DISTINCT ON (a.id)
               a.id,
               a.email,
               a.name,
               a.platform,
               a.status,
               a.schedulable,
               a.updated_at,
               h.code AS health_code,
               h.source AS health_source,
               h.observed_at_ms
        FROM accounts a
        JOIN scheduler_credential_health_states h
          ON h.node_type IN ('account', 'claude_vm') AND (h.node_id = a.id OR h.node_id = a.vm_id)
        WHERE a.status = 'active'
          AND a.schedulable::text IN ('1', 'true', 't')
          AND a.deleted_at IS NULL
          AND h.code IN ('account_banned', 'credential_revoked')
        ORDER BY a.id, h.observed_at_ms DESC
        """
    )


def fetch_orphan_health_rows(
    pg: PgClient,
    known_gemini_env_ids: Optional[Set[str]],
) -> List[Dict[str, Any]]:
    if not pg.table_exists("scheduler_credential_health_states"):
        return []
    orphans: List[Dict[str, Any]] = []

    if pg.table_exists("accounts"):
        acct_orphans = pg.query_json(
            """
            SELECT h.node_type, h.node_id, h.axis, h.scope_kind, h.scope_id,
                   h.channel, h.code, h.source, h.observed_at_ms, h.until_ms,
                   h.confirm_deadline_ms, h.history_json, h.updated_at
            FROM scheduler_credential_health_states h
            LEFT JOIN accounts a
              ON (a.id = h.node_id OR a.vm_id = h.node_id) AND a.deleted_at IS NULL
            WHERE h.node_type IN ('account', 'claude_vm')
              AND a.id IS NULL
            ORDER BY h.node_id, h.axis, h.scope_kind, h.scope_id
            """
        )
        for row in acct_orphans:
            row["orphan_reason"] = "account_missing_or_deleted"
            orphans.append(row)

    if known_gemini_env_ids is not None:
        gemini_rows = pg.query_json(
            """
            SELECT node_type, node_id, axis, scope_kind, scope_id,
                   channel, code, source, observed_at_ms, until_ms,
                   confirm_deadline_ms, history_json, updated_at
            FROM scheduler_credential_health_states
            WHERE node_type = 'gemini_env'
            ORDER BY node_id, axis, scope_kind, scope_id
            """
        )
        for row in gemini_rows:
            if str(row.get("node_id") or "") not in known_gemini_env_ids:
                row["orphan_reason"] = "gemini_env_not_in_environments_json"
                orphans.append(row)

    return orphans


def build_rollback_sql(
    claude_updates: Sequence[Dict[str, Any]],
    deleted_health_rows: Sequence[Dict[str, Any]],
) -> str:
    lines = [
        f"-- Rollback SQL generated by reap-account-anomalies.py at {utc_now_iso()}",
        "BEGIN;",
    ]
    for acc in claude_updates:
        sched_val = acc.get("schedulable")
        if isinstance(sched_val, bool):
            sched_sql = "TRUE" if sched_val else "FALSE"
        else:
            sched_sql = str(int(sched_val)) if sched_val is not None else "1"
        lines.append(
            "UPDATE accounts SET "
            f"status = {sql_quote(acc.get('status', 'active'))}, "
            f"schedulable = {sched_sql}, "
            f"updated_at = {sql_quote(acc.get('updated_at'))} "
            f"WHERE id = {sql_quote(acc['id'])};"
        )
    for row in deleted_health_rows:
        lines.append(
            "INSERT INTO scheduler_credential_health_states "
            "(node_type, node_id, axis, scope_kind, scope_id, channel, code, source, "
            "observed_at_ms, until_ms, confirm_deadline_ms, history_json, updated_at) "
            "VALUES ("
            f"{sql_quote(row.get('node_type'))}, "
            f"{sql_quote(row.get('node_id'))}, "
            f"{sql_quote(row.get('axis'))}, "
            f"{sql_quote(row.get('scope_kind', 'account'))}, "
            f"{sql_quote(row.get('scope_id', ''))}, "
            f"{sql_quote(row.get('channel', ''))}, "
            f"{sql_quote(row.get('code', ''))}, "
            f"{sql_quote(row.get('source', ''))}, "
            f"{int(row.get('observed_at_ms') or 0)}, "
            f"{int(row.get('until_ms') or 0)}, "
            f"{int(row.get('confirm_deadline_ms') or 0)}, "
            f"{sql_quote(row.get('history_json', '[]'))}, "
            f"{sql_quote(row.get('updated_at', utc_now_iso()))}"
            ") ON CONFLICT (node_type, node_id, axis, scope_kind, scope_id) DO NOTHING;"
        )
    lines.append("COMMIT;")
    return "\n".join(lines) + "\n"


def build_apply_sql(
    claude_updates: Sequence[Dict[str, Any]],
    deleted_health_rows: Sequence[Dict[str, Any]],
    now_iso: str,
) -> str:
    lines = ["BEGIN;"]
    for acc in claude_updates:
        lines.append(
            "UPDATE accounts SET "
            "status = 'disabled', "
            "schedulable = 0, "
            f"updated_at = {sql_quote(now_iso)} "
            f"WHERE id = {sql_quote(acc['id'])} "
            "AND status = 'active' "
            "AND deleted_at IS NULL;"
        )
    for row in deleted_health_rows:
        lines.append(
            "DELETE FROM scheduler_credential_health_states "
            f"WHERE node_type = {sql_quote(row['node_type'])} "
            f"AND node_id = {sql_quote(row['node_id'])} "
            f"AND axis = {sql_quote(row['axis'])} "
            f"AND scope_kind = {sql_quote(row.get('scope_kind', 'account'))} "
            f"AND scope_id = {sql_quote(row.get('scope_id', ''))};"
        )
    lines.append("COMMIT;")
    return "\n".join(lines) + "\n"


def scan_gemini_orphan_dirs(
    gemini_dir: Path,
    environments: Dict[str, Any],
    *,
    pid_finder: Callable[[str, Path], List[int]] = find_active_pids_for_dir,
) -> Tuple[List[Dict[str, Any]], List[Dict[str, Any]]]:
    eligible: List[Dict[str, Any]] = []
    skipped: List[Dict[str, Any]] = []
    if not gemini_dir.is_dir():
        return eligible, skipped
    now_dt = utc_now()
    for entry in sorted(gemini_dir.iterdir(), key=lambda p: p.name):
        if not entry.name.startswith("gemini-"):
            continue
        if entry.name in environments:
            continue
        try:
            if entry.is_symlink() or not entry.is_dir():
                continue
            st = entry.stat()
        except OSError:
            continue
        mtime_dt = datetime.fromtimestamp(st.st_mtime, tz=timezone.utc)
        age_hours = max(0.0, (now_dt - mtime_dt).total_seconds() / 3600.0)
        pids = pid_finder(entry.name, entry)
        record = {
            "id": entry.name,
            "path": str(entry),
            "size_bytes": dir_size_bytes(entry),
            "mtime_iso": mtime_dt.isoformat(timespec="seconds").replace("+00:00", "Z"),
            "age_hours": round(age_hours, 2),
            "has_active_process": bool(pids),
            "active_pids": pids,
        }
        if pids:
            skipped.append({**record, "reason": "active_process"})
        else:
            eligible.append(record)
    return eligible, skipped


def scan_dead_gemini_accounts(
    gemini_dir: Path,
    environments: Dict[str, Any],
    pg_signals: Dict[str, List[str]],
    ok_24h_map: Dict[str, int],
    *,
    grace_hours: float = 72.0,
    delete_expired_dirs: bool = False,
    pid_finder: Callable[[str, Path], List[int]] = find_active_pids_for_dir,
) -> Tuple[List[Dict[str, Any]], List[Dict[str, Any]]]:
    eligible: List[Dict[str, Any]] = []
    skipped: List[Dict[str, Any]] = []
    now_dt = utc_now()

    for env_id, env in sorted(environments.items()):
        if not isinstance(env, dict):
            continue
        auth_state = str(env.get("auth_state") or "")
        if auth_state == "disabled":
            continue

        reasons: List[str] = list(pg_signals.get(env_id, ()))
        local_dead, local_reason = _env_has_local_dead_signal(env)
        if local_dead and local_reason:
            reasons.append(local_reason)
        if not reasons:
            continue

        ok_24h = int(ok_24h_map.get(env_id, 0))
        env_dir = gemini_dir / env_id
        updated_dt = parse_iso_timestamp(env.get("updated_at"))
        if updated_dt is None and env_dir.is_dir():
            try:
                updated_dt = datetime.fromtimestamp(env_dir.stat().st_mtime, tz=timezone.utc)
            except OSError:
                updated_dt = None
        age_hours = (
            round(max(0.0, (now_dt - updated_dt).total_seconds() / 3600.0), 2)
            if updated_dt is not None
            else 0.0
        )
        pids = pid_finder(env_id, env_dir) if env_dir.is_dir() else []
        size_b = dir_size_bytes(env_dir) if env_dir.is_dir() else 0
        can_delete_dir = bool(
            delete_expired_dirs
            and env_dir.is_dir()
            and age_hours >= grace_hours
            and ok_24h == 0
            and not pids
        )

        record = {
            "id": env_id,
            "name": env.get("name") or "",
            "auth_state": auth_state,
            "proxy_id": env.get("proxy_id"),
            "ok_24h": ok_24h,
            "signals": reasons,
            "age_hours": age_hours,
            "dir_exists": env_dir.is_dir(),
            "dir_size_bytes": size_b,
            "active_pids": pids,
            "will_delete_dir": can_delete_dir,
        }
        if ok_24h > 0:
            skipped.append({**record, "reason": "ok_24h_nonzero"})
        else:
            eligible.append(record)

    return eligible, skipped


def filter_undrained_claude_accounts(
    candidates: Sequence[Dict[str, Any]],
    ok_24h_map: Dict[str, int],
) -> Tuple[List[Dict[str, Any]], List[Dict[str, Any]]]:
    eligible: List[Dict[str, Any]] = []
    skipped: List[Dict[str, Any]] = []
    for row in candidates:
        acc_id = str(row.get("id") or "")
        if not acc_id:
            continue
        ok_24h = int(ok_24h_map.get(acc_id, 0))
        record = {**row, "ok_24h": ok_24h}
        if ok_24h > 0:
            skipped.append({**record, "reason": "ok_24h_nonzero"})
        else:
            eligible.append(record)
    return eligible, skipped


@dataclass
class ReaperConfig:
    dry_run: bool = True
    gemini_dir: Path = Path("/var/lib/vm2api-gemini")
    gemini_socket: Optional[Path] = Path("/run/vm2api-gemini/host.sock")
    grace_hours: float = 72.0
    delete_expired_dirs: bool = False
    snapshot_dir: Optional[Path] = None
    skip_pg: bool = False
    allow_offline_file_edit: bool = False

    def effective_snapshot_dir(self) -> Path:
        if self.snapshot_dir is not None:
            return self.snapshot_dir
        return self.gemini_dir / ".reaper-snapshots"


def run_reaper(
    config: ReaperConfig,
    *,
    pg: Optional[PgClient] = None,
    rpc: Optional[GeminiHostRpcClient] = None,
    pid_finder: Callable[[str, Path], List[int]] = find_active_pids_for_dir,
    ok_24h_override: Optional[Dict[str, int]] = None,
    daemon_detector: Optional[Callable[[Optional[Path]], Tuple[bool, str]]] = None,
) -> Dict[str, Any]:
    started_at = utc_now_iso()
    warnings: List[str] = []
    errors: List[str] = []
    detect_daemon = daemon_detector if daemon_detector is not None else is_gemini_host_running

    environments, state_file = load_environments_json(config.gemini_dir)
    environments_loaded = environments is not None
    if environments is None:
        environments = {}
        warnings.append(f"environments.json not found under {config.gemini_dir}")

    ok_24h_map: Dict[str, int] = dict(ok_24h_override or {})
    pg_dead_gemini_signals: Dict[str, List[str]] = {}
    claude_candidates: List[Dict[str, Any]] = []
    orphan_health_rows: List[Dict[str, Any]] = []

    pg_missing_in_apply = False
    if pg is not None and not config.skip_pg:
        if ok_24h_override is None:
            ok_24h_map = fetch_ok_24h_counts(pg)
        pg_dead_gemini_signals = fetch_pg_dead_gemini_signals(pg)
        claude_candidates = fetch_undrained_claude_candidates(pg)
        known_gemini_ids = set(environments.keys()) if environments_loaded else None
        orphan_health_rows = fetch_orphan_health_rows(pg, known_gemini_ids)
    elif not config.skip_pg:
        warnings.append("PostgreSQL client not configured/detected; skipping DB-backed checks")
        if not config.dry_run and ok_24h_override is None:
            pg_missing_in_apply = True
            errors.append(
                "fail-closed: PostgreSQL unavailable in apply mode; refusing to mutate "
                "dead_gemini_accounts without verifying ok_24h == 0 (pass --skip-pg to override)"
            )

    # 1. Gemini orphan directories
    orphan_dirs_eligible, orphan_dirs_skipped = scan_gemini_orphan_dirs(
        config.gemini_dir,
        environments,
        pid_finder=pid_finder,
    )

    # 2. Confirmed A-class dead Gemini accounts
    if pg_missing_in_apply:
        dead_gemini_eligible, dead_gemini_skipped = [], []
    else:
        dead_gemini_eligible, dead_gemini_skipped = scan_dead_gemini_accounts(
            config.gemini_dir,
            environments,
            pg_dead_gemini_signals,
            ok_24h_map,
            grace_hours=config.grace_hours,
            delete_expired_dirs=config.delete_expired_dirs,
            pid_finder=pid_finder,
        )

    # 3. Un-drained Claude dead accounts
    claude_eligible, claude_skipped = filter_undrained_claude_accounts(
        claude_candidates,
        ok_24h_map,
    )

    # 4. Orphan scheduler_credential_health_states rows
    health_eligible = list(orphan_health_rows)

    result: Dict[str, Any] = {
        "started_at": started_at,
        "completed_at": None,
        "mode": "dry_run" if config.dry_run else "apply",
        "dry_run": config.dry_run,
        "gemini_dir": str(config.gemini_dir),
        "grace_hours": config.grace_hours,
        "delete_expired_dirs": config.delete_expired_dirs,
        "snapshot_dir": None,
        "snapshot_files": {},
        "warnings": warnings,
        "errors": errors,
        "categories": {
            "gemini_orphan_dirs": {
                "eligible": orphan_dirs_eligible,
                "applied": [],
                "skipped": orphan_dirs_skipped,
                "freed_bytes": 0,
                "reclaimable_bytes": sum(item["size_bytes"] for item in orphan_dirs_eligible),
            },
            "dead_gemini_accounts": {
                "eligible": dead_gemini_eligible,
                "applied": [],
                "skipped": dead_gemini_skipped,
                "deleted_dirs": [],
                "freed_bytes": 0,
            },
            "undrained_claude_accounts": {
                "eligible": claude_eligible,
                "applied": [],
                "skipped": claude_skipped,
            },
            "orphan_health_states": {
                "eligible": health_eligible,
                "applied": [],
                "skipped": [],
            },
        },
    }

    has_any_work = bool(
        orphan_dirs_eligible or dead_gemini_eligible or claude_eligible or health_eligible
    )

    if config.dry_run or not has_any_work:
        result["completed_at"] = utc_now_iso()
        return result

    # --- APPLY MODE ---
    ts_slug = utc_now().strftime("%Y%m%dT%H%M%SZ")
    run_snap_dir = config.effective_snapshot_dir() / f"reap-{ts_slug}-{secrets.token_hex(4)}"
    run_snap_dir.mkdir(parents=True, exist_ok=True)
    result["snapshot_dir"] = str(run_snap_dir)

    # 0a. Always write rollback snapshot manifest BEFORE mutating anything
    manifest_path = run_snap_dir / "manifest.json"
    atomic_write_json(
        manifest_path,
        {
            "created_at": utc_now_iso(),
            "gemini_dir": str(config.gemini_dir),
            "grace_hours": config.grace_hours,
            "delete_expired_dirs": config.delete_expired_dirs,
            "planned": {
                "gemini_orphan_dirs": orphan_dirs_eligible,
                "dead_gemini_accounts": dead_gemini_eligible,
                "undrained_claude_accounts": claude_eligible,
                "orphan_health_states": health_eligible,
            },
        },
    )
    result["snapshot_files"]["manifest"] = str(manifest_path)

    # 0b. Backup environments.json before any host mutation
    if state_file is not None and state_file.exists():
        env_bak = run_snap_dir / "environments.json.bak"
        shutil.copy2(state_file, env_bak)
        result["snapshot_files"]["environments_backup"] = str(env_bak)

    # 0c. Write rollback.sql BEFORE any PostgreSQL mutation
    if pg is not None and not config.skip_pg and (claude_eligible or health_eligible):
        rollback_sql_path = run_snap_dir / "rollback.sql"
        rollback_sql = build_rollback_sql(claude_eligible, health_eligible)
        atomic_write_text(rollback_sql_path, rollback_sql)
        result["snapshot_files"]["rollback_sql"] = str(rollback_sql_path)

    rpc_client = rpc if rpc is not None else GeminiHostRpcClient(config.gemini_socket)
    rpc_available = rpc_client.available()

    # Execute Category 1: Gemini orphan dirs
    cat1 = result["categories"]["gemini_orphan_dirs"]
    if orphan_dirs_eligible:
        cat1_handled_via_rpc = False
        cat1_rpc_error: Optional[str] = None
        if rpc_available:
            try:
                status_code, rpc_data = rpc_client.call(
                    "reap_orphan_dirs",
                    {"dry_run": False, "ids": [item["id"] for item in orphan_dirs_eligible]},
                )
                if 200 <= status_code < 300:
                    cat1_handled_via_rpc = True
                    if isinstance(rpc_data, dict) and "reaped" in rpc_data:
                        for r_item in rpc_data.get("reaped", []):
                            cat1["applied"].append({**r_item, "reaped_via": "host_rpc"})
                        for s_item in rpc_data.get("skipped", []):
                            cat1["skipped"].append(s_item)
                        cat1["freed_bytes"] += int(
                            rpc_data.get("freed_bytes")
                            or sum(int(x.get("size_bytes") or 0) for x in rpc_data.get("reaped", []))
                        )
                    else:
                        for item in orphan_dirs_eligible:
                            cat1["applied"].append({**item, "reaped_via": "host_rpc"})
                            cat1["freed_bytes"] += int(item["size_bytes"])
                else:
                    cat1_rpc_error = f"HTTP {status_code}: {rpc_data}"
            except Exception as exc:
                cat1_rpc_error = str(exc)

        if not cat1_handled_via_rpc:
            daemon_running, daemon_reason = detect_daemon(config.gemini_socket)
            if (daemon_running or rpc_available) and not config.allow_offline_file_edit:
                err_detail = (
                    f"reap_orphan_dirs RPC failed ({cat1_rpc_error})"
                    if cat1_rpc_error
                    else f"gemini-host daemon appears running ({daemon_reason}) but RPC is unavailable"
                )
                errors.append(
                    f"Refusing direct orphan dir deletion: {err_detail}. "
                    "Pass --allow-offline-file-edit only during offline maintenance."
                )
                for item in orphan_dirs_eligible:
                    cat1["skipped"].append({**item, "reason": "rpc_unavailable_daemon_running"})
            else:
                if cat1_rpc_error:
                    warnings.append(
                        f"Host RPC reap_orphan_dirs failed ({cat1_rpc_error}); falling back to local rmtree"
                    )
                for item in orphan_dirs_eligible:
                    item_path = Path(item["path"])
                    if item["id"] in environments:
                        cat1["skipped"].append({**item, "reason": "in_environments"})
                        continue
                    live_pids = pid_finder(item["id"], item_path)
                    if live_pids:
                        cat1["skipped"].append(
                            {
                                **item,
                                "has_active_process": True,
                                "active_pids": live_pids,
                                "reason": "active_process",
                            }
                        )
                        continue
                    if item_path.exists():
                        shutil.rmtree(item_path)
                    cat1["applied"].append({**item, "reaped_via": "local_fs"})
                    cat1["freed_bytes"] += int(item["size_bytes"])

    # Execute Category 2: Confirmed A-class dead Gemini accounts
    cat2 = result["categories"]["dead_gemini_accounts"]
    env_mutated = False
    now_iso = utc_now_iso()

    if dead_gemini_eligible:
        if rpc_available:
            for item in dead_gemini_eligible:
                env_id = item["id"]
                if int(item.get("ok_24h", 0)) > 0:
                    cat2["skipped"].append({**item, "reason": "ok_24h_nonzero"})
                    continue

                env_dir = config.gemini_dir / env_id
                wants_delete = bool(
                    item.get("will_delete_dir")
                    and config.delete_expired_dirs
                    and int(item.get("ok_24h", 0)) == 0
                )
                if wants_delete and env_dir.is_dir():
                    live_pids = pid_finder(env_id, env_dir)
                    if live_pids:
                        warnings.append(
                            f"Skipped deleting dir for {env_id}: active processes detected ({live_pids}); "
                            "falling back to disable RPC"
                        )
                        wants_delete = False

                rpc_op = "delete" if wants_delete else "disable"
                rpc_body = {"id": env_id} if wants_delete else {"id": env_id, "clear_proxy_id": True}
                rpc_ok = False
                rpc_err: Optional[str] = None
                try:
                    status_code, rpc_data = rpc_client.call(rpc_op, rpc_body)
                    if 200 <= status_code < 300:
                        rpc_ok = True
                    else:
                        rpc_err = f"HTTP {status_code}: {rpc_data}"
                except Exception as exc:
                    rpc_err = str(exc)

                if rpc_ok:
                    deleted_dir = bool(wants_delete)
                    if deleted_dir:
                        cat2["deleted_dirs"].append(env_id)
                        cat2["freed_bytes"] += int(item.get("dir_size_bytes") or 0)
                    cat2["applied"].append(
                        {
                            **item,
                            "disabled_via": "host_rpc",
                            "rpc_operation": rpc_op,
                            "deleted_dir": deleted_dir,
                        }
                    )
                    continue

                # RPC failed while RPC was available (daemon live): fail-closed unless offline edit explicitly allowed
                if not config.allow_offline_file_edit:
                    errors.append(
                        f"Refusing direct environments.json edit for {env_id}: host RPC {rpc_op} failed ({rpc_err}). "
                        "Pass --allow-offline-file-edit only during offline maintenance."
                    )
                    cat2["skipped"].append({**item, "reason": "rpc_failed_daemon_running"})
                    continue

                warnings.append(
                    f"Host RPC {rpc_op} failed for {env_id} ({rpc_err}); falling back to offline file edit"
                )
                pids = pid_finder(env_id, env_dir) if env_dir.is_dir() else []
                if pids:
                    terminate_pids(pids)
                if env_id in environments and isinstance(environments[env_id], dict):
                    environments[env_id]["auth_state"] = "disabled"
                    environments[env_id]["proxy_id"] = None
                    environments[env_id]["updated_at"] = now_iso
                    env_mutated = True
                deleted_dir = False
                if wants_delete and env_dir.is_dir():
                    live_pids = pid_finder(env_id, env_dir)
                    if not live_pids and int(item.get("ok_24h", 0)) == 0:
                        shutil.rmtree(env_dir)
                        environments.pop(env_id, None)
                        env_mutated = True
                        deleted_dir = True
                        cat2["deleted_dirs"].append(env_id)
                        cat2["freed_bytes"] += int(item.get("dir_size_bytes") or 0)
                cat2["applied"].append(
                    {**item, "disabled_via": "environments_json", "deleted_dir": deleted_dir}
                )
        else:
            daemon_running, daemon_reason = detect_daemon(config.gemini_socket)
            if daemon_running and not config.allow_offline_file_edit:
                errors.append(
                    f"Refusing direct environments.json edit: gemini-host daemon appears running "
                    f"({daemon_reason}) but RPC is unavailable. Fix RPC connectivity or pass "
                    "--allow-offline-file-edit only during offline maintenance."
                )
                for item in dead_gemini_eligible:
                    cat2["skipped"].append({**item, "reason": "rpc_unavailable_daemon_running"})
            else:
                for item in dead_gemini_eligible:
                    env_id = item["id"]
                    if int(item.get("ok_24h", 0)) > 0:
                        cat2["skipped"].append({**item, "reason": "ok_24h_nonzero"})
                        continue

                    env_dir = config.gemini_dir / env_id
                    pids = pid_finder(env_id, env_dir) if env_dir.is_dir() else []
                    if pids:
                        terminate_pids(pids)

                    if env_id in environments and isinstance(environments[env_id], dict):
                        environments[env_id]["auth_state"] = "disabled"
                        environments[env_id]["proxy_id"] = None
                        environments[env_id]["updated_at"] = now_iso
                        env_mutated = True

                    deleted_dir = False
                    if item.get("will_delete_dir") and config.delete_expired_dirs and env_dir.is_dir():
                        live_pids = pid_finder(env_id, env_dir)
                        if not live_pids and int(item.get("ok_24h", 0)) == 0:
                            shutil.rmtree(env_dir)
                            environments.pop(env_id, None)
                            env_mutated = True
                            deleted_dir = True
                            cat2["deleted_dirs"].append(env_id)
                            cat2["freed_bytes"] += int(item.get("dir_size_bytes") or 0)
                        else:
                            warnings.append(
                                f"Skipped deleting dir for {env_id}: active processes detected ({live_pids})"
                            )

                    cat2["applied"].append(
                        {**item, "disabled_via": "environments_json", "deleted_dir": deleted_dir}
                    )

    if env_mutated and state_file is not None:
        atomic_write_json(state_file, environments, mode=0o600)

    # Execute Categories 3 & 4 in a single PG transaction
    if pg is not None and not config.skip_pg and (claude_eligible or health_eligible):
        apply_sql = build_apply_sql(claude_eligible, health_eligible, now_iso)
        pg.execute_sql(apply_sql)
        result["categories"]["undrained_claude_accounts"]["applied"] = list(claude_eligible)
        result["categories"]["orphan_health_states"]["applied"] = list(health_eligible)

    result["completed_at"] = utc_now_iso()
    return result


def render_markdown_report(report: Dict[str, Any]) -> str:
    cats = report["categories"]
    c1 = cats["gemini_orphan_dirs"]
    c2 = cats["dead_gemini_accounts"]
    c3 = cats["undrained_claude_accounts"]
    c4 = cats["orphan_health_states"]

    mode_label = "DRY-RUN (no mutations performed)" if report["dry_run"] else "APPLY (mutations executed)"
    lines = [
        "# Account Anomaly Reaper Report",
        "",
        f"- **Mode**: `{mode_label}`",
        f"- **Started**: `{report['started_at']}`",
        f"- **Completed**: `{report['completed_at']}`",
        f"- **Gemini Dir**: `{report['gemini_dir']}`",
        f"- **Grace Hours**: `{report['grace_hours']}`",
        f"- **Delete Expired Dirs**: `{report['delete_expired_dirs']}`",
    ]
    if report.get("snapshot_dir"):
        lines.append(f"- **Snapshot Dir**: `{report['snapshot_dir']}`")
    if report.get("warnings"):
        lines.append("")
        lines.append("## Warnings")
        for warn in report["warnings"]:
            lines.append(f"- {warn}")
    if report.get("errors"):
        lines.append("")
        lines.append("## Errors")
        for err in report["errors"]:
            lines.append(f"- {err}")

    lines.extend(
        [
            "",
            "## Summary",
            "",
            "| Category | Eligible | Applied | Skipped | Reclaimable / Freed |",
            "|---|---:|---:|---:|---:|",
            f"| 1. Gemini orphan dirs | {len(c1['eligible'])} | {len(c1['applied'])} | {len(c1['skipped'])} | "
            f"{format_bytes(c1['freed_bytes'] if not report['dry_run'] else c1['reclaimable_bytes'])} |",
            f"| 2. Dead Gemini accounts (A-class) | {len(c2['eligible'])} | {len(c2['applied'])} | {len(c2['skipped'])} | "
            f"{format_bytes(c2['freed_bytes'])} |",
            f"| 3. Un-drained Claude accounts | {len(c3['eligible'])} | {len(c3['applied'])} | {len(c3['skipped'])} | - |",
            f"| 4. Orphan health states | {len(c4['eligible'])} | {len(c4['applied'])} | {len(c4['skipped'])} | - |",
            "",
        ]
    )

    if c1["eligible"] or c1["skipped"]:
        lines.append("### 1. Gemini Orphan Directories")
        for item in c1["eligible"]:
            lines.append(
                f"- `{item['id']}` ({format_bytes(item['size_bytes'])}, age={item['age_hours']}h, active_pids=0)"
            )
        for item in c1["skipped"]:
            lines.append(
                f"- SKIPPED `{item['id']}` (reason={item.get('reason')}, active_pids={item.get('active_pids')})"
            )
        lines.append("")

    if c2["eligible"] or c2["skipped"]:
        lines.append("### 2. Confirmed A-Class Dead Gemini Accounts")
        for item in c2["eligible"]:
            lines.append(
                f"- `{item['id']}` (state={item['auth_state']}, ok_24h={item['ok_24h']}, "
                f"signals={', '.join(item['signals'])}, will_delete_dir={item['will_delete_dir']})"
            )
        for item in c2["skipped"]:
            lines.append(
                f"- SKIPPED `{item['id']}` (reason={item.get('reason')}, ok_24h={item.get('ok_24h')})"
            )
        lines.append("")

    if c3["eligible"] or c3["skipped"]:
        lines.append("### 3. Un-Drained Claude Dead Accounts")
        for item in c3["eligible"]:
            lines.append(
                f"- `{item['id']}` ({item.get('email') or item.get('name') or ''}, "
                f"code={item.get('health_code')}, ok_24h={item['ok_24h']})"
            )
        for item in c3["skipped"]:
            lines.append(
                f"- SKIPPED `{item['id']}` (reason={item.get('reason')}, ok_24h={item.get('ok_24h')})"
            )
        lines.append("")

    if c4["eligible"]:
        lines.append("### 4. Orphan `scheduler_credential_health_states` Rows")
        for item in c4["eligible"][:50]:
            lines.append(
                f"- `{item['node_type']}:{item['node_id']}` axis=`{item['axis']}` "
                f"code=`{item.get('code')}` ({item.get('orphan_reason')})"
            )
        if len(c4["eligible"]) > 50:
            lines.append(f"- ... and {len(c4['eligible']) - 50} more rows")
        lines.append("")

    return "\n".join(lines)


def build_arg_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Safely audit and reap vm2api Gemini/Claude account anomalies (dry-run by default)."
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        default=False,
        help="Explicitly run in dry-run mode (default behavior when --apply --confirm are not passed).",
    )
    parser.add_argument(
        "--apply",
        action="store_true",
        default=False,
        help="Execute remediation mutations (MUST be combined with --confirm).",
    )
    parser.add_argument(
        "--confirm",
        action="store_true",
        default=False,
        help="Confirm remediation mutations when --apply is set.",
    )
    parser.add_argument(
        "--gemini-dir",
        type=Path,
        default=Path("/var/lib/vm2api-gemini"),
        help="Path to Gemini host state directory (default: /var/lib/vm2api-gemini).",
    )
    parser.add_argument(
        "--gemini-socket",
        type=Path,
        default=Path("/run/vm2api-gemini/host.sock"),
        help="Optional path to gemini-host.py UNIX control socket.",
    )
    parser.add_argument(
        "--pg-cmd",
        type=str,
        default=None,
        help="Explicit psql command prefix, e.g. 'docker exec -i vm2api-pg psql -U vm2api -d vm2api'.",
    )
    parser.add_argument(
        "--dsn",
        type=str,
        default=None,
        help="PostgreSQL connection DSN for direct psql invocation.",
    )
    parser.add_argument(
        "--pg-container",
        type=str,
        default=None,
        help="Docker container name running PostgreSQL.",
    )
    parser.add_argument(
        "--pg-user",
        type=str,
        default="vm2api",
        help="PostgreSQL user for auto-detected or --pg-container psql (default: vm2api).",
    )
    parser.add_argument(
        "--pg-db",
        type=str,
        default="vm2api",
        help="PostgreSQL database name (default: vm2api).",
    )
    parser.add_argument(
        "--skip-pg",
        action="store_true",
        default=False,
        help="Skip PostgreSQL queries/mutations (host-only Gemini orphan scan).",
    )
    parser.add_argument(
        "--grace-hours",
        type=float,
        default=72.0,
        help="Minimum age in hours before deleting expired dead Gemini dirs (default: 72).",
    )
    parser.add_argument(
        "--delete-expired-dirs",
        action="store_true",
        default=False,
        help="Also delete disk dirs of confirmed A-class dead Gemini accounts past --grace-hours.",
    )
    parser.add_argument(
        "--allow-offline-file-edit",
        action="store_true",
        default=False,
        help="Allow direct offline edits to environments.json when gemini-host.py RPC is unavailable.",
    )
    parser.add_argument(
        "--snapshot-dir",
        type=Path,
        default=None,
        help="Directory for rollback snapshots (default: <gemini-dir>/.reaper-snapshots).",
    )
    parser.add_argument(
        "--output-json",
        type=Path,
        default=None,
        help="Write machine-readable JSON report to this path.",
    )
    parser.add_argument(
        "--output-md",
        type=Path,
        default=None,
        help="Write human-readable Markdown report to this path.",
    )
    return parser


def main(argv: Optional[Sequence[str]] = None) -> int:
    parser = build_arg_parser()
    args = parser.parse_args(argv)

    if args.apply and args.dry_run:
        print("Error: --apply and --dry-run cannot be used together.", file=sys.stderr)
        return 2
    if args.apply and not args.confirm:
        print(
            "Error: --apply requires --confirm to execute mutations. "
            "Re-run with --apply --confirm, or omit --apply for dry-run.",
            file=sys.stderr,
        )
        return 2

    dry_run = not (args.apply and args.confirm)
    config = ReaperConfig(
        dry_run=dry_run,
        gemini_dir=args.gemini_dir,
        gemini_socket=args.gemini_socket,
        grace_hours=args.grace_hours,
        delete_expired_dirs=args.delete_expired_dirs,
        snapshot_dir=args.snapshot_dir,
        skip_pg=args.skip_pg,
        allow_offline_file_edit=args.allow_offline_file_edit,
    )

    pg_client: Optional[PgClient] = None
    if not args.skip_pg:
        pg_client = PgClient.detect(
            pg_cmd=args.pg_cmd,
            dsn=args.dsn,
            pg_container=args.pg_container,
            pg_user=args.pg_user,
            pg_db=args.pg_db,
        )

    report = run_reaper(config, pg=pg_client)
    md = render_markdown_report(report)

    if args.output_json:
        atomic_write_json(args.output_json, report, mode=0o644)
    if args.output_md:
        atomic_write_text(args.output_md, md, mode=0o644)

    print(md)
    return 1 if report.get("errors") else 0


if __name__ == "__main__":
    raise SystemExit(main())
