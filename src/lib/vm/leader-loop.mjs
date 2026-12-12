/**
 * A periodic job that only the leader runs: one run at a time (a second call joins the running one), ticks
 * skipped while stopped, not leader, or switched off. Shared by the slot judge and the slot reconciler.
 *
 * @param {{ run: (opts?: object) => Promise<any>, intervalMs: number, firstDelayMs?: number,
 *   isLeader?: () => boolean, enabled?: () => boolean, onError?: (e: Error) => void }} opts
 */
export function createLeaderLoop({
  run,
  intervalMs,
  firstDelayMs = intervalMs,
  isLeader = () => true,
  enabled = () => true,
  onError = () => {},
}) {
  let timer = null
  let stopped = true
  let inflight = null

  function runNow(opts) {
    inflight ||= Promise.resolve()
      .then(() => run(opts))
      .catch((e) => onError(e))
      .finally(() => {
        inflight = null
      })
    return inflight
  }
  function tick() {
    if (stopped || !isLeader() || !enabled()) return
    void runNow()
  }
  return {
    runNow,
    tick,
    start() {
      if (!stopped) return false
      stopped = false
      const next = () => {
        tick()
        timer = setTimeout(next, intervalMs)
        timer.unref?.()
      }
      timer = setTimeout(next, firstDelayMs)
      timer.unref?.()
      return true
    },
    stop() {
      stopped = true
      clearTimeout(timer)
      timer = null
    },
    get running() {
      return Boolean(inflight)
    },
  }
}
