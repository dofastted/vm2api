#!/usr/bin/env python3
"""把所有运行结果汇成一张表。只从 JSON 取数，不做任何推算外的修正。"""
import glob
import json
import os
import statistics
import sys

NAMES = {"uniform": "A 均匀", "hot": "B 热点", "bad": "C 坏密钥", "flow": "D 完整流程"}
SIDES = {"before": "改前", "prior": "只改清理顺序", "after": "最终提交"}


def calls(run, *kinds, key="window_statements"):
    return sum(s["calls"] for s in run[key] if s["kind"] in kinds)


def ms(q, name):
    return q[f"{name}_ms"] if q else float("nan")


def row(run):
    secs = run["secs"]
    span = max(secs, run["last_done_secs"])
    counters = run["window_counters"]
    ticks = sum(v for k, v in counters.items() if k.startswith("cpu_"))
    idle = counters.get("cpu_idle_ticks", 0) + counters.get("cpu_iowait_ticks", 0)
    written = sum(v for k, v in counters.items() if k.startswith("disk_") and k.endswith("_sectors"))
    fsyncs = sum(i["fsyncs"] or 0 for i in run["io"] if i["object"] == "wal")
    audit = run["audit"]
    by_key = run["peak_in_memory"]["by_key"]
    tenth = len(by_key) // 10
    return {
        # 计时窗口内的次数除以窗口长度
        "settle": calls(run, "evidence", "charge") / secs,
        "reserve": calls(run, "hold", "intent") / secs,
        # 数据库要等连接空闲才上报这一项，所以除以全部扣完所用的时间
        "fsync": fsyncs / span,
        # 整次运行里每笔请求摊到的提交次数，D 含预占的两次
        "each": calls(run, "evidence", "charge", "hold", "intent", key="statements") / run["total"],
        "mb": written * 512 / 1e6 / secs,
        "both50": ms(run["batches"]["both"], "p50"),
        "both99": ms(run["batches"]["both"], "p99"),
        "wait99": ms(run["batches"]["wait"], "p99"),
        "ops": run["batches"]["ops"] / max(run["batches"]["n"], 1),
        "p50": ms(run["latency"], "p50"),
        "p99": ms(run["latency"], "p99"),
        "max": ms(run["latency"], "max"),
        "lag99": ms(run["start_lag"], "p99"),
        "done": run["done_in_window"] / secs,
        "unpaid": run["peak_unpaid"]["total"],
        "unpaid_key": run["peak_unpaid"]["key"],
        "memory": run["peak_in_memory"]["total"],
        "memory_key": run["peak_in_memory"]["key"],
        "memory_growth": run["memory_growth_per_sec"],
        # 事先定下的标准：后三分之二时间每秒增长不超过到达速率的 1%
        "memory_flat": run["memory_growth_per_sec"] <= 0.01 * run["total"] / secs,
        "low": statistics.median(by_key[:tenth]),
        "high": statistics.median(by_key[-tenth:]),
        "refused": run["refused"],
        "unheld": run["unheld"],
        "rss": run["samples"]["rss_mb"],
        "first": run["first_refused_secs"],
        "cpu": 100 * (1 - idle / ticks) if ticks else float("nan"),
        "ok": run["sustained"],
        "failed": run["failed"] + run["refused"] + run["unheld"] + run["unreturned"],
        "failed_bad": run["failed_bad_key"],
        "audit": audit["ok"],
        "holds": audit["holds_left"],
        "notify": calls(run, "notify", key="statements"),
        "heal": run["heal"]["secs"],
        "tx": audit["ledger_transactions"][0]["transactions"],
        "charge_total": calls(run, "charge", key="statements"),
    }


def table(out, head, lines):
    out.append("| " + " | ".join(head) + " |")
    out.append("|" + "---|" * len(head))
    out.extend("| " + " | ".join(line) + " |" for line in lines)
    out.append("")


def main(root):
    runs, broken = [], []
    for path in sorted(glob.glob(f"{root}/**/*.rc", recursive=True)):
        name = os.path.basename(path)[:-3]
        code = open(path).read().strip()
        scenario, rate, rnd, side = name.split("-")
        try:
            data = json.load(open(path[:-3] + ".json"))
        except (OSError, ValueError):
            broken.append(f"{name}：没跑完，退出码 {code}")
            continue
        runs.append((list(NAMES).index(scenario), int(rate), list(SIDES).index(side), int(rnd[1:]), data))
    runs.sort(key=lambda r: (r[0], r[1], r[4]["keys"], r[2], r[3]))
    flat = [(s, (rate, data["keys"]), side, rnd, row(data), data) for s, rate, side, rnd, data in runs]
    label = lambda s, load: f"{list(NAMES.values())[s]} {load[0]:,}/秒 {load[1]:,} 个密钥"
    side_name = list(SIDES.values())

    out = ["## 每组三轮的中位数", ""]
    groups = {}
    for s, rate, side, _, r, _ in flat:
        groups.setdefault((s, rate, side), []).append(r)
    lines = []
    for (s, rate, side), rs in groups.items():
        mid = lambda k: statistics.median(r[k] for r in rs)
        lines.append([
            label(s, rate), side_name[side], f"{mid('settle'):,.0f}",
            *([f"{mid('reserve'):,.0f}"]), f"{mid('fsync'):,.0f}", f"{mid('each'):.2f}",
            f"{mid('both50'):.1f} / {mid('both99'):.1f}", f"{mid('ops'):.1f}",
            f"{mid('p50'):.1f} / {mid('p99'):.1f}",
            f"{max(r['memory'] for r in rs):,} / {max(r['memory_key'] for r in rs):,}",
            f"{mid('cpu'):.0f}%", f"{sum(r['ok'] for r in rs)}/{len(rs)}",
            f"{sum(r['audit'] for r in rs)}/{len(rs)}",
        ])
    table(out, ["场景", "版本", "结算提交/秒", "预占提交/秒", "WAL 刷盘/秒", "每笔提交次数",
                "每批含等连接 中位/p99 ms", "每批笔数", "单笔 中位/p99 ms",
                "最大积压 总/单密钥（三轮最大）", "整机 CPU", "跟上", "对账"], lines)

    out += ["## 内存积压和拒绝，每一轮", ""]
    lines = []
    for s, rate, side, rnd, r, d in flat:
        first = "—" if r["first"] is None else f"{r['first']:.1f}"
        lines.append([
            label(s, rate), str(rnd), side_name[side], f"{r['refused']:,}", first, f"{r['unheld']:,}",
            f"{r['unpaid']:,} / {r['unpaid_key']:,}", f"{r['memory']:,} / {r['memory_key']:,}", f"{r['low']:,.0f} / {r['high']:,.0f}",
            f"{r['memory_growth']:+.1f}", "是" if r["memory_flat"] else "否",
            f"{r['rss'][0]:,.0f} / {max(r['rss']):,.0f}" if r["rss"] else "—",
        ])
    table(out, ["场景", "轮", "版本", "拒绝", "首次拒绝 秒", "其他预占失败", "未扣费最大 总/单密钥",
                "内存全部账单最大 总/单密钥",
                "峰值中位 编号最小/最大的一成密钥", "内存账单每秒增长", "不持续增长", "进程内存 MB 开始/最大"], lines)

    out += ["## 每一轮", ""]
    lines = []
    for s, rate, side, rnd, r, d in flat:
        lines.append([
            label(s, rate), str(rnd), side_name[side], f"{r['settle']:,.1f}", f"{r['fsync']:,.1f}",
            f"{r['both50']:.1f} / {r['both99']:.1f}", f"{r['wait99']:.1f}",
            f"{r['p50']:.1f} / {r['p99']:.1f} / {r['max']:.0f}", f"{r['lag99']:.1f}",
            f"{r['done']:,.0f}", f"{r['unpaid']:,} / {r['unpaid_key']:,}",
            f"{r['memory']:,} / {r['memory_key']:,}", f"{d['backlog_growth_per_sec']:+.1f}",
            f"{r['mb']:.1f}", f"{r['cpu']:.0f}%", "是" if r["ok"] else "否",
            f"{r['failed']} / {r['failed_bad']}", "平" if r["audit"] else "**不平**", str(r["holds"]),
            str(r["notify"]), f"{r['charge_total']} / {r['tx']}", f"{r['heal']:.1f}",
        ])
    table(out, ["场景", "轮", "版本", "结算提交/秒", "WAL 刷盘/秒", "每批 中位/p99 ms", "等连接 p99 ms",
                "单笔 中位/p99/最大 ms", "发压延迟 p99 ms", "窗口内扣完/秒", "未扣费最大 总/单密钥",
                "内存积压最大 总/单密钥", "积压每秒增长", "写盘 MB/秒", "CPU", "跟上",
                "失败 其他/坏密钥", "对账", "残留预占", "pg_notify", "实扣调用/账本事务", "结清秒"], lines)
    if broken:
        out += ["## 没跑完的", ""] + [f"- {b}" for b in broken] + [""]
    out += [
        "结算提交 = 写终态证据 + 实扣两条语句的调用次数，每次调用对应一次提交。",
        "WAL 刷盘次数取自 pg_stat_io。云盘不上报 flush 次数，所以没有这一列。",
        "单笔耗时从计划发出的时刻算到返回成功；失败的笔算到后台补扣成功。C 不含坏密钥自己的耗时。",
        "跟上 = 后三分之二时间积压每秒增长不到到达速率的 1%，最后 5 秒平均积压不到 1 秒的量，没有失败。",
        "",
    ]
    print("\n".join(out))


main(sys.argv[1])
