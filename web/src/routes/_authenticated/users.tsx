import { createFileRoute } from '@tanstack/react-router'
import { UsersRoutePage } from '@/features/users'
import { validateUsersSearch } from '@/features/users/user-vm-search'

export const Route = createFileRoute('/_authenticated/users')({
  validateSearch: validateUsersSearch,
  component: UsersRoutePage,
})
