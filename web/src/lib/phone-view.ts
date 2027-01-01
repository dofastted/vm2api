import { create } from 'zustand'

type PhoneView = 'mobile' | 'desktop'

export const usePhoneView = create<{ view: PhoneView | undefined }>(() => ({
  view:
    typeof document === 'undefined'
      ? undefined
      : (document.documentElement?.dataset?.phone as PhoneView | undefined),
}))

export function switchPhoneView(view: PhoneView) {
  try {
    localStorage.setItem('kin.phone-view', view)
  } catch {
    // 隐私模式写不进去，只在本次打开期间有效
  }
  const meta = document.querySelector<HTMLMetaElement>('meta[name="viewport"]')
  if (meta) meta.content = meta.dataset[view] ?? meta.content
  document.documentElement.dataset.phone = view
  usePhoneView.setState({ view })
  window.scrollTo(0, 0)
}
