import { createFileRoute } from '@tanstack/react-router'
import { MachinesPage } from '@/features/machines'

export const Route = createFileRoute('/_authenticated/machines')({
  component: MachinesPage,
})
