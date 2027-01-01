import { lazyRouteComponent } from '@tanstack/react-router'

export const MobileKeys = lazyRouteComponent(
  () => import('./keys-page'),
  'MobileKeys'
)

export const MobileVmPage = lazyRouteComponent(
  () => import('./vm-page'),
  'MobileVmPage'
)
