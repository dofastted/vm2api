export type SlashLine = {
  clean: boolean
  buf: string | null
}

export type SlashAction =
  | { kind: 'shell'; data: string }
  | { kind: 'echo'; data: string }
  | { kind: 'run'; name: string; echoed: number }

export const SLASH_IDLE: SlashLine = { clean: true, buf: null }

export function eraseEcho(n: number): string {
  return n > 0 ? `${'\b'.repeat(n)}\x1b[K` : ''
}

function resetsLine(data: string): boolean {
  const last = data[data.length - 1]
  return last === '\r' || last === '\x03' || last === '\x15'
}

function printable(data: string): boolean {
  // eslint-disable-next-line no-control-regex
  return data.length > 0 && !/[\x00-\x1f\x7f]/.test(data)
}

function handOff(buf: string, data: string) {
  const sent = buf + data
  return {
    line: { clean: resetsLine(sent), buf: null },
    actions: [
      { kind: 'echo', data: eraseEcho(buf.length) },
      { kind: 'shell', data: sent },
    ] as SlashAction[],
  }
}

export function slashInput(
  line: SlashLine,
  data: string,
  names: readonly string[],
  intercept: boolean
): { line: SlashLine; actions: SlashAction[] } {
  const { buf } = line
  if (!intercept && buf !== null) return handOff(buf, data)
  const text =
    data.startsWith('\x1b[200~') && data.endsWith('\x1b[201~')
      ? data.slice(6, -6)
      : data
  if (buf === null) {
    if (
      line.clean &&
      intercept &&
      text.startsWith('/') &&
      names.some((name) => name.startsWith(text))
    ) {
      return {
        line: { clean: true, buf: text },
        actions: [{ kind: 'echo', data: text }],
      }
    }
    return {
      line: { clean: resetsLine(data), buf: null },
      actions: [{ kind: 'shell', data }],
    }
  }

  if (data === '\r') {
    if (names.includes(buf)) {
      return {
        line: SLASH_IDLE,
        actions: [{ kind: 'run', name: buf, echoed: buf.length }],
      }
    }
    return handOff(buf, data)
  }
  if (data === '\x7f' || data === '\b') {
    if (buf.length > 1) {
      return {
        line: { clean: true, buf: buf.slice(0, -1) },
        actions: [{ kind: 'echo', data: '\b \b' }],
      }
    }
    return { line: SLASH_IDLE, actions: [{ kind: 'echo', data: '\b \b' }] }
  }
  if (data === '\x03') {
    return {
      line: SLASH_IDLE,
      actions: [{ kind: 'echo', data: eraseEcho(buf.length) }],
    }
  }
  if (data === '\t') {
    const hits = names.filter((n) => n.startsWith(buf))
    if (hits.length !== 1) return { line, actions: [] }
    const rest = hits[0].slice(buf.length)
    return {
      line: { clean: true, buf: hits[0] },
      actions: rest ? [{ kind: 'echo', data: rest }] : [],
    }
  }
  if (printable(text)) {
    const next = buf + text
    if (names.some((n) => n.startsWith(next))) {
      return {
        line: { clean: true, buf: next },
        actions: [{ kind: 'echo', data: text }],
      }
    }
  }
  return handOff(buf, data)
}
