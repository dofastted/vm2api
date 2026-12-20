import { pullKernelRelease, describeKernelCatalog } from '../admin/kernel-catalog.mjs'
import { isCragPayloadTag, kernelReleaseHttpStatus } from '../admin/release-kernel.mjs'
import { isReleaseTag } from '../admin/release.mjs'
import { isCustomKvmMode } from './custom-os-runtime.mjs'
import { runFleetUpdate, selectFleetTargets } from './fleet-update.mjs'
import { cragCatalogOptions, installKernelTargets } from './kernel-install.mjs'
import { isKvmRuntime } from './runtime-kind.mjs'
import { resolveKernelDataplane } from './slot-engine.mjs'
import { isCodexVm } from './vm-kind.mjs'
import { isValidVmId } from './vm-file.mjs'
import { containerName, inspectContainer, slotContainerImageMismatch } from './vm-runtime.mjs'

const ALLOWED_COMPONENTS = new Set(['crag', 'telemetry'])

function normalizeComponents(raw) {
  if (raw === undefined || raw === null) return ['crag', 'telemetry']
  if (!Array.isArray(raw) || !raw.length) return null
  const out = []
  for (const entry of raw) {
    const item = String(entry || '').trim()
    if (!ALLOWED_COMPONENTS.has(item)) return null
    if (!out.includes(item)) out.push(item)
  }
  return out
}

function resolveTargetPin(cragEntry, requestedTag) {
  if (requestedTag && isCragPayloadTag(requestedTag)) return { payload_tag: requestedTag }
  if (requestedTag && isReleaseTag(requestedTag)) return { expected_tag: requestedTag }
  if (cragEntry?.payload_tag) return { payload_tag: cragEntry.payload_tag }
  if (cragEntry?.release_tag) return { expected_tag: cragEntry.release_tag }
  return null
}

function isSlotCragUpToDate(vm, cragEntry, targetPin) {
  const inst = vm.kernel_installation
  if (!inst || inst.kernel !== 'crag') return false
  if (targetPin?.payload_tag) return inst.payload_tag === targetPin.payload_tag
  if (targetPin?.expected_tag) {
    if (cragEntry?.payload_tag && inst.payload_tag) return inst.payload_tag === cragEntry.payload_tag
    return !!cragEntry?.version && inst.version === cragEntry.version
  }
  return false
}

function classifySlotCragAction(
  vm,
  {
    routing,
    cragEntry,
    targetPin,
    targetMismatch,
    pendingPullMismatch,
    recreateOutdatedImages,
    inspectFn,
    imageMismatchFn,
  },
) {
  if (isCodexVm(vm)) return { action: 'skip', reason: 'codex_slot' }
  if (resolveKernelDataplane(vm, routing) !== 'crag') {
    return { action: 'skip', reason: 'not_crag_dataplane' }
  }
  // A requested pin is not proof that the cached package has that identity.
  // Validate before both the up-to-date shortcut and image-driven recreation.
  if (targetMismatch && !pendingPullMismatch) {
    return {
      action: 'blocked',
      reason: targetPin?.expected_tag ? 'kernel_release_changed' : 'crag_payload_changed',
    }
  }
  const isLocalRunning = !vm.node_id && vm.status === 'running'
  const runningContainer = isLocalRunning ? inspectFn(containerName(vm.id)) : null
  const imageOutdated = isLocalRunning && isKvmRuntime(vm) ? imageMismatchFn(runningContainer, vm) === true : false

  if (imageOutdated) {
    return {
      action: recreateOutdatedImages ? 'recreate' : 'needs_recreate',
      reason: 'container_image_outdated',
    }
  }
  if (!cragEntry?.ready && !pendingPullMismatch) {
    return { action: 'blocked', reason: cragEntry?.code || 'crag_package_missing' }
  }
  if (!pendingPullMismatch && isSlotCragUpToDate(vm, cragEntry, targetPin)) {
    return { action: 'skip', reason: 'up_to_date' }
  }
  if (vm.status === 'stopped') {
    return { action: 'update_stopped', reason: 'crag_update_available' }
  }
  if (isLocalRunning && isKvmRuntime(vm) && isCustomKvmMode({ vm }) && runningContainer?.running === true) {
    return { action: 'hot_reload', reason: 'crag_update_available' }
  }
  return {
    action: recreateOutdatedImages ? 'recreate' : 'needs_recreate',
    reason: 'recreate_required',
  }
}

function summarizePlan(items, { dryRun = false } = {}) {
  const counts = {
    total: items.length,
    skip: 0,
    hot_reload: 0,
    update_stopped: 0,
    recreate: 0,
    needs_recreate: 0,
    blocked: 0,
    updated: 0,
    deferred: 0,
    failed: 0,
  }
  for (const item of items) {
    if (Object.hasOwn(counts, item.action)) counts[item.action] += 1
    if (item.deferred) counts.deferred += 1
    if (!dryRun && item.ok === true && ['hot_reload', 'update_stopped', 'recreate'].includes(item.action)) {
      counts.updated += 1
    }
    if (item.ok === false) counts.failed += 1
  }
  return counts
}

/**
 * Declarative fleet reconcile: plan and optionally execute zero-downtime CRAG
 * hot-reloads, stopped-slot updates, explicit container recreates, and telemetry refresh.
 */
export async function reconcileFleet(
  projectRoot,
  {
    dryRun = false,
    components: rawComponents,
    ids = null,
    cragTag = '',
    pullCrag = false,
    latest = false,
    recreateOutdatedImages = false,
    concurrency = 4,
    routing = {},
    watchdog,
    poolScheduler,
    ops = {},
    cragSubscription,
    releaseStoppedBinding,
    fetchImpl,
  } = {},
) {
  const components = normalizeComponents(rawComponents)
  if (!components) {
    return {
      ok: false,
      status: 400,
      code: 'reconcile_invalid_components',
      error: 'components 仅支持 crag、telemetry 的非空组合',
    }
  }
  const normalizedTag = String(cragTag || '').trim()
  if (normalizedTag && !isCragPayloadTag(normalizedTag) && !isReleaseTag(normalizedTag)) {
    return {
      ok: false,
      status: 400,
      code: 'reconcile_invalid_tag',
      error: 'crag_tag 必须是有效的 CRAG 发行或载荷标签',
    }
  }
  if (ids !== null && ids !== undefined) {
    if (!Array.isArray(ids) || !ids.length || ids.some((id) => !isValidVmId(String(id || '')))) {
      return {
        ok: false,
        status: 400,
        code: 'reconcile_invalid_ids',
        error: 'ids 必须是非空且合法的槽位编号列表',
      }
    }
  }
  const conc = Number.isInteger(Number(concurrency)) ? Math.max(1, Math.min(8, Number(concurrency))) : 4

  const wantCrag = components.includes('crag')
  const wantTelemetry = components.includes('telemetry')
  const readCatalogFn = ops.describeKernelCatalog || describeKernelCatalog
  const pullFn = ops.pullKernelRelease || pullKernelRelease
  const inspectFn = ops.inspectContainer || inspectContainer
  const imageMismatchFn = ops.slotContainerImageMismatch || slotContainerImageMismatch
  const installFn = ops.installKernelTargets || installKernelTargets
  const telemetryRunner = ops.runFleetUpdate || runFleetUpdate

  let pulledRelease = null
  if (wantCrag && pullCrag && !dryRun) {
    const pulled = await pullFn(
      projectRoot,
      { kernel: 'crag', tag: normalizedTag, latest: normalizedTag ? false : Boolean(latest) },
      { fetchImpl },
    )
    if (!pulled?.ok) {
      return {
        ok: false,
        status: kernelReleaseHttpStatus(pulled?.code || 'kernel_release_unavailable'),
        stage: 'pull_crag',
        code: pulled?.code || 'kernel_release_unavailable',
        error: pulled?.error || '拉取 CRAG 发行包失败',
      }
    }
    pulledRelease = pulled.release || null
  }

  const slots = selectFleetTargets(projectRoot, ids)
  const catalogs = new Map()
  const pins = new Map()
  let wouldPull = false
  function catalogFor(vm) {
    const options = vm ? cragCatalogOptions(projectRoot, vm) : undefined
    const key = `${options?.slotArch}/${!!options?.allowUnbundledStore}`
    if (!catalogs.has(key)) {
      catalogs.set(key, readCatalogFn(projectRoot, options).find((item) => item.id === 'crag') || null)
    }
    return catalogs.get(key)
  }
  const items = slots.map((vm) => {
    const cragEntry = wantCrag ? catalogFor(vm) : null
    const targetPin = resolveTargetPin(cragEntry, normalizedTag)
    if (targetPin) pins.set(vm.id, targetPin)
    const targetMismatch = Boolean(
      (targetPin?.expected_tag && cragEntry?.release_tag !== targetPin.expected_tag) ||
        (targetPin?.payload_tag && cragEntry?.payload_tag !== targetPin.payload_tag),
    )
    const pendingPullMismatch = Boolean(dryRun && pullCrag) && (!cragEntry?.ready || targetMismatch)
    wouldPull ||= pendingPullMismatch
    const plan = wantCrag
      ? classifySlotCragAction(vm, {
          routing,
          cragEntry,
          targetPin,
          targetMismatch,
          pendingPullMismatch,
          recreateOutdatedImages,
          inspectFn,
          imageMismatchFn,
        })
      : { action: 'skip', reason: 'crag_component_disabled' }

    const deferred = plan.action === 'needs_recreate'
    const blocked = plan.action === 'blocked'
    return {
      id: vm.id,
      node_id: vm.node_id || null,
      status: vm.status || null,
      action: plan.action,
      reason: plan.reason,
      deferred,
      ok: blocked ? false : dryRun || plan.action === 'skip' || deferred ? true : null,
      ...(blocked ? { code: plan.reason } : {}),
    }
  })

  if (!dryRun && wantCrag) {
    const executable = items.filter((row) => {
      if (!['hot_reload', 'update_stopped', 'recreate'].includes(row.action)) return false
      if (pins.has(row.id)) return true
      row.ok = false
      row.code = 'crag_package_missing'
      row.error = '请先拉取 CRAG 发行包再执行更新'
      return false
    })
    if (executable.length) {
      const targets = executable.map((row) => ({
        id: row.id,
        kernel: 'crag',
        update_existing: true,
        ...pins.get(row.id),
      }))
      const report = await installFn({
        projectRoot,
        targets,
        routing,
        watchdog,
        poolScheduler,
        ops,
        cragSubscription,
        releaseStoppedBinding,
      })
      const byId = new Map((report?.items || []).map((entry) => [entry.id, entry]))
      for (const row of executable) {
        const outcome = byId.get(row.id)
        if (!outcome) {
          row.ok = false
          row.code = 'kernel_install_missing_result'
          row.error = '内核安装未返回槽位结果'
          continue
        }
        row.ok = outcome.ok === true
        if (outcome.version) row.version = outcome.version
        if (outcome.payload_tag) row.payload_tag = outcome.payload_tag
        if (outcome.restarted !== undefined) row.restarted = outcome.restarted
        if (outcome.rolled_back) row.rolled_back = true
        if (!outcome.ok) {
          row.code = outcome.code || 'kernel_install_failed'
          row.error = outcome.error || 'CRAG 更新失败'
        }
      }
    }
  }

  let telemetryReport = null
  if (wantTelemetry) {
    if (dryRun) {
      telemetryReport = {
        action: 'telemetry',
        dry_run: true,
        eligible_count: slots.filter((vm) => !isCodexVm(vm) && resolveKernelDataplane(vm, routing) === 'crag').length,
      }
    } else {
      const rawTelemetry = await telemetryRunner(projectRoot, {
        action: 'telemetry',
        ids,
        concurrency: conc,
        routing,
        telemetryLifecycle: { watchdog, poolScheduler },
      })
      const unsupportedIds = new Set(
        (rawTelemetry?.items || [])
          .filter((item) => !item.ok && item.code === 'telemetry_unsupported')
          .map((i) => i.id),
      )
      const normalizedItems = (rawTelemetry?.items || []).map((item) =>
        unsupportedIds.has(item.id) ? { ...item, ok: true, skipped: true, skip_reason: 'telemetry_unsupported' } : item,
      )
      const okCount = normalizedItems.filter((item) => item.ok).length
      const skippedCount = normalizedItems.filter((item) => item.skipped).length
      const failedCount = normalizedItems.length - okCount
      telemetryReport = {
        ...rawTelemetry,
        ok_count: okCount,
        skipped_count: skippedCount,
        failed_count: failedCount,
        items: normalizedItems,
      }
    }
  }

  const summary = summarizePlan(items, { dryRun })
  const telemetryFailed = Number(telemetryReport?.failed_count || 0)
  summary.failed += telemetryFailed
  const ok = summary.failed === 0

  if (wantCrag && !catalogs.size) catalogFor(null)
  const entries = [...catalogs.values()]
  const common = (key) => {
    const value = entries[0]?.[key]
    return value && entries.every((entry) => entry?.[key] === value) ? value : null
  }
  return {
    ok,
    dry_run: dryRun,
    components,
    recreate_outdated_images: recreateOutdatedImages,
    ...(wantCrag
      ? {
          crag_target: {
            version: common('version'),
            payload_tag: common('payload_tag'),
            release_tag: common('release_tag'),
            ...(normalizedTag ? { requested_tag: normalizedTag } : {}),
            ready: entries.every((entry) => entry?.ready === true),
            pulled: !!pulledRelease,
            ...(dryRun && pullCrag ? { would_pull: wouldPull } : {}),
          },
        }
      : {}),
    summary,
    items,
    telemetry: telemetryReport,
  }
}
