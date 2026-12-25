// Local synthetic lab only. Both the sender and the replay upstream load the same plan.
const { performance } = require("node:perf_hooks");
const { setTimeout: sleep } = require("node:timers/promises");

const profiles = ["claude", "codex", "agy", "omp", "pi"];

function plan(mode) {
  if (mode === "sustain") {
    return {
      count: 7500, id: i => (i + 5000) % 7500, offset: i => 120 * i,
      hold: i => i % 500 < 5 ? 300000 : i % 500 < 10 ? 240000 : 180000,
    };
  }
  if (mode === "burst" || mode === "windows" || mode === "minutes" || mode === "steady") {
    // One ramp only. Never pause to drain between adjacent six-second windows.
    return {
      count: mode === "steady" ? 30100 : mode === "minutes" ? 15100 : mode === "windows" ? 5100 : 600,
      id: i => i, offset: i => i < 100 ? i * 120 : 12000 + (i - 100) * 12,
      hold: () => 2000,
    };
  }
  throw new Error("unknown replay plan");
}

// Reuse the serialized history as immutable slices. Never share mutable request headers.
function templates(fixture) {
  const bodies = profiles.map((name, i) => {
    const sample = fixture(90000 + i, 100, true);
    if (sample.profile !== name) throw new Error("unexpected replay profile");
    const { payload, id, sid, h, ...metadata } = sample;
    const parts = payload.split(new RegExp("(" + id + "|" + sid + ")"))
      .map(s => s === id || s === sid ? s : Buffer.from(s));
    if (!parts.includes(id)) throw new Error("missing correlation marker");
    return index => {
      const newId = "syn_sustain_" + name + "_" + index;
      const newSid = "lab-session-" + index;
      const headers = Object.fromEntries(Object.entries(h).map(([k, v]) =>
        [k, v === id ? newId : v === sid ? newSid : v]));
      const body = parts.map(part => part === id ? Buffer.from(newId)
        : part === sid ? Buffer.from(newSid) : part);
      return { ...metadata, id: newId, sid: newSid, h: headers, body,
        bytes: body.reduce((n, p) => n + p.length, 0) };
    };
  });
  return i => bodies[i % bodies.length](i);
}

// WSL wall time can drift relative to performance.now(). Absolute deadlines
// must be reached on both clocks to avoid a send just before a minute boundary.
function delayUntil(wallDeadline, monoDeadline, wall, mono) {
  return Math.max(0, Math.ceil(wallDeadline - wall), Math.ceil(monoDeadline - mono));
}

async function schedule(mode, fire, stopped, log) {
  const spec = plan(mode);
  const start = performance.now() + 500;
  const t0 = Date.now() + 500;
  const active = new Set();
  log({ ev: "start", group: "joint", t0, monoStart: start, mode, planned: spec.count });
  let changed = 0;
  for (let i = 0; i < spec.count; i++) {
    const offset = spec.offset(i);
    let delay;
    while ((delay = delayUntil(t0 + offset, start + offset, Date.now(), performance.now())) > 0) {
      if (delay > 2000) {
        log({ ev: "safety-stop", i, reason: "clock discontinuity", delay });
        await Promise.all(active);
        return;
      }
      await sleep(delay);
    }
    if (stopped() || active.size >= 2048) {
      log({ ev: "safety-stop", i, outstanding: active.size });
      break;
    }
    const pending = fire(spec.id(i), t0 + offset, start + offset);
    if (pending === null) {
      // No request has been issued. A wall clock step between the deadline
      // check and body assembly must never create a fabricated timestamp.
      log({ ev: "clock-recheck", i, mono: performance.now(), due: t0 + offset });
      if (++changed > 8) {
        log({ ev: "safety-stop", i, reason: "unstable send clock" });
        break;
      }
      i--;
      continue;
    }
    changed = 0;
    active.add(pending);
    pending.then(() => active.delete(pending));
  }
  await Promise.all(active);
  log({ ev: "done", elapsed: Date.now() - t0 });
}
module.exports = { plan, templates, schedule, delayUntil };
