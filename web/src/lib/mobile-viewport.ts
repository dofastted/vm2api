/** 手机版的分界，和 Tailwind 的 `md` 一致：768px 起是电脑版。 */
export const MOBILE_QUERY = '(max-width: 767px)'

/** 路由守卫、登录跳转等组件之外的地方用；组件里用 `useIsMobile`。 */
export function isMobileViewport(): boolean {
  return (
    typeof window !== 'undefined' &&
    typeof window.matchMedia === 'function' &&
    window.matchMedia(MOBILE_QUERY).matches
  )
}
