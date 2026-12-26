import { QueryClient } from '@tanstack/react-query'
import { beforeEach, expect, it, vi } from 'vitest'
import { ACCOUNT_KEYS, routingQueryOptions } from '@/features/settings/queries'
import { useOnboardingAction } from './queries'
import type { OnboardingActionInput } from './types'

const mocks = vi.hoisted(() => ({ client: null as unknown }))

vi.mock('@tanstack/react-query', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@tanstack/react-query')>()),
  useQueryClient: () => mocks.client,
  useMutation: (options: unknown) => options,
}))

let client: QueryClient
beforeEach(() => {
  client = new QueryClient()
  mocks.client = client
})

const keys = [routingQueryOptions().queryKey, ...ACCOUNT_KEYS]

/** 保存成功后，哪些已经读过的数据要重新读。 */
async function staleAfter(input: OnboardingActionInput) {
  for (const key of keys) client.setQueryData(key, {})
  // eslint-disable-next-line react-hooks/rules-of-hooks
  const action = useOnboardingAction() as unknown as {
    onSuccess: (data: unknown, input: OnboardingActionInput) => unknown
  }
  await action.onSuccess({}, input)
  return keys.filter((key) => client.getQueryState(key)?.isInvalidated)
}

it('选用法会改并发上限，账号和设置要重新读', async () => {
  expect(await staleAfter({ action: 'profile', mode: 'personal' })).toEqual(
    keys
  )
})

it('跳过或完成引导不重新读账号', async () => {
  expect(await staleAfter('dismiss')).toEqual([])
})
