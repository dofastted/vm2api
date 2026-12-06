/**
 * Panel live stream: PoolScheduler 'change' events become throttled
 * `event: seats` frames (seats, queues, live requests per VM) and ProxyPool
 * 'change' events become `event: proxy` frames (SOCKS5 health per bound VM).
 * The web client reads it with fetch + ReadableStream because EventSource
 * cannot send the panel Bearer token.
 */

export const SEAT_STREAM_THROTTLE_MS = 250
export const SEAT_STREAM_POLL_MS = 1_000
export const SEAT_STREAM_PING_MS = 15_000

/**
 * @param {object} opts
 * @param {() => import('../pool/pool-scheduler.mjs').PoolScheduler | null} opts.getScheduler
 *   Read on every ping: initPoolRuntime() may swap the scheduler instance.
 * @param {(() => import('../scheduler/scheduler-runtime.mjs').SchedulerRuntime | null) | null} [opts.getSchedulerRuntime]
 * @param {import('../scheduler/scheduler-runtime.mjs').SchedulerRuntime | null} [opts.schedulerRuntime]
 * @param {import('../vm/proxy-pool.mjs').ProxyPool | null} [opts.proxyPool]
 * @param {(() => Set<string>) | null} [opts.visibleVmIds] Null = every VM (admin / super).
 */
export function servePoolSeatStream({
  req,
  res,
  getScheduler,
  getSchedulerRuntime = null,
  schedulerRuntime = null,
  proxyPool = null,
  writeSSEHeaders,
  visibleVmIds = null,
  throttleMs = SEAT_STREAM_THROTTLE_MS,
  pollMs = SEAT_STREAM_POLL_MS,
  pingMs = SEAT_STREAM_PING_MS,
}) {
  writeSSEHeaders(res)
  let scheduler = null
  let seatTimer = null
  let proxyTimer = null
  let seatsSending = false
  let seatsPending = false
  let closed = false

  const resolveRuntime = () =>
    (typeof getSchedulerRuntime === 'function' ? getSchedulerRuntime() : getSchedulerRuntime) ||
    schedulerRuntime ||
    scheduler?.schedulerRuntime ||
    null

  const scope = (byVm) => {
    const visible = visibleVmIds ? visibleVmIds() : null
    return visible ? Object.fromEntries(Object.entries(byVm).filter(([id]) => visible.has(id))) : byVm
  }

  const sendSeats = async () => {
    seatTimer = null
    if (closed) return
    if (seatsSending) {
      seatsPending = true
      return
    }
    seatsSending = true
    try {
      do {
        seatsPending = false
        const rt = resolveRuntime()
        const liveSnap = rt?.fetchLiveSnapshot ? await rt.fetchLiveSnapshot().catch(() => null) : null
        if (closed) return
        const snap = scheduler?.seatSnapshot?.(liveSnap) || {}
        const frame = {
          seats: scope(snap.seats || {}),
          codex_seats: scope(snap.codex_seats || {}),
          ...(snap.main_pools ? { main_pools: snap.main_pools } : {}),
          global_queue_depth: Number(snap.global_queue_depth) || 0,
          queue_max: Number(snap.queue_max) || 0,
          ts: Date.now(),
        }
        res.write(`event: seats\ndata: ${JSON.stringify(frame)}\n\n`)
      } while (seatsPending && !closed)
    } finally {
      seatsSending = false
    }
  }
  const sendProxies = () => {
    proxyTimer = null
    if (closed || !proxyPool) return
    const frame = { proxies: scope(proxyPool.liveStatusByVm?.() || {}), ts: Date.now() }
    res.write(`event: proxy\ndata: ${JSON.stringify(frame)}\n\n`)
  }
  // Both run inside acquire/release and probe paths: only arm a timer, never throw.
  const onSeatChange = () => {
    if (seatTimer || closed) return
    seatTimer = setTimeout(() => {
      void sendSeats()
    }, throttleMs)
  }
  const onProxyChange = () => {
    if (proxyTimer || closed) return
    proxyTimer = setTimeout(sendProxies, throttleMs)
  }
  const bind = () => {
    const next = getScheduler() || null
    if (next === scheduler) return false
    scheduler?.off?.('change', onSeatChange)
    scheduler = next
    scheduler?.on?.('change', onSeatChange)
    return true
  }

  bind()
  proxyPool?.on?.('change', onProxyChange)
  void sendSeats()
  sendProxies()
  const poll =
    pollMs > 0
      ? setInterval(() => {
          if (closed || !resolveRuntime()?.fetchLiveSnapshot) return
          void sendSeats()
        }, pollMs)
      : null
  const ping = setInterval(() => {
    if (closed) return
    if (bind()) onSeatChange()
    res.write(': ping\n\n')
  }, pingMs)

  const close = () => {
    if (closed) return
    closed = true
    clearTimeout(seatTimer)
    clearTimeout(proxyTimer)
    if (poll) clearInterval(poll)
    clearInterval(ping)
    scheduler?.off?.('change', onSeatChange)
    proxyPool?.off?.('change', onProxyChange)
  }
  req.on('close', close)
  res.on('close', close)
  res.on('error', close)
}
