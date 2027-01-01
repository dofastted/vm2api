import { useEffect, useRef } from 'react'
import { useRouterState } from '@tanstack/react-router'
import LoadingBar, { type LoadingBarRef } from 'react-top-loading-bar'
import { usePreparingPage } from '@/stores/navigation-store'

export function NavigationProgress() {
  const ref = useRef<LoadingBarRef>(null)
  const pending = useRouterState({ select: (s) => s.status === 'pending' })
  const preparing = usePreparingPage()

  useEffect(() => {
    if (pending || preparing) {
      ref.current?.continuousStart()
    } else {
      ref.current?.complete()
    }
  }, [pending, preparing])

  return (
    <LoadingBar
      color='var(--muted-foreground)'
      ref={ref}
      shadow={true}
      height={2}
    />
  )
}
