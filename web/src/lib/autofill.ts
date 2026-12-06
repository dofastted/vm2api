/**
 * 非鉴权页面统一禁用 Chrome 自动填充（地址/邮箱/表单历史/密码管理器）。
 *
 * Chrome 会忽略 `autocomplete="off"` 对地址/邮箱/密码字段的拦截，
 * 但对非标准值（`HtmlFieldType::kUnrecognized`，如 `chrome-off`）会抑制地址/资料自动填充；
 * 配合非鉴权 `<form autoComplete="off">` 抑制单字段历史，并把非鉴权 `type="password"`
 * 渲染为 `type="text"` + CSS `-webkit-text-security: disc`（`.masked-input`），
 * 彻底避免 Chrome 密码管理器误填或弹出保存密码提示。
 *
 * 仅鉴权登录页（`features/auth/login-page.tsx`）显式传 `allowAutofill` 放行。
 */
export const NO_AUTOFILL_TOKEN = 'chrome-off'

export const NO_AUTOFILL_INPUT_PROPS = {
  autoComplete: NO_AUTOFILL_TOKEN,
} as const

export const NO_AUTOFILL_MASKED_PROPS = {
  autoComplete: NO_AUTOFILL_TOKEN,
  autoCorrect: 'off',
  autoCapitalize: 'off',
  spellCheck: false,
} as const

const NON_TEXT_INPUT_TYPES = new Set([
  'button',
  'checkbox',
  'color',
  'file',
  'hidden',
  'image',
  'radio',
  'range',
  'reset',
  'submit',
])

export function isAutofillableInputType(type: string | undefined) {
  return !type || !NON_TEXT_INPUT_TYPES.has(type)
}
