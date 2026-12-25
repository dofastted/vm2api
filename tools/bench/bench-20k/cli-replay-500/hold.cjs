// A Node timer may fire early. Both the elapsed clock and the wall-clock
// interval recorded by the original verifier must reach the deadline.
const { performance } = require("node:perf_hooks");

function remaining(start, hold, wall, mono) {
  return Math.max(0, Math.ceil(hold - Math.min(wall - start.wall, mono - start.mono)));
}

function begin() {
  return { wall: Date.now(), mono: performance.now() };
}

function untilHeld(hold, finish) {
  const start = begin();
  let timer;
  function check() {
    const delay = remaining(start, hold, Date.now(), performance.now());
    if (delay > 0) {
      timer = setTimeout(check, Math.min(delay, hold));
      return;
    }
    finish(performance.now() - start.mono);
  }
  check();
  return () => clearTimeout(timer);
}

module.exports = { begin, remaining, untilHeld };

if (require.main === module) {
  const assert = require("node:assert/strict");
  const start = { wall: 12, mono: 17 };
  assert.equal(remaining(start, 180000, 180009, 180020), 3);
  assert.equal(remaining(start, 180000, 180050, 180016.8), 1);
  assert.equal(remaining(start, 180000, 180012, 180017), 0);
  untilHeld(35, elapsed => {
    assert.ok(elapsed >= 35);
    console.log("hold verified", elapsed);
  });
}
