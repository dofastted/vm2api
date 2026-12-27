/** 测试、获取模型失败的原因。认不出的归到 other，原样显示后端的话。 */
export type FailKind =
  | 'bad_key'
  | 'unreachable'
  | 'limit'
  | 'no_models'
  | 'bad_model'
  | 'proxy_gone'
  | 'proxy_off'
  | 'proxy_bad'
  | 'syncing'
  | 'other'

export type Failure = { kind: FailKind; raw: string; status?: number }

type FailText = {
  /** 状态标签。 */
  short: string
  title: string
  why: (host: string) => string
  todo: string
}

export const FAILS: Record<FailKind, FailText> = {
  bad_key: {
    short: '密钥不对',
    title: '上游不认这把密钥',
    why: (h) =>
      `${h} 收到了请求，但拒绝了密钥。多半是没复制完整、已经被删，或者这个地址要用另一种认证方式。`,
    todo: '去上游后台重新复制一把，再粘贴一次。',
  },
  unreachable: {
    short: '地址连不上',
    title: '连不上这个地址',
    why: (h) =>
      `${h} 没有回应。可能是地址写错了，也可能是这台服务器或选的代理到不了那里。`,
    todo: '先核对地址；地址没错就换个代理再试。',
  },
  limit: {
    short: '额度不足或限流',
    title: '额度用完了，或者请求太频繁',
    why: (h) =>
      `${h} 暂时不让用。余额不够要去充值；只是请求太频繁，等一会儿就好。`,
    todo: '先去上游后台看余额；余额够就过一分钟再试。',
  },
  no_models: {
    short: '没有返回模型',
    title: '连上了，但对方没给模型列表',
    why: (h) =>
      `${h} 接受了请求，返回的模型列表是空的。有些中转站不提供列表，不影响使用。`,
    todo: '到上游后台复制一个模型名，手动填上就行。',
  },
  bad_model: {
    short: '没有这个模型',
    title: '上游没有这个模型',
    why: (h) => `${h} 说找不到这次用的模型。`,
    todo: '换一个模型再测；模型名要和上游后台写的一模一样。',
  },
  proxy_gone: {
    short: '代理已删除',
    title: '绑定的代理已经被删除',
    why: () => '这把密钥不会发出请求，也不会改成直连。',
    todo: '重新选一个代理，或者改成直连。',
  },
  proxy_off: {
    short: '代理已停用',
    title: '绑定的代理已经停用',
    why: () => '这把密钥不会发出请求，也不会改成直连。',
    todo: '到代理页启用它，或者换一个代理。',
  },
  proxy_bad: {
    short: '代理地址不对',
    title: '绑定的代理地址不完整',
    why: () => '这把密钥不会发出请求，也不会改成直连。',
    todo: '到代理页改好地址，或者换一个代理。',
  },
  syncing: {
    short: '还在生效',
    title: '调用密钥刚建好，还没生效',
    why: () => '新密钥要等网关同步一次才能用，一般几秒钟。',
    todo: '过几秒再测一次。',
  },
  other: {
    short: '没通过',
    title: '没有通过',
    why: () => '',
    todo: '',
  },
}

/** 只是等一等或补一项就好的，不用红色。 */
export const SOFT_FAILS: FailKind[] = ['no_models', 'limit', 'syncing']

const CODES: Record<string, FailKind> = {
  proxy_not_found: 'proxy_gone',
  proxy_disabled: 'proxy_off',
  invalid_proxy_url: 'proxy_bad',
}

/** 面板自己的限速，请求还没发给上游，不能说成上游的问题。 */
export const PANEL_LIMIT = 'gateway_rate_limit'

const TEXTS: [RegExp, FailKind][] = [
  [/^代理已删除/, 'proxy_gone'],
  [/^代理已停用/, 'proxy_off'],
  [/^代理(地址|只支持)/, 'proxy_bad'],
  [
    /credit balance|insufficient[ _](quota|balance|credit)|exceeded your current quota|rate.?limit|too many requests|resource_exhausted|余额不足|额度(不足|已?用[完尽])|请求(过于|太)频繁/i,
    'limit',
  ],
  [
    /(invalid|incorrect)[ _](x-)?(api[ _-]?key|token)|api[ _]key[ _]not[ _]valid|authentication[ _](error|fails|failed)|无效的(令牌|密钥|api ?key)|(令牌|密钥)(无效|已过期)/i,
    'bad_key',
  ],
  [
    /model[^.]{0,80}(not[ _]found|does not exist|not supported|not available)|(no such|unknown|invalid) model|not_found_error[^.]*model|模型[^。]{0,40}(不存在|不支持|未找到)/i,
    'bad_model',
  ],
  [
    /error sending request|timed? ?out|connection (refused|reset|closed)|dns error|tcp connect/i,
    'unreachable',
  ],
]

/**
 * 获取模型时上游的 401 会被面板改成 500，只剩文字可认；测试接口则保留上游状态码。
 * 状态码和文字都认不出时不猜，原样给用户看。
 */
export function classifyFailure(input: {
  status?: number
  code?: string
  message?: string
}): Failure {
  const raw = (input.message || '').trim()
  const bare = /^(?:upstream|上游返回) (\d{3})$/.exec(raw)
  const status = bare ? Number(bare[1]) : input.status || undefined
  const done = (kind: FailKind): Failure => ({
    kind,
    status,
    raw: raw || (status ? `HTTP ${status}` : '没有返回原因'),
  })
  if (input.code === PANEL_LIMIT)
    return {
      kind: 'other',
      status,
      raw: 'vm2api 这边请求太频繁，还没发给上游。等几秒再试。',
    }
  if (input.code && CODES[input.code]) return done(CODES[input.code])
  const text = TEXTS.find(([re]) => re.test(raw))
  if (text) return done(text[1])
  if (status === 401) return done('bad_key')
  if (status === 402 || status === 429) return done('limit')
  return done('other')
}

/** 后端的话有的带句号有的不带，后面还要接着写时补齐，不重复。 */
export const sentence = (text: string) =>
  /[。.！!？?]$/.test(text) ? text : `${text}。`

/** 日常页写在出错那一行：先说原因，再说下一步。 */
export function rowReason(
  kind: FailKind,
  opts: { raw?: string; relay?: boolean }
): string {
  switch (kind) {
    case 'bad_key':
      return `上游不认这把密钥。去上游后台重新复制一把，再换上。${
        opts.relay ? '中转站也可能要换认证方式，在「更多设置」里。' : ''
      }`
    case 'unreachable':
      return '连不上上游，一直没有回应。换一个代理，或者核对上面的地址。'
    case 'limit':
      return '额度用完了，或者请求太频繁。先去上游后台看余额，够的话等一分钟再测。'
    case 'bad_model':
      return '上游没有这个模型。在下面「换测试内容」里改一个模型再测。'
    case 'proxy_gone':
      return '绑定的代理已经被删除，这把不会发出请求。重新选一个，或者改成直连。'
    case 'proxy_off':
      return '绑定的代理已经停用，这把不会发出请求。到代理页启用它，或者换一个。'
    case 'proxy_bad':
      return '绑定的代理地址不完整，这把不会发出请求。到代理页改好，或者换一个。'
    default:
      if (!opts.raw) return '上次没通过，再测一次看原因。'
      return /^上游返回/.test(opts.raw) ? opts.raw : `返回的是：${opts.raw}`
  }
}
