// Input rules adapted from xidongyuandong/claude-code-fanyi (see fanyi/README.md), hooks/register.js and
// mcp/markdown.mjs (MIT, see LICENSE.fanyi). Never search earlier turns.
import { randomBytes } from 'node:crypto'

import { compareQuantities } from './quantities.mjs'

export class TranslationError extends Error {
  constructor(code = 'translation_invalid', reason = 'translation_unknown') {
    super(code)
    this.code = code
    this.reason = code === 'translation_invalid' ? reason : code
  }
}

function texts(content) {
  if (typeof content === 'string') return [content]
  if (!Array.isArray(content)) return []
  return content.flatMap((b) =>
    typeof b === 'string'
      ? [b]
      : ['text', 'input_text'].includes(b?.type) && typeof b.text === 'string'
        ? [b.text]
        : [],
  )
}

// OpenAI conversion may concatenate adjacent user messages. Retain the
// pre-conversion boundary, not the entire merged Claude user turn.
export function currentInput(body, protocol) {
  if (protocol === 'openai.completions') {
    if (Array.isArray(body.prompt) && body.prompt.length > 1) throw new TranslationError('translation_ambiguous')
    const prompt = Array.isArray(body.prompt) ? body.prompt[0] : body.prompt
    return typeof prompt === 'string' ? [prompt + (body.suffix || '')] : []
  }
  const input = protocol === 'openai.responses' ? (body.input ?? body.messages) : body.messages
  if (typeof input === 'string') return [input]
  const last = Array.isArray(input) ? input.at(-1) : null
  if (typeof last === 'string') return [last]
  if (last?.role === 'user') {
    if (Array.isArray(last.content)) {
      const i = last.content.findLastIndex((b) => b?.type === 'tool_result')
      return texts(last.content.slice(i + 1))
    }
    return texts(last.content)
  }
  if (protocol === 'openai.responses' && last?.type === 'input_text') return texts([last])
  return []
}

const nonAscii = /[^\p{ASCII}]/u
const foreignLetter = /(?=[^\x00-\x7f])\p{L}/u
const digits = (s) => s.match(/\d+(?:[.,]\d+)*/g)?.join('|') || ''
// Single pass: a later matcher must never consume a token emitted by
// an earlier one. Keep every alternative anchored or bounded for long inputs.
// Fail back to the original if the provider generated an extra copy. Intentional
// repetition in separate source blocks stays separate.
function doubled(value) {
  const text = value.trim()
  const half = Math.floor(text.length / 2)
  if (half < 3 || (text.length % 2 && !/\s/.test(text[half]))) return false
  const first = text.slice(0, half).trimEnd()
  return first === text.slice(-half).trimStart() && /[.!?。！？]$/.test(first)
}

const quoted = /“[^”\n]*”|「[^」\n]*」|『[^』\n]*』|‘[^’\n]*’|"[^"\n]*"|'[^'\n]*'/
const patterns = (reply) =>
  new RegExp(
    [
      /`[^`\n]+`|\]\([^) \n]+\)|https?:\/\/[^\s)>\]，。！？；]+/,
      /(?:[A-Za-z]:\\|(?:~|\.\.?)?\/)[^\s，。；！？、："'`<>⟦⟧]+/,
      /(?:sk-|ghp_|github_pat_|AKIA)[a-zA-Z0-9_-]{8,}/,
      /(?:Bearer\s+|(?<![\w-])[\w-]{0,64}(?:password|secret|token|api[_-]?key)\s*[:=]\s*)[^\s,;，。]+/,
      /(?<![\w$.])[\w$]+(?:\.[\w$]+)*\([^()\n]*\)/,
      /(?<![\w.-])(?:[a-f0-9]{7,64}\b|[a-z0-9_-]+(?:\.[a-z0-9_-]+)+\b|[\w]+_[\w]+\b)/,
      /\|/,
      ...(reply ? [] : [quoted]),
    ]
      .map((pattern) => pattern.source)
      .join('|'),
    'gi',
  )
const inputPatterns = patterns(false)
const replyPatterns = patterns(true)
const prefix = /^(?:\s*(?:[-*+]\s+\[[ xX]\]\s+|[-*+]\s+|\d+[.)]\s+|#{1,6}\s+|>\s?))*/

function maskText(text, keep, reply) {
  const protectedText = reply ? replyPatterns : inputPatterns
  if (!text.trim() || /^(?:!|\/[a-z][\w:-]*(?:\s|$))/i.test(text)) return keep(text)
  // Never pass system envelopes to the model, including multi-line reminders.
  const envelopes =
    /<(system-reminder|task-notification|ide_selection|ide_opened_file|local-command-stdout|local-command-stderr|command-name|command-message|command-args|user-prompt-submit-hook)>[\s\S]*?<\/\1>/gi
  text = text.replace(/[⟦⟧]/g, keep)
  text = text.replace(envelopes, keep)
  let fence = ''
  return text
    .split(/(\r?\n)/)
    .map((line, i) => {
      if (i % 2) return keep(line)
      const marker = line.match(/^\s*(`{3,}|~{3,})/)?.[1]
      if (fence) {
        if (marker?.startsWith(fence)) fence = ''
        return keep(line)
      }
      if (marker) {
        fence = marker
        return keep(line)
      }
      const start = line.match(prefix)[0]
      const rest = line
        .slice(start.length)
        .split(/(⟦[^⟧]+⟧)/)
        .map((part, index) => (index % 2 ? part : part.replace(protectedText, keep)))
        .join('')
      return (start ? keep(start) : '') + rest.replace(/^\s+|(?<!\s)\s+$/g, keep)
    })
    .join('')
}

// Claude Code often serializes answers as opaque tool output. Only handle an
// explicit JSON answer paired with the immediately preceding question. Never
// guess from a localized transcript or translate other tools' output.
export function typedAnswers(body) {
  const turn = body.messages?.at(-1)
  const prev = body.messages?.at(-2)
  if (
    turn?.role !== 'user' ||
    !Array.isArray(turn.content) ||
    prev?.role !== 'assistant' ||
    !Array.isArray(prev.content)
  )
    return []
  const answers = []
  for (const [index, b] of turn.content.entries()) {
    if (
      b?.type !== 'tool_result' ||
      !b.tool_use_id ||
      b.is_error ||
      typeof b.content !== 'string' ||
      !b.content.startsWith('{') ||
      b.content.length > 32000
    )
      continue
    const call = prev.content.find(
      (a) => a?.type === 'tool_use' && a.id === b.tool_use_id && a.name === 'AskUserQuestion',
    )
    if (!Array.isArray(call?.input?.questions)) continue
    let result
    try {
      result = JSON.parse(b.content)
    } catch {
      continue
    }
    for (const [question, value] of Object.entries(result?.answers ?? {})) {
      const q = call.input.questions.find((q) => q?.question === question)
      if (!q || typeof value !== 'string' || !value.trim()) continue
      const labels = new Set(Array.isArray(q.options) ? q.options.map((o) => o?.label) : [])
      if (labels.has(value) || value.split(', ').every((v) => labels.has(v))) continue
      answers.push({ index, value, field: result.answers, key: question, result })
    }
    if (
      typeof result?.response === 'string' &&
      call.input.questions.length === 1 &&
      !call.input.questions[0]?.options?.length
    ) {
      answers.push({ index, value: result.response, field: result, key: 'response', result })
    }
  }
  return answers
}

// Same threshold as the fork's isMostlyChinese, excluding protected spans.
function mostlyChinese(prose) {
  const letters = prose.match(/\p{L}/gu)?.length || 0
  return letters > 0 && (prose.match(/\p{Script=Han}/gu)?.length || 0) * 2 >= letters
}

export function preparePrompt(body, source, { answers = false, mode = 'zh-en', reply = false, split = false } = {}) {
  const last = body.messages?.at(-1)
  const actual = last?.role === 'user' ? texts(last.content) : []
  const wanted = source ?? actual
  const typed = answers ? typedAnswers(body) : []
  if (!wanted.length && !typed.length) {
    const tools = Array.isArray(last?.content) && last.content.some((b) => b?.type === 'tool_result')
    return { skip: tools ? 'tool_result' : 'no_input' }
  }
  const candidates = [...wanted, ...typed.map((a) => a.value)]
  if (candidates.reduce((n, s) => n + s.length, 0) > 256000) throw new TranslationError('translation_input_too_large')
  const id = randomBytes(5).toString('hex')
  const saved = []
  const marker = new RegExp('⟦' + id + ':(\\d+)⟧', 'g')
  const expand = (s) => s.replace(marker, (_, n) => saved[Number(n)])
  const keep = (s) => '⟦' + id + ':' + (saved.push(expand(s)) - 1) + '⟧'
  const selected = []
  const boundary = '⟦' + id + ':block⟧'
  const inputs = []
  for (const [i, text] of candidates.entries()) {
    if (mode === 'zh-en' && !nonAscii.test(text)) continue
    const quotedPrompt = mode === 'zh-en' && !reply && new RegExp('^(' + quoted.source + ')$').test(text.trim())
    const masked = maskText(text, keep, reply || quotedPrompt)
    const prose = masked.replace(marker, '')
    if (mode === 'zh-en') {
      if (!foreignLetter.test(prose)) continue
    } else if (mode === 'en-zh') {
      if (!/[a-z]/i.test(prose) || mostlyChinese(prose)) continue
    } else if (!/\p{Script=Han}/u.test(prose)) continue
    const index = actual.length - wanted.length + i
    if (i < wanted.length && (index < 0 || actual[index] !== text)) throw new TranslationError('translation_ambiguous')
    selected.push(index)
    inputs.push(masked)
  }
  if (!inputs.length)
    return {
      skip:
        candidates.every((t) => !nonAscii.test(t)) && candidates.some((t) => /[A-Za-z]/.test(t))
          ? 'english'
          : 'unchanged',
    }
  const originals = new Set(candidates)
  const text = inputs.join(boundary)
  if (!split && text.length > 64000) throw new TranslationError('translation_input_too_large')
  return {
    text,
    restore(output, meta = {}) {
      const invalid = (name) => {
        throw new TranslationError('translation_invalid', 'translation_' + name)
      }
      const parts = output.split(boundary)
      if (parts.length !== inputs.length) invalid('layout')
      const replacements = new Map()
      const compare = meta.validator === 'shadow' || meta.validator === 'v2'
      const numbers = { legacy: true, candidate: true, count: 0 }
      if (compare) meta.numbers = numbers
      for (const [i, part] of parts.entries()) {
        const before = inputs[i]
        const plain = part.replace(marker, '')
        if (/[\r\n]/.test(plain) || /<<NO_TRANSLATION_NEEDED>>/.test(part)) invalid('layout')
        if (/[⟦⟧]/.test(plain) || (part.match(marker) || []).join() !== (before.match(marker) || []).join())
          invalid('marker')
        if (
          (mode === 'en-zh' && !mostlyChinese(plain)) ||
          (mode === 'zh-en' && (!/[a-z]/i.test(plain) || foreignLetter.test(plain)))
        )
          invalid('language')
        if (
          (mode === 'en-zh' &&
            /\b(?:not|never|cannot|don['’]t|mustn['’]t|can['’]t)\b/i.test(before) &&
            !/[不禁勿未没无别否]/.test(plain)) ||
          (mode === 'zh-en' &&
            /(?:不要|禁止|不得|不许|勿|不能|不可|不允许)/.test(before) &&
            !/\b(?:not|never|avoid|without|forbid(?:den)?|prohibited|mustn['’]t|don['’]t|cannot|can['’]t|no)\b/i.test(
              plain,
            ))
        )
          invalid('negation')
        const legacy = digits(plain) === digits(before.replace(marker, ''))
        numbers.legacy &&= legacy
        if (compare) {
          // Preserve span boundaries so quantities cannot move across protected code.
          const sep = '⟦⟧'
          const spans = (text) =>
            text.replace(marker, (_, id) => (/^[+-]?\d+(?:[.,]\d+)+$/.test(saved[id]) ? saved[id] : sep)).split(sep)
          const source = spans(before)
          const dest = spans(part)
          for (const [j, span] of source.entries()) {
            const result = compareQuantities(span, dest[j])
            numbers.count += result.count
            if (result.reason) {
              numbers.candidate = false
              if (!numbers.reason)
                Object.assign(numbers, { reason: result.reason, block: i, span: j, index: result.index })
            }
          }
          if (!legacy && numbers.legacyBlock === undefined) numbers.legacyBlock = i
        }
        const restored = expand(part)
        if (mode === 'zh-en' && !reply) {
          const original = expand(before)
          if (doubled(restored) && !doubled(original)) invalid('duplicate')
          if (restored !== original && originals.has(restored)) invalid('duplicate')
          if (/\n\s*→/.test(original) && /\n\s*→/.test(restored)) invalid('ambiguous')
        }
        replacements.set(selected[i], restored)
      }
      if (meta.validator === 'v2' && !numbers.candidate)
        throw new TranslationError('translation_invalid', numbers.reason)
      if (meta.validator !== 'v2' && !numbers.legacy)
        throw new TranslationError('translation_invalid', numbers.reason || 'translation_number_format')
      for (const [i, a] of typed.entries()) {
        const value = replacements.get(actual.length + i)
        if (value !== undefined) a.field[a.key] = value
      }
      let j = 0
      const content =
        typeof last.content === 'string'
          ? replacements.get(0)
          : last.content.map((b) => {
              if (!texts([b]).length) return b
              const translated = replacements.get(j++)
              return translated === undefined ? b : typeof b === 'string' ? translated : { ...b, text: translated }
            })
      for (const [i, a] of typed.entries()) {
        if (replacements.has(actual.length + i))
          content[a.index] = { ...content[a.index], content: JSON.stringify(a.result) }
      }
      return { ...body, messages: [...body.messages.slice(0, -1), { ...last, content }] }
    },
  }
}
