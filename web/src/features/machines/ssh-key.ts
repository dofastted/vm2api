/**
 * 只收公钥。规则和后端 `kvm.rs` 的 `ssh_key()` 一致，另外多查一步「有没有复制全」：
 * 后端只看开头的类型名，少了半截的公钥能建成，但永远登不进去。
 */
const KINDS = [
  'ssh-ed25519',
  'ssh-rsa',
  'ecdsa-sha2-nistp256',
  'ecdsa-sha2-nistp384',
  'ecdsa-sha2-nistp521',
  'sk-ssh-ed25519@openssh.com',
  'sk-ecdsa-sha2-nistp256@openssh.com',
]

export type KeyCheck =
  | { state: 'empty' }
  | { state: 'ok'; key: string; kind: string; comment: string; note?: string }
  | { state: 'private' }
  | { state: 'bad'; text: string }

/** 私钥的几种样子：OpenSSH / PEM、PuTTY 的 .ppk，以及去掉头尾只剩正文的。 */
export function isPrivateKey(text: string): boolean {
  if (
    /PRIVATE KEY|PuTTY-User-Key-File|Private-(Lines|MAC|Hash)/i.test(text) ||
    /(^|\s)b3BlbnNzaC1rZXktdjE/.test(text)
  ) {
    return true
  }
  // 断成几行的公钥，中间某一行可能碰巧像 PEM 正文：接起来是完整公钥就不算。
  return (
    /(^|\s)M[CGHI][A-Za-z0-9+/]{38}/.test(text) &&
    !/PUBLIC KEY/.test(text) &&
    checkLine(rowsOf(text).join('')).state !== 'ok'
  )
}

const rowsOf = (text: string) =>
  text
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter(Boolean)

type Parsed = 'ok' | 'cut' | 'mismatch' | 'garbage'

function parseBody(kind: string, data: string): Parsed {
  let raw: string
  try {
    raw = atob(data)
  } catch {
    // 长度不是 4 的倍数，多半是少复制了几个字。
    return /^[A-Za-z0-9+/]+=*$/.test(data) ? 'cut' : 'garbage'
  }
  // 逐段读：4 字节长度 + 内容，正好读完才算完整。
  let at = 0
  let fields = 0
  while (at < raw.length) {
    if (at + 4 > raw.length) return 'cut'
    const n =
      ((raw.charCodeAt(at) << 24) >>> 0) +
      (raw.charCodeAt(at + 1) << 16) +
      (raw.charCodeAt(at + 2) << 8) +
      raw.charCodeAt(at + 3)
    if (fields === 0 && raw.slice(at + 4, at + 4 + n) !== kind)
      return raw.length < 4 + kind.length ? 'cut' : 'mismatch'
    at += 4 + n
    if (at > raw.length) return 'cut'
    fields++
  }
  return fields >= (kind === 'ssh-ed25519' ? 2 : 3) ? 'ok' : 'cut'
}

function checkLine(line: string): KeyCheck {
  const [kind, data = '', ...rest] = line.split(/\s+/)
  if (!KINDS.includes(kind)) {
    if (kind === 'ssh-dss')
      return {
        state: 'bad',
        text: '这是旧的 DSA 公钥，新系统已经不认。请按这里的命令生成一个新的。',
      }
    if (/^(cat|type|Get-Content|ssh-keygen|pbcopy|ls|dir)\b/i.test(line))
      return {
        state: 'bad',
        text: '这是命令。请在自己电脑上运行它，再把显示出来的那一行贴进来。',
      }
    if (/^SHA256:|^MD5:/.test(line))
      return {
        state: 'bad',
        text: '这是公钥的指纹，不是公钥。公钥以 ssh-ed25519 或 ssh-rsa 开头。',
      }
    if (/\.pub\b/.test(line) || /^[~/.]|^[A-Za-z]:\\/.test(line))
      return {
        state: 'bad',
        text: '这是文件的位置。要贴的是文件里面的内容，运行这里的命令就能显示出来。',
      }
    if (/^AAAA/.test(line))
      return {
        state: 'bad',
        text: '开头少了一截。请从 ssh-ed25519（或 ssh-rsa）开始，把整行复制过来。',
      }
    return {
      state: 'bad',
      text: '这不像公钥。公钥是一整行，以 ssh-ed25519 或 ssh-rsa 开头。',
    }
  }
  const body = data ? parseBody(kind, data) : 'cut'
  if (body === 'cut')
    return {
      state: 'bad',
      text: '这一行没复制全，建好后会登录不了。请重新复制整行。',
    }
  if (body !== 'ok')
    return { state: 'bad', text: '公钥的内容对不上，请重新复制整行。' }
  const comment = rest.join(' ')
  const key = [kind, data, comment].filter(Boolean).join(' ')
  if (key.length > 8192)
    return { state: 'bad', text: '太长了，这不是一行公钥。' }
  return { state: 'ok', key, kind, comment }
}

/** PuTTYgen 存出来的公钥（RFC 4716）换成一行的写法。 */
function fromSsh2(text: string): string | null {
  const m = text.match(
    /---- BEGIN SSH2 PUBLIC KEY ----([\s\S]*?)---- END SSH2 PUBLIC KEY ----/
  )
  if (!m) return null
  const comment = m[1].match(/^Comment:\s*"?([^"\n\r]*)"?/im)?.[1].trim() ?? ''
  const data = m[1]
    .replace(/\\\r?\n/g, '')
    .split(/\r?\n/)
    .filter((l) => l.trim() && !l.includes(':'))
    .join('')
    .replace(/\s/g, '')
  let kind = ''
  try {
    const raw = atob(data)
    kind = raw.slice(4, 4 + raw.charCodeAt(3))
  } catch {
    return null
  }
  return [kind, data, comment].filter(Boolean).join(' ')
}

export function checkKey(text: string): KeyCheck {
  const t = text.trim()
  if (!t) return { state: 'empty' }
  if (isPrivateKey(t)) return { state: 'private' }
  const putty = fromSsh2(t)
  if (putty) {
    const r = checkLine(putty)
    return r.state === 'ok'
      ? { ...r, note: '已经从 PuTTY 的格式转换好了。' }
      : r
  }
  const rows = rowsOf(t)
  if (rows.length === 1) return checkLine(rows[0])
  const good = rows.filter((l) => checkLine(l).state === 'ok')
  if (good.length > 1)
    return {
      state: 'bad',
      text: `这里有 ${good.length} 个公钥，只能放一个。留下一行就行。`,
    }
  // 终端窗口窄，复制时一行断成了几行。
  const joined = checkLine(rows.join(''))
  if (joined.state === 'ok')
    return { ...joined, note: '断开的几行已经接好了。' }
  return good.length === 1
    ? { state: 'bad', text: '多复制了别的内容。只留 ssh- 开头的那一行。' }
    : checkLine(rows[0])
}

const LAST = 'vm2api-machines-public-key'

/** 上次用过的公钥。存的内容不是完整公钥时当作没有。 */
export function lastKey(): string {
  try {
    const seen = checkKey(localStorage.getItem(LAST) ?? '')
    return seen.state === 'ok' ? seen.key : ''
  } catch {
    return ''
  }
}

/** 只存核对过的公钥，别的一律不写进浏览器。 */
export function rememberKey(text: string) {
  const seen = checkKey(text)
  if (seen.state !== 'ok') return
  try {
    localStorage.setItem(LAST, seen.key)
  } catch {
    // 浏览器不让存就算了，下次再贴。
  }
}

export type Computer = 'unix' | 'windows'
export const myComputer = (): Computer =>
  /Win/i.test(navigator.platform) ? 'windows' : 'unix'

export const KEY_COMMANDS: Record<
  Computer,
  { name: string; open: string; run: string }
> = {
  unix: {
    name: 'macOS / Linux',
    open: '打开「终端」。macOS 按 ⌘ + 空格，搜「终端」。',
    // 有就直接显示，没有就先生成。只动 .pub 不存在的情况，不会覆盖已有的钥匙。
    run: '[ -f ~/.ssh/id_ed25519.pub ] || ssh-keygen -t ed25519 -f ~/.ssh/id_ed25519; cat ~/.ssh/id_ed25519.pub',
  },
  windows: {
    name: 'Windows',
    open: '在「开始」菜单里搜 PowerShell，打开它。',
    // 第一次用的电脑没有 .ssh 目录，不先建好 ssh-keygen 会存不下来。
    run: '$k="$env:USERPROFILE\\.ssh\\id_ed25519"; if(!(Test-Path "$k.pub")){$null=mkdir -Force "$env:USERPROFILE\\.ssh"; ssh-keygen -t ed25519 -f $k}; Get-Content "$k.pub"',
  },
}
