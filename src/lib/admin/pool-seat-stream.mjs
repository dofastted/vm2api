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
export const TENANT_VISIBLE_VM_CACHE_TTL_MS = 5_000

const activeHubs = []

// One coalescing timer per control plane, including when the list has no live viewers.
export function createQuotaFeed(invalidate, interval = 1000) {
  const listeners = new Set()
  const last = new Map()
  const pending = new Map()
  let timer
  const flush = () => {
    timer = null
    const changed = Object.create(null)
    for (const [id, read] of pending) {
      let row
      try {
        row = read()
        if (!row) continue
      } catch {
        continue
      }
      const signature = JSON.stringify(row)
      if (last.get(id) === signature) continue
      if (!last.has(id) && last.size >= 10000) last.delete(last.keys().next().value)
      last.set(id, signature)
      changed[id] = row
    }
    pending.clear()
    if (!Object.keys(changed).length) return
    Promise.resolve()
      .then(invalidate)
      .catch(() => {})
    for (const notify of listeners) {
      try {
        notify(changed)
      } catch {
        // A stale subscriber must not interrupt quota writes or other viewers.
      }
    }
  }
  return {
    subscribe(callback) {
      listeners.add(callback)
      return () => listeners.delete(callback)
    },
    update(id, source) {
      pending.set(id, () => {
        const value = source()
        if (!value) return null
        const { quota, windows } = value
        const row = {}
        for (const key of ['5h', '7d', '7d_oi']) {
          row['utilization_' + key] = quota['utilization_' + key] ?? null
          row['reset_' + key] = quota['reset_' + key] ?? null
        }
        if (windows)
          row.windows = windows.map(({ id, used_percent, reset_at, window_minutes, label }) => ({
            id,
            used_percent,
            reset_at,
            window_minutes,
            label,
          }))
        return row
      })
      timer ??= setTimeout(flush, interval).unref()
    },
  }
}

function scopeByVisible(byVm, visible) {
  return visible ? Object.fromEntries(Object.entries(byVm).filter(([id]) => visible.has(id))) : byVm
}

function buildSeatFrame(snap, visible, ts) {
  return {
    seats: scopeByVisible(snap.seats || {}, visible),
    codex_seats: scopeByVisible(snap.codex_seats || {}, visible),
    ...(!visible && snap.gemini_seats ? { gemini_seats: snap.gemini_seats } : {}),
    ...(snap.main_pools && !visible ? { main_pools: snap.main_pools } : {}),
    global_queue_depth: Number(snap.global_queue_depth) || 0,
    ...(snap.claude_queue_depth != null && !visible
      ? { claude_queue_depth: Number(snap.claude_queue_depth) || 0 }
      : {}),
    queue_max: Number(snap.queue_max) || 0,
    ts,
  }
}

function resolveHubMatchKey({ hubKey, getScheduler, getSchedulerRuntime, schedulerRuntime }) {
  if (hubKey !== undefined && hubKey !== null) return hubKey
  const rt =
    (typeof getSchedulerRuntime === 'function' ? getSchedulerRuntime() : getSchedulerRuntime) ||
    schedulerRuntime ||
    null
  if (rt) return rt
  const sched = typeof getScheduler === 'function' ? getScheduler() : null
  if (sched) return sched
  return getScheduler || null
}

/**
 * Process-level shared SSE broadcast hub for `/api/panel/pool/stream`.
 *
 * Maintains a single poll/ping interval and singleflight `fetchLiveSnapshot()`
 * shared across all connected subscribers. Timers and listeners attach only
 * while `subscribers.size > 0` and tear down automatically when the last
 * subscriber closes.
 */
export function createPoolSeatStreamHub({
  getScheduler,
  getSchedulerRuntime = null,
  schedulerRuntime = null,
  proxyPool = null,
  throttleMs = SEAT_STREAM_THROTTLE_MS,
  pollMs = SEAT_STREAM_POLL_MS,
  pingMs = SEAT_STREAM_PING_MS,
  quotaFeed = null,
  onEmpty = null,
} = {}) {
  const subscribers = new Set()
  const visibleVmCache = new Map() // cacheKey -> { ids: Set<string>, expiresAt: number }
  let scheduler = null
  let unsubscribeQuota
  let seatTimer = null
  let proxyTimer = null
  let pollTimer = null
  let pingTimer = null
  let seatsSending = false
  let seatsPending = false
  let inflightSeatFetch = null
  let active = false

  const resolveRuntime = () =>
    (typeof getSchedulerRuntime === 'function' ? getSchedulerRuntime() : getSchedulerRuntime) ||
    schedulerRuntime ||
    scheduler?.schedulerRuntime ||
    null

  const resolveSubscriberVisible = (sub, now) => {
    if (!sub.visibleVmIds) return null
    if (!sub.visibleVmIdsCacheKey || !(sub.visibleVmIdsCacheTtlMs > 0)) {
      return sub.visibleVmIds()
    }
    const cached = visibleVmCache.get(sub.visibleVmIdsCacheKey)
    if (cached && now < cached.expiresAt) return cached.ids
    const ids = sub.visibleVmIds()
    if (visibleVmCache.size >= 256) {
      for (const [k, v] of visibleVmCache) {
        if (!v || v.expiresAt <= now) visibleVmCache.delete(k)
      }
    }
    visibleVmCache.set(sub.visibleVmIdsCacheKey, { ids, expiresAt: now + sub.visibleVmIdsCacheTtlMs })
    return ids
  }

  const writeToSubscriber = (sub, chunk) => {
    if (sub.closed) return
    try {
      sub.res.write(chunk)
    } catch {
      sub.close()
    }
  }

  const fetchSeatSnapshotSingleflight = () => {
    if (inflightSeatFetch) return inflightSeatFetch
    const task = (async () => {
      const rt = resolveRuntime()
      const liveSnap = rt?.fetchLiveSnapshot ? await rt.fetchLiveSnapshot().catch(() => null) : null
      return scheduler?.seatSnapshot?.(liveSnap) || {}
    })().finally(() => {
      if (inflightSeatFetch === task) inflightSeatFetch = null
    })
    inflightSeatFetch = task
    return task
  }

  const deliverSeatsToTargets = (snap, targets) => {
    const now = Date.now()
    let adminPayload = null
    for (const sub of targets) {
      if (sub.closed) continue
      const visible = resolveSubscriberVisible(sub, now)
      if (!visible) {
        if (adminPayload === null) {
          adminPayload = `event: seats\ndata: ${JSON.stringify(buildSeatFrame(snap, null, now))}\n\n`
        }
        writeToSubscriber(sub, adminPayload)
      } else {
        const frame = buildSeatFrame(snap, visible, now)
        writeToSubscriber(sub, `event: seats\ndata: ${JSON.stringify(frame)}\n\n`)
      }
    }
  }

  const broadcastSeats = async () => {
    seatTimer = null
    if (!subscribers.size) return
    if (seatsSending) {
      seatsPending = true
      return
    }
    seatsSending = true
    try {
      do {
        seatsPending = false
        const snap = await fetchSeatSnapshotSingleflight()
        if (!subscribers.size) return
        deliverSeatsToTargets(snap, [...subscribers])
      } while (seatsPending && subscribers.size)
    } finally {
      seatsSending = false
    }
  }

  const sendProxiesToTargets = (targets) => {
    if (!proxyPool || !targets.length) return
    const now = Date.now()
    const raw = proxyPool.liveStatusByVm?.() || {}
    let adminPayload = null
    for (const sub of targets) {
      if (sub.closed) continue
      const visible = resolveSubscriberVisible(sub, now)
      if (!visible) {
        if (adminPayload === null) {
          adminPayload = `event: proxy\ndata: ${JSON.stringify({ proxies: raw, ts: now })}\n\n`
        }
        writeToSubscriber(sub, adminPayload)
      } else {
        const frame = { proxies: scopeByVisible(raw, visible), ts: now }
        writeToSubscriber(sub, `event: proxy\ndata: ${JSON.stringify(frame)}\n\n`)
      }
    }
  }

  const broadcastProxies = () => {
    proxyTimer = null
    if (!subscribers.size) return
    sendProxiesToTargets([...subscribers])
  }

  // Both run inside acquire/release and probe paths: only arm a timer, never throw.
  const onSeatChange = () => {
    if (seatTimer || !subscribers.size) return
    seatTimer = setTimeout(() => {
      void broadcastSeats()
    }, throttleMs)
    seatTimer.unref?.()
  }

  const onProxyChange = () => {
    if (proxyTimer || !subscribers.size) return
    proxyTimer = setTimeout(broadcastProxies, throttleMs)
    proxyTimer.unref?.()
  }

  const bind = () => {
    const next = getScheduler?.() || null
    if (next === scheduler) return false
    scheduler?.off?.('change', onSeatChange)
    scheduler = next
    scheduler?.on?.('change', onSeatChange)
    return true
  }

  const start = () => {
    if (active) return
    active = true
    unsubscribeQuota = quotaFeed?.subscribe((updates) => {
      const now = Date.now()
      for (const sub of subscribers) {
        const quota = scopeByVisible(updates, resolveSubscriberVisible(sub, now))
        if (Object.keys(quota).length) writeToSubscriber(sub, `event: quota\ndata: ${JSON.stringify(quota)}\n\n`)
      }
    })
    bind()
    proxyPool?.on?.('change', onProxyChange)
    if (pollMs > 0) {
      pollTimer = setInterval(() => {
        if (!subscribers.size || !resolveRuntime()?.fetchLiveSnapshot) return
        void broadcastSeats()
      }, pollMs)
      pollTimer.unref?.()
    }
    if (pingMs > 0) {
      pingTimer = setInterval(() => {
        if (!subscribers.size) return
        if (bind()) onSeatChange()
        for (const sub of [...subscribers]) {
          writeToSubscriber(sub, ': ping\n\n')
        }
      }, pingMs)
      pingTimer.unref?.()
    }
  }

  const stop = () => {
    if (!active) return
    active = false
    unsubscribeQuota?.()
    if (seatTimer) {
      clearTimeout(seatTimer)
      seatTimer = null
    }
    if (proxyTimer) {
      clearTimeout(proxyTimer)
      proxyTimer = null
    }
    if (pollTimer) {
      clearInterval(pollTimer)
      pollTimer = null
    }
    if (pingTimer) {
      clearInterval(pingTimer)
      pingTimer = null
    }
    scheduler?.off?.('change', onSeatChange)
    scheduler = null
    proxyPool?.off?.('change', onProxyChange)
    seatsPending = false
    visibleVmCache.clear()
    onEmpty?.()
  }

  const subscribe = ({
    req,
    res,
    writeSSEHeaders,
    visibleVmIds = null,
    visibleVmIdsCacheKey = null,
    visibleVmIdsCacheTtlMs = 0,
  }) => {
    writeSSEHeaders(res)
    const sub = {
      res,
      visibleVmIds,
      visibleVmIdsCacheKey,
      visibleVmIdsCacheTtlMs,
      closed: false,
      close() {
        if (sub.closed) return
        sub.closed = true
        subscribers.delete(sub)
        if (subscribers.size === 0) stop()
      },
    }

    const wasEmpty = subscribers.size === 0
    subscribers.add(sub)
    if (wasEmpty) start()
    else bind()

    req.on('close', sub.close)
    res.on('close', sub.close)
    res.on('error', sub.close)

    // Initial snapshot via singleflight so concurrent connects share one fetch.
    void fetchSeatSnapshotSingleflight().then((snap) => {
      if (!sub.closed) deliverSeatsToTargets(snap, [sub])
    })
    sendProxiesToTargets([sub])
    return sub
  }

  return {
    subscribe,
    subscriberCount: () => subscribers.size,
    isActive: () => active,
    invalidateVisibleVmCache: () => visibleVmCache.clear(),
    stop,
  }
}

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
  visibleVmIdsCacheKey = null,
  visibleVmIdsCacheTtlMs = 0,
  hub = null,
  quotaFeed = null,
  hubKey = null,
  throttleMs = SEAT_STREAM_THROTTLE_MS,
  pollMs = SEAT_STREAM_POLL_MS,
  pingMs = SEAT_STREAM_PING_MS,
}) {
  let targetHub = hub
  if (!targetHub) {
    const matchKey = resolveHubMatchKey({ hubKey, getScheduler, getSchedulerRuntime, schedulerRuntime })
    let entry = activeHubs.find(
      (item) =>
        item.matchKey === matchKey &&
        item.proxyPool === proxyPool &&
        item.throttleMs === throttleMs &&
        item.pollMs === pollMs &&
        item.pingMs === pingMs,
    )
    if (!entry) {
      entry = { matchKey, proxyPool, throttleMs, pollMs, pingMs, hub: null }
      entry.hub = createPoolSeatStreamHub({
        getScheduler,
        getSchedulerRuntime,
        schedulerRuntime,
        proxyPool,
        throttleMs,
        pollMs,
        pingMs,
        quotaFeed,
        onEmpty: () => {
          const idx = activeHubs.indexOf(entry)
          if (idx !== -1) activeHubs.splice(idx, 1)
        },
      })
      activeHubs.push(entry)
    }
    targetHub = entry.hub
  }
  return targetHub.subscribe({
    req,
    res,
    writeSSEHeaders,
    visibleVmIds,
    visibleVmIdsCacheKey,
    visibleVmIdsCacheTtlMs,
  })
}
