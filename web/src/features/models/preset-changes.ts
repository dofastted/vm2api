import type { ModelEntry } from './policy'

type Entry = Omit<ModelEntry, 'id'>
type Change = {
  label: string
  current: string
  next: string
  apply: (draft: Entry) => void
}

function show(value: unknown) {
  if (value === true) return '是'
  if (value === false) return '否'
  return String(value ?? '未设置')
}

// Only compare known, editable settings. Never copy an entire seed over a
// discovered row: toggles, aliases, identity and other overrides are independent.
export function presetChanges(model: Entry, preset: Entry) {
  const changes: Change[] = []
  function compare(
    label: string,
    before: unknown,
    after: unknown,
    apply: Change['apply']
  ) {
    if (after == null || before === after) return
    changes.push({ label, current: show(before), next: show(after), apply })
  }
  const labels = {
    max_tokens_cap: '输出上限',
    max_tokens_default: '默认输出',
    default_effort: '缺省 effort',
    on_enabled: 'enabled 处理',
    on_adaptive: 'adaptive 处理',
    thinking_fallback_budget: '回退预算',
  } as const
  for (const key of Object.keys(labels) as (keyof typeof labels)[]) {
    if (key === 'default_effort' && !model.capabilities?.supports_effort)
      continue
    const next = preset.params?.[key]
    compare(labels[key], model.params?.[key], next, (draft) => {
      draft.params = { ...draft.params, [key]: next }
    })
  }
  const caps = preset.capabilities
  // The mode and its two flags are one capability, not three independent choices.
  if (
    caps?.thinking_mode &&
    caps.supports_adaptive != null &&
    caps.requires_adaptive != null
  ) {
    const describe = (entry: Entry) => {
      const c = entry.capabilities
      return [
        c?.thinking_mode ?? '未设置',
        '支持 adaptive: ' + show(c?.supports_adaptive),
        '必须 adaptive: ' + show(c?.requires_adaptive),
      ].join(' · ')
    }
    compare('思考能力', describe(model), describe(preset), (draft) => {
      draft.capabilities = {
        ...draft.capabilities,
        thinking_mode: caps.thinking_mode,
        supports_adaptive: caps.supports_adaptive,
        requires_adaptive: caps.requires_adaptive,
      }
    })
  }
  compare(
    '上下文窗口',
    model.capabilities?.context_window,
    caps?.context_window,
    (draft) => {
      draft.capabilities = {
        ...draft.capabilities,
        context_window: caps?.context_window,
      }
    }
  )
  compare(
    '传递 1M 标记',
    model.betas?.pass_context_1m,
    preset.betas?.pass_context_1m,
    (draft) => {
      draft.betas = {
        ...draft.betas,
        pass_context_1m: preset.betas?.pass_context_1m,
      }
    }
  )
  return changes
}
