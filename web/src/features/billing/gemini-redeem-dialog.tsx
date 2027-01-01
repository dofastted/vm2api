import { lazy, Suspense, useRef, useState, type RefObject } from 'react'
import { Button } from '@/components/ui/button'

const loadPanel = () => import('./gemini-redeem-panel')
const Panel = import.meta.env.SSR
  ? (await loadPanel()).default
  : lazy(loadPanel)

export function GeminiRedeemDialog({
  mode = 'legacy_release',
  triggerVisible = true,
  triggerLabel,
  returnFocusTo,
  onRedeemed,
}: {
  mode?: 'legacy_release' | 'crag_subscription'
  triggerVisible?: boolean
  triggerLabel?: string
  returnFocusTo?: RefObject<HTMLElement | null>
  onRedeemed: () => void
}) {
  const [open, setOpen] = useState(false)
  const [opened, setOpened] = useState(false)
  const trigger = useRef<HTMLButtonElement>(null)
  return (
    <>
      {triggerVisible ? (
        <Button
          ref={trigger}
          type='button'
          size='sm'
          variant='outline'
          aria-haspopup='dialog'
          aria-expanded={open}
          onClick={() => {
            setOpened(true)
            setOpen(true)
          }}
        >
          {triggerLabel ??
            (mode === 'crag_subscription'
              ? '兑换 CRAGGemini 订阅'
              : '兑换 CRAGGemini')}
        </Button>
      ) : null}
      {opened || import.meta.env.SSR ? (
        <Suspense fallback={null}>
          <Panel
            mode={mode}
            open={open}
            setOpen={setOpen}
            returnFocusRef={
              triggerVisible ? trigger : (returnFocusTo ?? trigger)
            }
            onRedeemed={onRedeemed}
          />
        </Suspense>
      ) : null}
    </>
  )
}
