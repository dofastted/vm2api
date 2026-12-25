"""Optional replay telemetry. Never use a missing observation as a zero."""
from collections import Counter
from math import isfinite


def metric(row, name, index=None):
    value = row.get(name)
    if index is not None:
        if isinstance(index, str) and isinstance(value, dict):
            value = value.get(index)
        elif isinstance(index, int) and isinstance(value, list) and index < len(value):
            value = value[index]
        else:
            return None
    if type(value) in (float, int) and isfinite(value) and value >= 0:
        return value
    return None


def peak(rows, name, index=None):
    return max((v for r in rows if (v := metric(r, name, index)) is not None), default=None)


def replay_mib(rows, index=0):
    value = peak(rows, "replay_kib", index)
    return None if value is None else round(value / 1024, 2)


def coverage(rows):
    missing = Counter()
    errors = Counter()
    for r in rows:
        if not isinstance(r.get("procs"), dict):
            missing["procs"] += 1
        for name in ("t", "ticks", "busy", "iowait", "cpu_psi", "io_psi", "pswpout"):
            if metric(r, name) is None:
                missing[name] += 1
        for name, index in (("board", "total"), ("pg", 0), ("pg", 2), ("pg", 4),
                            ("redis_kib", None), ("replay_kib", 0), ("replay_kib", 1),
                            ("node_kib", 0), ("mem_mib", None)):
            if metric(r, name, index) is None:
                missing[name if index is None else f"{name}.{index}"] += 1
        errors.update(k for k in r if k.endswith("_error"))
    return dict(samples=len(rows), missing=dict(missing), errors=dict(errors),
                complete=bool(rows) and not missing and not errors)


def storage_window(rows, last):
    # The sampler can fail after the board read, before either PG or Redis INFO.
    return dict(sample_count=len(rows),
                peak_redis_kib=peak(rows, "redis_kib"),
                redis_seats_sample_peak=peak(rows, "board", "total"),
                pg_holds_sample_peak=peak(rows, "pg", 0),
                pg_connections_peak=peak(rows, "pg", 4),
                redis_seats_near_end=metric(last, "board", "total"),
                pg_applications_near_end=metric(last, "pg", 2),
                replay_peak_mib=replay_mib(rows),
                replay_swap_peak_mib=replay_mib(rows, 1),
                resource_complete=coverage(rows)["complete"])


def window(host, memory, lo, hi):
    """Use the same time bounds for all counters, independent of Docker RPC success."""
    timed = [r for r in host if metric(r, "t") is not None]
    local = [r for r in timed if lo <= r["t"] < hi]
    first, last = (min(timed, key=lambda r: abs(r["t"] - t), default={}) for t in (lo, hi))

    def delta(name):
        start, end = metric(first, name), metric(last, name)
        if start is not None and end is not None and end >= start:
            return end - start
        return None

    def percent(name):
        part, total = delta(name), delta("ticks")
        return round(100 * part / total, 1) if total and part is not None else None

    rss = []
    for row in memory:
        try:
            if lo <= int(row["unix_ms"]) < hi:
                rss.append((int(row["gateway_a_kib"]) + int(row["gateway_b_kib"])) / 1024)
        except (KeyError, TypeError, ValueError):
            # A partially written probe has no usable combined RSS.
            continue
    proc = [r["procs"] for r in local if isinstance(r.get("procs"), dict)]
    result = storage_window(local, last)
    result.update(
        observed_s=round(min(hi - lo, max(0, max((r["t"] for r in timed), default=lo) - lo)) / 1000, 1),
        last_snapshot_offset_s=round((last["t"] - hi) / 1000, 2) if last else None,
        cpu_pct=percent("busy"), io_wait_pct=percent("iowait"), pages_swapped_out=delta("pswpout"),
        avail_min_mib=min((v for r in local if (v := metric(r, "mem_mib")) is not None), default=None),
        rustc_peak=max((p.get("rustc", 0) for p in proc), default=None),
        cpu_psi_peak=peak(local, "cpu_psi"), io_psi_peak=peak(local, "io_psi"),
        gateways_rss_max_mib=round(max(rss), 2) if rss else None,
    )
    return result
