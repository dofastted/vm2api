"""Read-only PG18 / Redis8 / Linux measurements for the isolated paired replay."""
import json
import re
import subprocess


def grant(fields, limits):
    key = fields[1]
    if len(fields) == 6 and fields[2] == b"limit" and fields[5] == b"1":
        cap = int(fields[3])
        if cap <= 0 or cap != limits.setdefault(key, cap):
            raise ValueError("execution limit changed before DEL")
    elif len(fields) != 4 or fields[3] != b"1" or key not in limits:
        raise ValueError("invalid grant or missing initial execution limit")
    owner = fields[-2]
    if not owner or owner == b"limit":
        raise ValueError("invalid execution owner")
    return owner.decode(), limits[key]


def redis_sample(row, run, container):
    if not re.fullmatch(r"p14state[a-z][0-9]{4}", container):
        raise ValueError("unexpected synthetic Redis target")
    cmd = ("docker", "exec", container, "redis-cli", "-p", "6380")
    data = dict(line.split(":", 1) for line in
                run(*cmd, "--raw", "info", "memory", "persistence").splitlines() if ":" in line)
    row["redis_kib"] = int(data["used_memory"]) // 1024
    try:
        row["aof"] = {k: int(data["aof_" + k]) for k in (
            "enabled", "rewrites", "rewrite_in_progress", "pending_bio_fsync",
            "current_size", "delayed_fsync")}
        # Redis returns last occurrence per event, not a histogram. Keep its
        # server timestamp to avoid counting a stale sample multiple times.
        row["latency"] = {name: [int(at), int(ms), int(peak)]
                          for name, at, ms, peak in json.loads(run(*cmd, "--json", "latency", "latest"))
                          if name.startswith(("aof-", "fork", "command"))}
    except (ValueError, KeyError, TypeError, OSError, subprocess.SubprocessError) as exc:
        row["latency_error"] = type(exc).__name__


def replace_once(text, before, after):
    if text.count(before) != 1:
        raise ValueError("unexpected replay template: " + before[:35])
    return text.replace(before, after)


def instrument(name, raw):
    if name == "joint/scripts/board_audit.py":
        text = replace_once(raw.decode(), "groups=c.defaultdict(list)",
                            "from replay_io import grant\nlimits_by_key={}\ngroups=c.defaultdict(list)")
        text = replace_once(text, """  assert fields[2]==b'limit' and len(fields)==6 and fields[5]==b'1'
  groups[group].append([cmd,ep,fields[4].decode(),int(fields[3])])""",
                            "  owner,cap=grant(fields,limits_by_key)\n  groups[group].append([cmd,ep,owner,cap])")
        text = replace_once(text, " else:assert cmd=='DEL'",
                            " else:\n  assert cmd=='DEL'\n  limits_by_key.pop(fields[1],None)")
        return text.encode()
    if name != "joint/scripts/watch.py":
        return raw
    text = raw.decode()
    container, = re.findall(r"'(p14state[a-z]\d{4})','redis-cli','-p','6380','info','memory'", text)
    original, = [line for line in text.splitlines() if line.startswith("  d['redis_kib']=")]
    text = replace_once(text, original,
                        f"  from replay_io import redis_sample\n  redis_sample(d,run,'{container}')")
    fields = ("(select coalesce(sum(writes),0) from pg_stat_io where object=$$wal$$),"
              "(select coalesce(sum(write_time)*1000,0)::bigint from pg_stat_io where object=$$wal$$),"
              "(select coalesce(sum(fsync_time)*1000,0)::bigint from pg_stat_io where object=$$wal$$),"
              "(current_setting($$track_wal_io_timing$$)=$$on$$)::int")
    text = replace_once(text, "object=$$wal$$) from request_quota_holds",
                        "object=$$wal$$), " + fields + " from request_quota_holds")
    return replace_once(text, "  d['pg_wait_io_wal']=d['pg'][5:]",
                        "  d['wal_timing']=d['pg'][10:]\n  d['pg_wait_io_wal']=d['pg'][5:10]").encode()


def instrument_setup(raw):
    text = replace_once(raw.decode(), "-c full_page_writes=on",
                        "-c full_page_writes=on -c track_wal_io_timing=on")
    return replace_once(text, "--appendfsync always --maxmemory-policy noeviction",
                        "--appendfsync always --maxmemory-policy noeviction --latency-monitor-threshold 1").encode()


def interval(a, b):
    def delta(v0, v1):
        return v1 - v0 if v0 is not None and v1 is not None and v1 >= v0 else None

    row = {"start_ms": a["t"], "end_ms": b["t"], "io_psi": b.get("io_psi")}
    ticks = delta(a.get("ticks"), b.get("ticks"))
    wait = delta(a.get("iowait"), b.get("iowait"))
    row["iowait_pct"] = round(100 * wait / ticks, 3) if ticks and wait is not None else None
    if all(len(r.get("wal_timing", [])) == 4 and r["wal_timing"][3] == 1
           and len(r.get("pg_wait_io_wal", [])) >= 5 for r in (a, b)):
        for index, key in enumerate(("writes", "write_us", "sync_us")):
            row[key] = delta(a["wal_timing"][index], b["wal_timing"][index])
        for index, key in [(3, "wal_bytes"), (4, "syncs")]:
            row[key] = delta(a["pg_wait_io_wal"][index], b["pg_wait_io_wal"][index])
    for key in ("rewrites", "delayed_fsync"):
        row[key] = delta(a.get("aof", {}).get(key), b.get("aof", {}).get(key))
    row["observed_ms"] = {k: v[1] for k, v in b.get("latency", {}).items()
                          if v[0] != a.get("latency", {}).get(k, [None])[0]}
    return row


if __name__ == "__main__":
    import sys
    from pathlib import Path
    rows = map(json.loads, Path(sys.argv[1]).read_text().splitlines())
    previous = next(rows)
    for current in rows:
        print(json.dumps(interval(previous, current)))
        previous = current
