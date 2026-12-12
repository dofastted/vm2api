import type { KernelInstallItem, KernelTarget } from './queries'

// Keep this in sync with the backend's default kernel install concurrency.
const INSTALL_CONCURRENCY = 16

export function createInstallBatch() {
  const active = new Set<string>()
  let unconfirmed = false
  let cancelled = false

  return {
    cancel(cancelOne: (id: string) => Promise<unknown>) {
      if (cancelled || !active.size) return null
      cancelled = true
      return Promise.allSettled(Array.from(active, async (id) => cancelOne(id)))
    },
    async run(
      targets: KernelTarget[],
      install: (target: KernelTarget) => Promise<KernelInstallItem>,
      onProgress: (activeIds: string[], result?: KernelInstallItem) => void
    ) {
      let cursor = 0
      async function work() {
        while (!unconfirmed && !cancelled && cursor < targets.length) {
          const target = targets[cursor++]
          active.add(target.id)
          onProgress([...active])
          let result: KernelInstallItem
          try {
            result = await install(target)
          } finally {
            active.delete(target.id)
          }
          if (result.code === 'kernel_install_unconfirmed') unconfirmed = true
          onProgress([...active], result)
        }
      }
      await Promise.all(
        Array.from(
          { length: Math.min(INSTALL_CONCURRENCY, targets.length) },
          work
        )
      )
      return { unconfirmed, cancelled, submitted: cursor }
    },
  }
}
