import { lazy, Suspense, type ComponentProps } from 'react'

// 首屏组件只引用这里：没有 Gemini 槽位就不下载额度面板。
const load = () => import('@/features/vm/gemini-account-quota')
const Panel = lazy(() =>
  load().then((m) => ({ default: m.GeminiInlineQuotaPanel }))
)
const Project = lazy(() =>
  load().then((m) => ({ default: m.GeminiProjectChip }))
)
const Credits = lazy(() =>
  load().then((m) => ({ default: m.GeminiCreditsBadge }))
)
const Strip = lazy(() =>
  load().then((m) => ({ default: m.GeminiFamilyMiniStrip }))
)

export function GeminiInlineQuotaPanel(props: ComponentProps<typeof Panel>) {
  return (
    <Suspense fallback={<div className='h-20 rounded-lg bg-muted/40' />}>
      <Panel {...props} />
    </Suspense>
  )
}

export function GeminiProjectChip(props: ComponentProps<typeof Project>) {
  return (
    <Suspense fallback={null}>
      <Project {...props} />
    </Suspense>
  )
}

export function GeminiCreditsBadge(props: ComponentProps<typeof Credits>) {
  return (
    <Suspense fallback={null}>
      <Credits {...props} />
    </Suspense>
  )
}

export function GeminiFamilyMiniStrip(props: ComponentProps<typeof Strip>) {
  return props.vm.gemini ? (
    <Suspense fallback={null}>
      <Strip {...props} />
    </Suspense>
  ) : null
}
