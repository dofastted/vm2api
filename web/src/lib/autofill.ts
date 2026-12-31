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
