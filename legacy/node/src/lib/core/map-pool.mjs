export function mapPool(items, concurrency, fn) {
  if (!items.length) return Promise.resolve([])
  const out = new Array(items.length)
  let cursor = 0
  const workers = Math.max(1, Math.min(Number(concurrency) || 1, items.length))
  async function work() {
    while (cursor < items.length) {
      const index = cursor++
      out[index] = await fn(items[index], index)
    }
  }
  return Promise.all(Array.from({ length: workers }, () => work())).then(() => out)
}
