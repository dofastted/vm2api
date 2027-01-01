import { useQueryClient } from '@tanstack/react-query'
import { useRouter } from '@tanstack/react-router'
import { meQueryOptions } from '@/features/auth/queries'
import { GeneralError } from '@/features/errors/general-error'

export function AuthenticatedError({
  error,
  reset,
}: {
  error: unknown
  reset: () => void
}) {
  const queryClient = useQueryClient()
  const router = useRouter()
  return (
    <GeneralError
      error={error}
      onRetry={() => {
        queryClient.removeQueries({ queryKey: meQueryOptions().queryKey })
        reset()
        void router.invalidate({ forcePending: true })
      }}
    />
  )
}
