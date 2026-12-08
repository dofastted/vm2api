import { createFileRoute } from '@tanstack/react-router'
import { LifecyclesPage } from '@/features/lifecycles'

export const Route = createFileRoute('/_authenticated/lifecycles')({
  component: LifecyclesPage,
})
