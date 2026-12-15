/**
 * Enhanced Telegram Bot API client for one-way operational notifications.
 *
 * Features:
 * - Strict HTML escaping & safe <= 4096-char line-boundary chunking
 * - Proxy support via `createProxyAgent` + `node-fetch` (http/https/socks5/socks5h)
 * - HTTP 429 `retry_after` backoff retry
 * - Per-chat send rate limiting (1 msg/s private, 20 msg/min group)
 * - Strict credential redaction (`bot_token`, authenticated `proxy_url`)
 */
import nodeFetch from 'node-fetch'
import { Agent } from 'node:https'
import { createProxyAgent } from '../../vm/proxy-agent.mjs'

export const TELEGRAM_MAX_CHARS = 4096

const lastSendByChat = new Map()
const groupWindowByChat = new Map()
// Telegram's AAAA record can resolve on hosts whose IPv6 egress silently drops
// TLS connections. Keep direct notification delivery on the reachable IPv4 path.
const directAgent = new Agent({ family: 4 })

export function escapeTelegramHtml(text) {
  return String(text ?? '')
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
}

export function stripTelegramHtml(html) {
  return String(html ?? '')
    .replace(/<a\s+href="([^"]*)"[^>]*>(.*?)<\/a>/gi, '$2 ($1)')
    .replace(/<\/?(?:b|strong|i|em|u|ins|s|strike|del|code|pre|blockquote)>/gi, '')
    .replace(/&lt;/g, '<')
    .replace(/&gt;/g, '>')
    .replace(/&quot;/g, '"')
    .replace(/&amp;/g, '&')
}

/**
 * Split a Telegram message into chunks each <= `maxLen` characters.
 * Prefers splitting on blank lines or newline boundaries so balanced per-line
 * HTML tags remain intact.
 */
export function splitTelegramMessage(text, maxLen = TELEGRAM_MAX_CHARS) {
  const input = String(text ?? '')
  const limit = Math.max(64, Math.floor(Number(maxLen) || TELEGRAM_MAX_CHARS))
  if (input.length <= limit) return [input]

  const lines = input.split('\n')
  const chunks = []
  let current = ''

  const pushCurrent = () => {
    if (current) {
      chunks.push(current)
      current = ''
    }
  }

  for (const line of lines) {
    if (line.length > limit) {
      pushCurrent()
      let rest = line
      while (rest.length > limit) {
        chunks.push(rest.slice(0, limit))
        rest = rest.slice(limit)
      }
      current = rest
      continue
    }
    const candidate = current ? `${current}\n${line}` : line
    if (candidate.length > limit) {
      pushCurrent()
      current = line
    } else {
      current = candidate
    }
  }
  pushCurrent()
  return chunks.length ? chunks : ['']
}

export function redactProxyUrl(raw) {
  const s = String(raw || '').trim()
  if (!s) return ''
  try {
    const u = new URL(s)
    if (u.username || u.password) {
      u.username = '***'
      u.password = '***'
      return u.toString()
    }
    return s
  } catch {
    return '***'
  }
}

export function proxyUrlHasCredentials(raw) {
  const s = String(raw || '').trim()
  if (!s) return false
  try {
    const u = new URL(s)
    return !!(u.username || u.password)
  } catch {
    return s.includes('@')
  }
}

export function redactTelegramError(text, secrets = {}) {
  let out = String(text || 'telegram_failed')
  const token = typeof secrets === 'string' ? secrets : secrets?.bot_token
  const proxyUrl = typeof secrets === 'object' ? secrets?.proxy_url : ''
  if (token) out = out.split(token).join('***')
  if (proxyUrl) {
    out = out.split(proxyUrl).join(redactProxyUrl(proxyUrl))
    try {
      const u = new URL(proxyUrl)
      if (u.password) out = out.split(decodeURIComponent(u.password)).join('***')
      if (u.password) out = out.split(u.password).join('***')
    } catch {}
  }
  out = out.replace(/bot\d+:[A-Za-z0-9_-]{10,}/g, 'bot***')
  out = out.replace(/([a-z][a-z0-9+.-]*:\/\/)([^:@/\s]+):([^@/\s]+)@/gi, '$1***:***@')
  return out.slice(0, 180)
}

function defaultSleep(ms) {
  return new Promise((resolve) => {
    const t = setTimeout(resolve, ms)
    if (typeof t.unref === 'function') t.unref()
  })
}

async function applyChatRateLimit(chatId, sleepFn, nowFn) {
  const key = String(chatId || '')
  if (!key) return
  const now = nowFn()
  const isGroup = key.startsWith('-')

  // Private chat: 1 msg/sec; Group chat: 20 msg/min (plus 250ms spacing)
  const minSpacingMs = isGroup ? 250 : 1000
  const last = lastSendByChat.get(key) || 0
  if (now - last < minSpacingMs) {
    await sleepFn(minSpacingMs - (now - last))
  }

  if (isGroup) {
    const tsNow = nowFn()
    const windowMs = 60_000
    const recent = (groupWindowByChat.get(key) || []).filter((t) => tsNow - t < windowMs)
    if (recent.length >= 20) {
      const waitMs = Math.max(250, windowMs - (tsNow - recent[0]))
      await sleepFn(Math.min(waitMs, 5000))
    }
    recent.push(nowFn())
    groupWindowByChat.set(key, recent.slice(-25))
  }

  lastSendByChat.set(key, nowFn())
}

export function resetTelegramRateLimiters() {
  lastSendByChat.clear()
  groupWindowByChat.clear()
}

export async function sendTelegramMessage(cfg, message, opts = {}) {
  const tg = cfg?.telegram || {}
  const botToken = String(tg.bot_token || '').trim()
  const chatId = String(tg.chat_id || '').trim()
  if (!botToken || !chatId) throw new Error('telegram_not_configured')

  const proxyUrl = String(tg.proxy_url || '').trim()
  const useHtml = Boolean(message?.html) && String(tg.parse_mode || 'HTML').toUpperCase() === 'HTML'
  const rawBody = useHtml ? String(message.html) : String(message?.text || message?.title || 'KIN')
  const chunks = splitTelegramMessage(rawBody, opts.maxChars || TELEGRAM_MAX_CHARS)

  const url = `https://api.telegram.org/bot${botToken}/sendMessage`
  const customFetch = typeof opts.fetch === 'function' ? opts.fetch : null
  const fetchFn = customFetch || nodeFetch
  if (typeof fetchFn !== 'function') throw new Error('telegram_fetch_missing')

  let agent = customFetch ? undefined : directAgent
  if (proxyUrl && !customFetch) {
    try {
      agent = createProxyAgent(proxyUrl)
    } catch (err) {
      throw new Error(
        redactTelegramError(err?.message || 'invalid_proxy_url', { bot_token: botToken, proxy_url: proxyUrl }),
      )
    }
  }

  const sleepFn = opts.sleep || defaultSleep
  const nowFn = opts.now || (() => Date.now())
  const maxRetries = Math.max(0, Math.min(4, Number(opts.maxRetries ?? 2)))
  const threadId = /^\d+$/.test(String(tg.thread_id || '').trim()) ? Number(String(tg.thread_id).trim()) : null
  const disableNotification = Boolean(
    tg.disable_notification_low && (message?.severity === 'p2' || message?.severity === 'info'),
  )

  const messageIds = []

  for (let i = 0; i < chunks.length; i += 1) {
    if (!opts.skipRateLimit && (i > 0 || opts.enforceRateLimit)) {
      await applyChatRateLimit(chatId, sleepFn, nowFn)
    }

    const payload = {
      chat_id: chatId,
      text: chunks[i],
      disable_web_page_preview: true,
    }
    if (useHtml) payload.parse_mode = 'HTML'
    if (threadId) payload.message_thread_id = threadId
    if (disableNotification) payload.disable_notification = true

    let attempt = 0
    while (true) {
      let res
      let raw
      try {
        const fetchOpts = {
          method: 'POST',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify(payload),
          signal: opts.signal,
          timeout: 10_000,
        }
        if (agent) fetchOpts.agent = agent
        res = await fetchFn(url, fetchOpts)
        raw = await res.text()
      } catch (err) {
        if (err?.name === 'AbortError') throw err
        const codes = [
          err?.code,
          err?.cause?.code,
          ...(err?.cause?.errors || []).slice(0, 4).map((e) => e?.code),
        ].filter((code) => typeof code === 'string' && /^[A-Z0-9_]{1,64}$/.test(code))
        const detail = [...new Set(codes)].join(', ')
        const message = err?.message || 'telegram_network_error'
        throw new Error(
          redactTelegramError(detail ? `${detail}: ${message}` : message, {
            bot_token: botToken,
            proxy_url: proxyUrl,
          }),
        )
      }

      let data = {}
      try {
        data = raw ? JSON.parse(raw) : {}
      } catch {
        data = { description: raw }
      }

      if (res.status === 429 && attempt < maxRetries) {
        const retryAfterSec = Math.max(1, Math.min(30, Number(data?.parameters?.retry_after || 2)))
        attempt += 1
        await sleepFn(retryAfterSec * 1000)
        continue
      }

      if (!res.ok || data.ok === false) {
        throw new Error(
          redactTelegramError(data.description || `telegram_http_${res.status}`, {
            bot_token: botToken,
            proxy_url: proxyUrl,
          }),
        )
      }

      if (data?.result?.message_id != null) {
        messageIds.push(data.result.message_id)
      }
      break
    }
  }

  return {
    ok: true,
    channel: 'telegram',
    chat_id: chatId,
    chunks: chunks.length,
    parse_mode: useHtml ? 'HTML' : 'TEXT',
    message_ids: messageIds,
  }
}
