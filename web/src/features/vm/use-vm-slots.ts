import { useEffect, useMemo, useRef, useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import type { PoolBriefRef } from '@/types/panel-pools'
import type { Vm, VmProxySnap } from '@/types/panel-vm'
import { useNow } from '@/hooks/use-now'
import { capabilitiesFor } from '@/features/auth/capabilities'
import { meQueryOptions } from '@/features/auth/queries'
import type { GeminiEnvironment } from '@/features/import/gemini-environments'
import {
  geminiInventoryOptions,
  geminiPayloadIssue,
} from '@/features/import/gemini-operations'
import { buildNodePoolsIndex } from '@/features/pools/node-pool-badges'
import { schedulerPoolsQueryOptions } from '@/features/pools/queries'
import { proxiesQueryOptions } from '@/features/proxies/queries'
import {
  buildProxyMap,
  geminiSlot,
  geminiSlotExpiryEpoch,
  hasGeminiPendingExpiry,
} from '@/features/vm/gemini-slot'
import { vmsListQueryOptions } from '@/features/vm/queries'
import { usePoolSeatStream } from '@/features/vm/use-pool-seat-stream'

const LIVE_POLL_MS = 5000
const LIVE_SSE_RECONCILE_MS = 30_000
export const BACKGROUND_POLL_MS = 60_000

export function vmSlotsPollIntervals({
  live,
  streamConnected,
}: {
  live: boolean
  streamConnected: boolean
}): { vmsPollMs: number; geminiPollMs: number } {
  if (!live) {
    return { vmsPollMs: BACKGROUND_POLL_MS, geminiPollMs: BACKGROUND_POLL_MS }
  }
  const pollMs = streamConnected ? LIVE_SSE_RECONCILE_MS : LIVE_POLL_MS
  return { vmsPollMs: pollMs, geminiPollMs: pollMs }
}

export function useVmSlots({ live = true }: { live?: boolean } = {}) {
  const [seatStreamLive, setSeatStreamLive] = useState(false)
  const { vmsPollMs, geminiPollMs } = vmSlotsPollIntervals({
    live,
    streamConnected: live && seatStreamLive,
  })
  const me = useQuery(meQueryOptions())
  const vmsQ = useQuery(vmsListQueryOptions(vmsPollMs))
  const isAdmin = me.data?.role === 'admin'
  const readOnly = me.data != null && capabilitiesFor(me.data).readOnly
  const gemini = useQuery({
    ...geminiInventoryOptions(geminiPollMs),
    enabled: isAdmin,
  })
  const proxies = useQuery({
    ...proxiesQueryOptions(),
    enabled: isAdmin && live,
  })
  const schedulerPools = useQuery({
    ...schedulerPoolsQueryOptions(),
    enabled: isAdmin && live,
    retry: false,
  })
  usePoolSeatStream(live, setSeatStreamLive)
  const vms: Vm[] = useMemo(
    () =>
      (vmsQ.data?.items || []).map((vm) => {
        if (vm.today_output_tokens != null || vm.today_tokens == null) return vm
        const derivedOut = Math.max(
          0,
          Number(vm.today_tokens) -
            Number(vm.today_input_tokens || 0) -
            Number(vm.today_cache_read_tokens || 0) -
            Number(vm.today_cache_creation_tokens || 0)
        )
        return { ...vm, today_output_tokens: derivedOut }
      }),
    [vmsQ.data?.items]
  )
  const geminiInventory = isAdmin ? gemini.data : undefined
  const geminiNeedsMaintenance =
    gemini.isError ||
    (geminiInventory &&
      (!geminiInventory.available ||
        !!geminiPayloadIssue(geminiInventory) ||
        !!geminiInventory.oauth_runtime_issue))
  const proxyById = useMemo(
    () => buildProxyMap(proxies.data?.proxies),
    [proxies.data?.proxies]
  )
  const poolsByNode = useMemo(
    () => buildNodePoolsIndex(isAdmin ? schedulerPools.data : undefined),
    [isAdmin, schedulerPools.data]
  )
  const geminiHostKey = geminiInventory
    ? `${geminiInventory.available ? 1 : 0}|${geminiInventory.payload_issue ?? ''}|${geminiInventory.payload_state ?? ''}|${geminiInventory.release_activated ?? ''}|${geminiInventory.oauth_runtime_issue ?? ''}`
    : ''
  const geminiHasPendingExpiry = useMemo(
    () =>
      Boolean(
        geminiInventory?.available &&
        hasGeminiPendingExpiry(geminiInventory.environments)
      ),
    [geminiInventory]
  )
  const geminiClockNow = useNow(60_000, geminiHasPendingExpiry)
  const geminiSlotCacheRef = useRef<
    Map<
      string,
      {
        env: GeminiEnvironment
        proxy: VmProxySnap | undefined
        hostKey: string
        expiryEpoch: number
        slot: Vm
      }
    >
  >(new Map())
  const rawSlots = useMemo(() => {
    if (!geminiInventory?.available) {
      geminiSlotCacheRef.current.clear()
      return vms
    }
    const prevCache = geminiSlotCacheRef.current
    const nextCache = new Map<
      string,
      {
        env: GeminiEnvironment
        proxy: VmProxySnap | undefined
        hostKey: string
        expiryEpoch: number
        slot: Vm
      }
    >()
    const geminiSlots = geminiInventory.environments.map((environment) => {
      const proxy = environment.proxy_id
        ? proxyById.get(environment.proxy_id)
        : undefined
      const expiryEpoch = geminiSlotExpiryEpoch(environment, geminiClockNow)
      const cached = prevCache.get(environment.id)
      if (
        cached &&
        cached.env === environment &&
        cached.proxy === proxy &&
        cached.hostKey === geminiHostKey &&
        cached.expiryEpoch === expiryEpoch
      ) {
        nextCache.set(environment.id, cached)
        return cached.slot
      }
      const slot = geminiSlot(
        environment,
        geminiInventory,
        proxyById,
        geminiClockNow
      )
      nextCache.set(environment.id, {
        env: environment,
        proxy,
        hostKey: geminiHostKey,
        expiryEpoch,
        slot,
      })
      return slot
    })
    geminiSlotCacheRef.current = nextCache
    return [...vms, ...geminiSlots]
  }, [vms, geminiInventory, proxyById, geminiHostKey, geminiClockNow])
  const slotPoolsCacheRef = useRef<
    Map<string, { raw: Vm; pools: PoolBriefRef[] | undefined; out: Vm }>
  >(new Map())
  const slots = useMemo(() => {
    if (!poolsByNode.size) {
      slotPoolsCacheRef.current.clear()
      return rawSlots
    }
    const prevCache = slotPoolsCacheRef.current
    const nextCache = new Map<
      string,
      { raw: Vm; pools: PoolBriefRef[] | undefined; out: Vm }
    >()
    const next = rawSlots.map((slot) => {
      const pools = poolsByNode.get(slot.id)
      const cached = prevCache.get(slot.id)
      if (cached && cached.raw === slot && cached.pools === pools) {
        nextCache.set(slot.id, cached)
        return cached.out
      }
      const out = pools?.length ? { ...slot, pools } : slot
      nextCache.set(slot.id, { raw: slot, pools, out })
      return out
    })
    slotPoolsCacheRef.current = nextCache
    return next
  }, [rawSlots, poolsByNode])
  return {
    me,
    vmsQ,
    gemini,
    geminiInventory,
    geminiNeedsMaintenance,
    isAdmin,
    poolsReady: isAdmin && schedulerPools.data !== undefined,
    poolsFailed: isAdmin && schedulerPools.isError,
    readOnly,
    vms,
    slots,
    loaded: vmsQ.data !== undefined && (!isAdmin || gemini.isFetched),
  }
}

export function useVmSortRevision(loaded: boolean) {
  const qc = useQueryClient()
  const [revision, setRevision] = useState(0)
  useEffect(
    () =>
      qc.getMutationCache().subscribe((event) => {
        if (
          event.type === 'updated' &&
          event.action.type === 'success' &&
          event.mutation.meta?.fleetRefresh &&
          qc.getQueryState(vmsListQueryOptions().queryKey)?.status === 'success'
        ) {
          setRevision((n) => n + 1)
        }
      }),
    [qc]
  )
  return loaded ? revision : null
}
