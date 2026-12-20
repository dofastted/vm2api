import { useMemo, useState } from 'react'
import {
  useIsMutating,
  useMutation,
  useQuery,
  useQueryClient,
} from '@tanstack/react-query'
import type { TestModelsPayload, Vm } from '@/types/panel-vm'
import { toast } from 'sonner'
import { api, isApiError } from '@/lib/api'
import { isCodexVm } from '@/lib/vm-kind'
import { testModelsQueryOptions } from '@/features/vm/queries'
import type { TestChatResult } from '@/features/vm/test-chat-types'
import { useVmPerms } from '@/features/vm/vm-perms'

/** 详情页测试 Tab 与列表弹窗共用：模型列表、参数、发送与结果。 */
export function useVmTestChat(
  vm: Vm,
  enabled = true,
  onResult?: (result: TestChatResult, model: string) => void
) {
  const id = vm.id
  const qc = useQueryClient()
  const canTest = useVmPerms().testModels
  const testModels = useQuery({
    ...testModelsQueryOptions(id),
    enabled: enabled && canTest && !!id,
  })
  const [prompt, setPrompt] = useState('hello')
  const [model, setModel] = useState('')
  const [maxTokens, setMaxTokens] = useState(8192)
  const [reasoningEffort, setReasoningEffort] = useState('medium')
  const [result, setResult] = useState<TestChatResult | null>(null)
  const models = useMemo(
    () => testModels.data?.items || testModels.data?.models || [],
    [testModels.data]
  )

  const mutationKey = ['panel', 'vm', id, 'test-chat'] as const
  const running = useIsMutating({ mutationKey }) > 0
  const send = useMutation({
    mutationKey,
    mutationFn: (submittedModel: string) =>
      api<TestChatResult>(
        `/api/panel/vms/${encodeURIComponent(id)}/test-chat`,
        {
          method: 'POST',
          body: JSON.stringify({
            model: submittedModel || undefined,
            prompt,
            ...(isCodexVm(vm)
              ? { reasoning_effort: reasoningEffort }
              : { max_tokens: maxTokens }),
          }),
        }
      ),
    onSuccess: (data, submittedModel) => {
      if (data?.vm_id && data.vm_id !== id)
        throw new Error('测试结果与当前槽位不匹配')
      setResult(data)
      onResult?.(data, data.model || submittedModel)
      // 外层 envelope 的 ok 恒为 true（业务成败在剥壳后的 data.ok），
      // 所以失败也会走到这里 —— 不能只 toast.success。
      if (data?.ok) {
        toast.success(
          data.duration_ms == null
            ? '测试成功'
            : `测试成功 · ${data.duration_ms}ms`
        )
      } else {
        const code = data?.error?.code
        const msg = data?.error?.message || '未知错误'
        toast.error(code ? `测试失败：[${code}] ${msg}` : `测试失败：${msg}`)
      }
    },
    onError: (error: Error, submittedModel) => {
      const failure: TestChatResult = {
        ok: false,
        log: [],
        error: {
          message: error.message,
          ...(isApiError(error)
            ? {
                code: error.code || undefined,
                status: error.status || undefined,
                type: error.type,
              }
            : {}),
        },
      }
      setResult(failure)
      onResult?.(failure, submittedModel)
      const code = isApiError(error) ? error.code : ''
      toast.error(code ? `测试失败：[${code}] ${error.message}` : error.message)
    },
  })

  const refreshKey = ['panel', 'vm', id, 'refresh-test-models'] as const
  const refreshModels = useMutation({
    mutationKey: refreshKey,
    mutationFn: () =>
      api<TestModelsPayload>(
        `/api/panel/test-models?vm_id=${encodeURIComponent(id)}&refresh=1`
      ),
    onSuccess: (data) => {
      qc.setQueryData(testModelsQueryOptions(id).queryKey, data)
      toast.success('模型列表已刷新')
    },
    onError: (error: Error) => {
      toast.error(error.message || '刷新模型失败')
    },
  })

  return {
    models,
    model,
    prompt,
    maxTokens,
    reasoningEffort,
    result,
    running,
    modelsRefreshing: testModels.isFetching || refreshModels.isPending,
    modelsError: (refreshModels.error ?? testModels.error)?.message,
    canRefreshModels: canTest,
    onModelChange: setModel,
    onPromptChange: setPrompt,
    onMaxTokensChange: setMaxTokens,
    onReasoningEffortChange: setReasoningEffort,
    onTest: () => {
      // React 尚未提交禁用状态时，第二次点击也必须命中同一槽位的在途请求。
      if (!prompt.trim() || qc.isMutating({ mutationKey })) return
      setResult(null)
      send.mutate(model || models[0]?.id || '')
    },
    onRefreshModels: () => {
      if (!qc.isMutating({ mutationKey: refreshKey }) && !testModels.isFetching)
        refreshModels.mutate()
    },
  }
}
