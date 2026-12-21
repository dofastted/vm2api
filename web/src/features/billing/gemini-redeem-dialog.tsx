import { lazy, Suspense, useRef, useState, type RefObject } from 'react'
import { Button } from '@/components/ui/button'

const loadPanel = () => import('@/features/vm/gemini-redeem-panel')
// 静态渲染同步输出表单。浏览器仅在点击兑换入口时加载表单和焦点管理。
const Panel = import.meta.env.SSR
  ? (await loadPanel()).default
  : lazy(loadPanel)

export function GeminiRedeemDialog(props: {
  mode?: 'legacy_release' | 'crag_subscription'
  triggerVisible?: boolean
  triggerLabel?: string
  returnFocusTo?: RefObject<HTMLElement | null>
  confirmDiscard?: boolean
  syncPending?: boolean
  hostId?: string | null
  onDirtyChange?: (dirty: boolean) => void
  onRedeemed: () => void
}) {
  const {
    mode,
    triggerVisible = true,
    syncPending,
    triggerLabel,
    returnFocusTo,
  } = props
  const [open, setOpen] = useState(false)
  const trigger = useRef<HTMLButtonElement>(null)
  const title =
    mode === 'crag_subscription' ? '兑换 CRAGGemini 订阅' : '兑换 CRAGGemini'
  return (
    <>
      {triggerVisible && !syncPending ? (
        <Button
          ref={trigger}
          type='button'
          size='sm'
          variant='outline'
          onClick={() => setOpen(true)}
          onKeyDown={(event) => {
            if (open && event.key === 'Escape') {
              event.preventDefault()
              setOpen(false)
            }
          }}
        >
          {triggerLabel ?? title}
        </Button>
      ) : null}
      {open || import.meta.env.SSR ? (
        <Suspense
          fallback={
            <Button
              variant='outline'
              onClick={() => {
                setOpen(false)
                const target = trigger.current ?? returnFocusTo?.current
                target?.focus()
              }}
            >
              取消加载
            </Button>
          }
        >
          <Panel {...props} open={open} setOpen={setOpen} trigger={trigger} />
        </Suspense>
      ) : null}
    </>
  )
}
