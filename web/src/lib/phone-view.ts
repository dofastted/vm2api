import { create } from 'zustand'

type PhoneView = 'mobile' | 'desktop'

/**
 * 手机上现在用的是手机版还是电脑版，由 index.html 里的首屏脚本定好写在
 * `<html data-phone>` 上。电脑浏览器没有这个标记，两个切换入口都不出现。
 */
export const usePhoneView = create<{ view: PhoneView | undefined }>(() => ({
  view:
    typeof document === 'undefined'
      ? undefined
      : (document.documentElement?.dataset?.phone as PhoneView | undefined),
}))

/** 整个面板一起换：改页面宽度，CSS 的 `md` 分界和 `useIsMobile` 都会跟着变。 */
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
