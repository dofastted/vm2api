import { Children, isValidElement, type ReactNode } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { expect, it, vi } from 'vitest'
import { cragGeminiPromptProblem } from './google-prompt'
import { PromptCleanup } from './prompt-cleanup'

function elements(
  node: ReactNode
): React.ReactElement<Record<string, unknown>>[] {
  return Children.toArray(node).flatMap((child) =>
    isValidElement<{ children?: ReactNode }>(child)
      ? [child, ...elements(child.props.children)]
      : []
  )
}
it('renders defaults and updates a rule without losing other settings', () => {
  const onChange = vi.fn()
  const compat = {
    other: 'keep',
    craggemini_prompt_rewrite_rules: [
      { id: 'r1', pattern: 'old', replacement: 'new', scope: 'prompt' },
    ],
  }
  const tree = PromptCleanup({ compat, onChange })
  expect(renderToStaticMarkup(tree)).toContain('同时清理工具描述')
  const input = elements(tree).find(
    (el) => el.props['aria-label'] === '规则 1 匹配文本'
  )!
  ;(input.props.onChange as (event: { target: { value: string } }) => void)({
    target: { value: 'next' },
  })
  expect(onChange).toHaveBeenCalledWith({
    ...compat,
    craggemini_prompt_rewrite_order: 'after_identity',
    craggemini_prompt_rewrite_rules: [
      { ...compat.craggemini_prompt_rewrite_rules[0], pattern: 'next' },
    ],
  })
})
it('blocks saving invalid or duplicate rules and accepts valid literal rules', () => {
  const rule = { id: 'r1', pattern: 'a.*', replacement: '$&', scope: 'all' }
  expect(
    cragGeminiPromptProblem({ craggemini_prompt_rewrite_rules: [rule] })
  ).toBeNull()
  for (const rules of [
    [{ ...rule, pattern: '' }],
    [rule, rule],
    [{ ...rule, replacement: 'a'.repeat(2049) }],
  ]) {
    expect(
      cragGeminiPromptProblem({ craggemini_prompt_rewrite_rules: rules })
    ).toBeTruthy()
  }
})
it('adds a rule using the UUID helper that supports HTTP admin pages', () => {
  const onChange = vi.fn()
  const tree = PromptCleanup({ compat: {}, onChange })
  const add = elements(tree).find(
    (el) =>
      Array.isArray(el.props.children) &&
      el.props.children[0] === '添加规则（已有 '
  )!
  ;(add.props.onClick as () => void)()
  expect(
    onChange.mock.calls[0][0].craggemini_prompt_rewrite_rules.at(-1).id
  ).toMatch(/^[a-zA-Z0-9_-]{1,64}$/)
})

it('keeps identity and sideload controls independent and restores enabled defaults', () => {
  const onChange = vi.fn()
  const compat = { craggemini_prompt_normalization: 'strict' }
  const tree = PromptCleanup({ compat, onChange })
  const controls = elements(tree)
  const identity = controls.find(
    (el) =>
      el.props.id === 'google-normalize-identity' && el.props.onCheckedChange
  )!
  ;(identity.props.onCheckedChange as (checked: boolean) => void)(false)
  expect(onChange).toHaveBeenLastCalledWith({
    ...compat,
    craggemini_normalize_identity: false,
  })
  const sideload = controls.find(
    (el) => el.props.id === 'google-prompt-sideload'
  )!
  ;(sideload.props.onChange as (e: { target: { value: string } }) => void)({
    target: { value: 'auto' },
  })
  expect(onChange).toHaveBeenLastCalledWith({
    ...compat,
    craggemini_prompt_sideload: 'auto',
  })
  const presets = controls.find((el) => el.props.children === '恢复默认预设')!
  ;(presets.props.onClick as () => void)()
  const next = onChange.mock.calls[onChange.mock.calls.length - 1][0]
  expect(next.craggemini_prompt_rewrite_order).toBe('before_identity')
  expect(next.craggemini_prompt_injection_scope).toBeUndefined()
  expect(
    next.craggemini_prompt_rewrite_rules.every(
      (rule: { inlineCode: boolean }) => rule.inlineCode
    )
  ).toBe(true)
  expect(next.craggemini_prompt_rewrite_rules).toHaveLength(12)
  expect(
    next.craggemini_prompt_rewrite_rules.every(
      (rule: { matching: string }) => rule.matching === 'glob'
    )
  ).toBe(true)
  expect(cragGeminiPromptProblem(next)).toBeNull()
  const second = elements(PromptCleanup({ compat: next, onChange })).find(
    (el) => el.props.children === '恢复默认预设'
  )!
  expect(second.props.disabled).not.toBe(true)
})

it('validates glob rules, preserves literal rules and refuses empty glob matches', () => {
  const base = { id: 'r1', pattern: '*', replacement: '', scope: 'prompt' }
  expect(
    cragGeminiPromptProblem({ craggemini_prompt_rewrite_rules: [base] })
  ).toBeNull()
  expect(
    cragGeminiPromptProblem({
      craggemini_prompt_rewrite_rules: [{ ...base, matching: 'glob' }],
    })
  ).toBeTruthy()
  expect(
    cragGeminiPromptProblem({
      craggemini_prompt_rewrite_rules: [
        { ...base, matching: 'glob', pattern: '\\*' },
      ],
    })
  ).toBeNull()
  expect(
    cragGeminiPromptProblem({ craggemini_prompt_sideload: 'bad' })
  ).toBeTruthy()
})

it('updates boundary, ordering and inline controls while retaining saved rules', () => {
  const onChange = vi.fn()
  const compat = {
    other: 'keep',
    craggemini_prompt_rewrite_rules: [
      { id: 'r', pattern: 'old', replacement: 'new' },
    ],
  }
  const controls = elements(PromptCleanup({ compat, onChange }))
  for (const [id, key, value] of [
    [
      'google-prompt-injection-scope',
      'craggemini_prompt_injection_scope',
      'leading',
    ],
    [
      'google-prompt-rewrite-order',
      'craggemini_prompt_rewrite_order',
      'before_identity',
    ],
  ]) {
    const control = controls.find((el) => el.props.id === id)!
    ;(control.props.onChange as (e: { target: { value: string } }) => void)({
      target: { value },
    })
    expect(onChange).toHaveBeenLastCalledWith({ ...compat, [key]: value })
  }
  const inline = controls.find(
    (el) => el.props['aria-label'] === '规则 1 匹配行内代码'
  )!
  ;(inline.props.onCheckedChange as (value: boolean) => void)(true)
  expect(onChange).toHaveBeenLastCalledWith({
    ...compat,
    craggemini_prompt_rewrite_order: 'after_identity',
    craggemini_prompt_rewrite_rules: [
      { ...compat.craggemini_prompt_rewrite_rules[0], inlineCode: true },
    ],
  })
  for (const invalid of [
    { craggemini_prompt_injection_scope: 'all' },
    { craggemini_prompt_rewrite_order: 'bad' },
    {
      craggemini_prompt_rewrite_rules: [
        { ...compat.craggemini_prompt_rewrite_rules[0], inlineCode: 'true' },
      ],
    },
  ])
    expect(cragGeminiPromptProblem(invalid)).toBeTruthy()
})

it('starts with enabled defaults and preserves their order when editing or removing them', () => {
  const onChange = vi.fn()
  const tree = PromptCleanup({ compat: {}, onChange })
  const controls = elements(tree)
  const toggles = controls.filter((el) =>
    /^启用规则 /.test(String(el.props['aria-label']))
  )
  expect(toggles).toHaveLength(12)
  expect(toggles.every((el) => el.props.checked === true)).toBe(true)
  expect(
    controls.find((el) => el.props.id === 'google-prompt-rewrite-order')?.props
      .value
  ).toBe('before_identity')
  expect(renderToStaticMarkup(tree)).not.toContain('AM')
  ;(toggles[0].props.onCheckedChange as (checked: boolean) => void)(false)
  let saved = onChange.mock.calls[onChange.mock.calls.length - 1][0]
  expect(saved.craggemini_prompt_rewrite_order).toBe('before_identity')
  expect(saved.craggemini_prompt_rewrite_rules[0].enabled).toBe(false)
  for (let i = 0; i < 12; i++) {
    const remove = elements(PromptCleanup({ compat: saved, onChange })).find(
      (el) => el.props.children === '删除'
    )!
    ;(remove.props.onClick as () => void)()
    saved = onChange.mock.calls[onChange.mock.calls.length - 1][0]
  }
  expect(saved.craggemini_prompt_rewrite_rules).toEqual([])
  expect(
    elements(PromptCleanup({ compat: saved, onChange })).some(
      (el) => el.props.children === '删除'
    )
  ).toBe(false)
})

it('restores all defaults with a customized list, preserving unrelated switches', () => {
  const onChange = vi.fn()
  const compat = {
    other: 'keep',
    craggemini_prompt_normalization: 'off',
    craggemini_normalize_identity: false,
    craggemini_prompt_sideload: 'always',
    craggemini_prompt_injection_scope: 'leading',
    craggemini_prompt_rewrite_order: 'after_identity',
    craggemini_prompt_rewrite_rules: Array.from({ length: 32 }, (_, i) => ({
      id: `custom-${i}`,
      pattern: 'old',
      replacement: 'new',
      enabled: false,
    })),
  }
  const restore = elements(PromptCleanup({ compat, onChange })).find(
    (el) => el.props.children === '恢复默认预设'
  )!
  expect(restore.props.disabled).not.toBe(true)
  ;(restore.props.onClick as () => void)()
  const next = onChange.mock.calls[0][0]
  expect(next).toMatchObject({
    ...compat,
    craggemini_prompt_rewrite_order: 'before_identity',
    craggemini_prompt_rewrite_rules: expect.any(Array),
  })
  expect(next.craggemini_prompt_rewrite_rules).toHaveLength(12)
  expect(
    next.craggemini_prompt_rewrite_rules.every(
      (r: { enabled: boolean; id: string }) =>
        r.enabled && r.id.startsWith('preset-')
    )
  ).toBe(true)
})

it('accepts more than 32 rules and still allows adding another rule', () => {
  const rules = Array.from({ length: 40 }, (_, index) => ({
    id: `rule-${index}`,
    pattern: `old-${index}`,
    replacement: 'new',
  }))
  expect(
    cragGeminiPromptProblem({ craggemini_prompt_rewrite_rules: rules })
  ).toBeNull()
  const onChange = vi.fn()
  const tree = PromptCleanup({
    compat: { craggemini_prompt_rewrite_rules: rules },
    onChange,
  })
  const add = elements(tree).find(
    (el) =>
      Array.isArray(el.props.children) &&
      el.props.children[0] === '添加规则（已有 '
  )!
  expect(add.props.disabled).not.toBe(true)
  ;(add.props.onClick as () => void)()
  expect(
    onChange.mock.calls[0][0].craggemini_prompt_rewrite_rules
  ).toHaveLength(41)
})
