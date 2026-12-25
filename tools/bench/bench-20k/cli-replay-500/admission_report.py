"""Read-only P0-13 admission trace and Redis write audit for isolated CLI Replay."""
import argparse
import hashlib
from collections import Counter, defaultdict
import json
from pathlib import Path
import re

from flow_windows import quantiles, unique
from verify import rows


def server_stats(start, end):
    # Commandstats include calls made inside Lua. Never add them to EVAL,
    # or attribute a whole server's EVAL time to an individual request.
    def read(path):
        values = {}
        for line in path.read_text().splitlines():
            if line.startswith(("cmdstat_eval:", "cmdstat_evalsha:")):
                key, metrics = line.split(":", 1)
                fields = dict(pair.split("=", 1) for pair in metrics.split(","))
                values[key.removeprefix("cmdstat_")] = {
                    k: int(fields[k]) for k in ("calls", "usec", "failed_calls", "rejected_calls")
                }
        return values

    before, after = read(start), read(end)
    if not after or before.keys() - after.keys():
        raise ValueError("missing Redis counters")
    result = {}
    for cmd, fields in after.items():
        delta = {k: v - before.get(cmd, {}).get(k, 0) for k, v in fields.items()}
        if min(delta.values()) < 0:
            raise ValueError("Redis counters reset during capture")
        result[cmd] = delta
    return result


def commands(path):
    with path.open("rb") as f:
        while line := f.readline():
            if line.startswith(b"#"):
                continue
            if not line.startswith(b"*"):
                raise ValueError("bad AOF command boundary")
            fields = []
            for _ in range(int(line[1:])):
                size = f.readline()
                if not size.startswith(b"$"):
                    raise ValueError("bad AOF bulk string")
                n = int(size[1:])
                data = f.read(n)
                if n < 0 or len(data) != n or f.read(2) != b"\r\n":
                    raise ValueError("incomplete AOF command")
                fields.append(data)
            if len(fields) > 1:
                yield fields


def slot_audit(path, prefix, bindings=None):
    # Concurrency tokens share a key and user lifetime. They are independent
    # of the execution-board owner and the PG billing operation.
    keys = {prefix + b"conc:slot:" + role + b":lab1": role.decode()
            for role in (b"key", b"user")}
    counts = Counter()
    tokens = {role: set() for role in keys.values()}
    active = {role: {} for role in keys.values()}
    renewals = {role: defaultdict(list) for role in keys.values()}
    seats, leases, user_returns = {}, {}, {}
    for index, (cmd, key, *args) in enumerate(commands(path)):
        if bindings and key.startswith(prefix + b":{execution}:v1:api_endpoint:"):
            if cmd == b"HSET":
                owner = args[-2].decode()
                if owner in seats:
                    raise ValueError("reused board owner")
                seats[owner] = [index]
            elif cmd == b"HDEL":
                seats[args[0].decode()].append(index)
        if key.startswith(prefix + b"rpm:key:lab1:"):
            if cmd in (b"INCR", b"DECR"):
                counts[cmd.decode()] += 1
            continue
        if key not in keys:
            continue
        role = keys[key]
        live = active[role]
        if bindings and role == "user" and cmd == b"ZREM":
            for token in args:
                user_returns[hashlib.sha256(token).hexdigest()] = index
        if bindings and role == "key":
            if cmd == b"ZADD":
                leases.setdefault(hashlib.sha256(args[-1]).hexdigest(), []).append(index)
            elif cmd == b"ZREM":
                for token in args:
                    leases[hashlib.sha256(token).hexdigest()].append(index)
        if cmd == b"ZADD":
            if len(args) == 3 and args[0].upper() == b"XX":
                # Only a confirmed, previously live token can be refreshed.
                # A plain ZADD of a previously issued token is still a failure.
                _, score, token = args
                stamp = int(score)
                if token not in live or not 0 < stamp - live[token] < 300:
                    raise ValueError("late or unowned admission renewal")
                gap = stamp - live[token]
                counts[role + "_max_gap_s"] = max(counts[role + "_max_gap_s"], gap)
                renewals[role][token].append(stamp)
                live[token] = stamp
                counts[role + "_renewed"] += 1
                continue
            score, token = args
            if token in tokens[role]:
                raise ValueError("reused admission token")
            tokens[role].add(token)
            live[token] = int(score)
            counts[role + "_peak"] = max(counts[role + "_peak"], len(live))
        elif cmd == b"ZREM":
            for token in args:
                del live[token]
                counts[role + "_released"] += 1
        elif cmd == b"ZREMRANGEBYSCORE" and args[0] == b"-inf":
            expired = [t for t, score in live.items() if score <= int(args[1])]
            for t in expired:
                del live[t]
            counts[role + "_expired"] += len(expired)
        elif cmd not in (b"PEXPIREAT", b"EXPIREAT"):
            raise ValueError("unexpected slot transition")
    for role in keys.values():
        counts[role + "_issued"] = len(tokens[role])
        counts[role + "_remaining"] = len(active[role])
    if renewals["key"] != renewals["user"]:
        raise ValueError("asymmetric admission renewal")
    counts["renewals_per_permit"] = dict(Counter(
        len(renewals["key"].get(token, ())) for token in tokens["key"]))
    if bindings:
        if len(leases) != len(bindings) or leases.keys() != bindings.keys():
            raise ValueError("admission digest mismatch")
        if len(seats) != len(bindings) or seats.keys() != {v[0] for v in bindings.values()}:
            raise ValueError("execution owner mismatch")
        for digest, (owner, long_stream) in bindings.items():
            claim, free = seats[owner]
            timeline = leases[digest]
            if len(timeline) < 2 or not timeline[0] < claim < free:
                raise ValueError("admission must precede the execution grant")
            counts["exact_bindings"] += 1
            if digest not in user_returns:
                raise ValueError("missing user admission return")
            returned_first = min(timeline[-1], user_returns[digest]) < free
            counts["returned_before_board_free"] += int(returned_first)
            if long_stream:
                if not any(claim < t < free for t in timeline[1:-1]):
                    raise ValueError("300 second stream without in-seat renewal")
                counts["long_renewed_in_seat"] += 1
                counts["long_returned_before_free"] += int(returned_first)
    return dict(counts, same_tokens=tokens["key"] == tokens["user"])


def report(folder):
    p = folder / "out"
    j = unique(rows(p / "joined.csv"))
    digests = {}
    decisions = defaultdict(list)
    times = defaultdict(dict)
    for log in sorted((p / "gw").glob("gw-*.log")):
        with log.open() as src:
            for line in src:
                if "gateway_dispatch::admission" not in line:
                    continue
                event = line.split("gateway_dispatch::", 1)[1].split(":")[0]
                fields = dict(re.findall(r"(\w+)=([^ ]+)", line.strip()))
                rid = fields.pop("request_id")
                if rid not in j:
                    raise ValueError("admission missing from request ledger")
                if event == "admission":
                    decisions[rid].append({k: int(fields[k]) for k in (
                        "attempt", "elapsed_us", "wait_us", "runnable_us", "poll_us",
                        "status", "clear")})
                    if "lease_digest" in fields and fields["status"] == "1":
                        if rid in digests:
                            raise ValueError("multiple admission tokens for one request")
                        digests[rid] = fields["lease_digest"]
                    decisions[rid][-1]["script_miss"] = fields.get("script_miss") == "true"
                    if "to_script_us" in fields:
                        before = int(fields["to_script_us"])
                        decisions[rid][-1].update(to_script_us=before,
                                                  from_script_us=int(fields["elapsed_us"])-before)
                else:
                    name = {"admission_task": "spawn_us", "admission_join": "join_us"}[event]
                    if name in times[rid]:
                        raise ValueError("duplicate admission task")
                    times[rid][name] = int(fields[name])
    if not decisions or decisions.keys() != j.keys() or times.keys() != j.keys():
        raise ValueError("incomplete integrated admission coverage")
    for rid, records in decisions.items():
        if len(records) > 3 or [a["attempt"] for a in records] != list(range(len(records))):
            raise ValueError("invalid correction sequence")
        if any(a["status"] != -1 for a in records[:-1]):
            raise ValueError("retry after a possibly mutating reply")
        for name in ("elapsed_us", "wait_us", "runnable_us", "poll_us"):
            times[rid][name] = sum(a[name] for a in records)
        if all("to_script_us" in a for a in records):
            for name in ("to_script_us", "from_script_us"):
                times[rid][name] = sum(a[name] for a in records)
        times[rid]["task_gap_us"] = sum(times[rid][k] for k in (
            "spawn_us", "join_us", "runnable_us"))

    if not all("to_script_us" in t for t in times.values()):
        for sample in times.values():
            sample.pop("to_script_us", None)
            sample.pop("from_script_us", None)

    def summarize(ids):
        if not ids:
            return {"n": 0}
        return {
            "n": len(ids),
            "round_trips": sum(1 + d["script_miss"] for i in ids for d in decisions[i]),
            "script_misses": sum(d["script_miss"] for i in ids for d in decisions[i]),
            "status": dict(Counter(decisions[i][-1]["status"] for i in ids)),
            "clear": sum(decisions[i][-1]["clear"] == 1 for i in ids),
            "timing_us": {k: quantiles(times[i][k] for i in ids) for k in times[ids[0]]},
            "sum_us": {k: sum(times[i][k] for i in ids) for k in times[ids[0]]},
        }

    main = [i for i in j if 6 <= int(j[i]["send_window"]) <= 15]
    tail = sorted(main, key=lambda i: -float(j[i]["dispatch_ms"]))[:50]
    aof = p / ("full.aof" if (p / "full.aof").exists() else "held.aof")
    bindings = {}
    if digests:
        grants = unique(rows(p / "grants.csv"))
        if digests.keys() != j.keys() or len(set(digests.values())) != len(j):
            raise ValueError("incomplete or reused admission digest")
        for rid, digest in digests.items():
            owner, = grants[rid]["owners"].split()
            bindings[digest] = owner, int(j[rid]["hold_target"]) == 300000
    return {"all": summarize(list(j)), "formal": summarize(main), "slowest_50": summarize(tail),
            "late": summarize([i for i in main if int(j[i]["send_window"]) >= 13]),
            "by_minute": {w - 5: summarize(ids) for w in range(6, 16)
                          if (ids := [i for i in main if int(j[i]["send_window"]) == w])},
            "server_all_scripts": server_stats(p / "commands-start.log", p / "commands-end.log"),
            "slots": slot_audit(aof, b"lab11joint", bindings)}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("folder", type=Path)
    print(json.dumps(report(parser.parse_args().folder), indent=2))
