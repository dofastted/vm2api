import { useEffect, useId, useRef, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import type { RuntimeType } from '@/types/panel-vm'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { Button } from '@/components/ui/button'
import { Label } from '@/components/ui/label'
import { Progress } from '@/components/ui/progress'
import { Textarea } from '@/components/ui/textarea'
import { ChoiceTiles } from '@/components/choice-tiles'
import { dashboardQueryOptions } from '@/features/overview/queries'
import {
  CRAG_DEBIAN13_SLOT_NOTICE,
  isCragDebian13Kernel,
} from '@/features/vm/create-options'
import { kvmAvailabilityFromLocal } from '@/features/vm/machine-spec'
import { vmCreateOptionsQueryOptions } from '@/features/vm/queries'
import {
  readPackageFacts,
  type PackageRead,
} from '@/features/vm/vm-package-view'
import { GEMINI_INVENTORY_KEY } from './gemini-operations'

type ImportResult = {
  platform?: string
  vm?: { id?: string; slot_code?: string | null; status?: string }
  environment?: { id?: string; slot_code?: string | null; name?: string }
  renamed_from?: string | null
  fingerprint_preserved?: boolean
  proxy_created?: boolean
  start_error?: string | null
  official_cc_bootstrap?: { scheduled?: boolean; reason?: string } | null
  probe?: { ok?: boolean; error?: string } | null
}

export function progressOf(
  result: ImportResult | null,
  busy: boolean,
  tick: number
) {
  if (busy) {
    return {
      value: Math.min(88, 12 + tick),
      label: '正在创建槽位',
      detail: '',
    }
  }
  if (result?.environment?.id) {
    const labelId = result.environment.slot_code || result.environment.id
    const detail = result.fingerprint_preserved ? '已保留原环境指纹' : ''
    return { value: 100, label: `${labelId} 已创建`, detail }
  }
  if (!result?.vm?.id) return null
  const started = !result.start_error
  const gptSlot = result.official_cc_bootstrap?.reason === 'gpt_slot'
  const installed = gptSlot || !!result.official_cc_bootstrap?.scheduled
  const probed = !!result.probe?.ok
  const value = probed ? 100 : installed ? 75 : started ? 50 : 25
  const label = !started
    ? `已创建 ${result.vm.id}，启动未完成`
    : !installed
      ? `${result.vm.id} 已启动，初装未排队`
      : !probed
        ? gptSlot
          ? `${result.vm.id} 已启动，探测未完成`
          : `${result.vm.id} 初装已排队，探测未完成`
        : `${result.vm.id} 已创建`
  const renamed = result.renamed_from
    ? `${result.renamed_from} 已占用，落到 ${result.vm.id}`
    : ''
  const failure =
    result.start_error ||
    result.probe?.error ||
    (gptSlot ? '' : result.official_cc_bootstrap?.reason) ||
    ''
  const fpNote = result.fingerprint_preserved ? '已保留原环境指纹' : ''
  const detail = [renamed, fpNote, failure].filter(Boolean).join('；')
  return { value, label, detail }
}

function applyRuntimeToDoc(
  root: Record<string, unknown>,
  runtimeType: RuntimeType
): Record<string, unknown> {
  const vm =
    root.vm && typeof root.vm === 'object' && !Array.isArray(root.vm)
      ? (root.vm as Record<string, unknown>)
      : null
  return {
    ...root,
    runtime_type: runtimeType,
    ...(vm ? { vm: { ...vm, runtime_type: runtimeType } } : {}),
  }
}

export function applyPackageRuntimeOverride(
  doc: unknown,
  runtimeType: RuntimeType
): unknown {
  if (!doc || typeof doc !== 'object' || Array.isArray(doc)) return doc
  const root = doc as Record<string, unknown>
  if (
    root.package &&
    typeof root.package === 'object' &&
    !Array.isArray(root.package)
  ) {
    return {
      ...root,
      package: applyRuntimeToDoc(
        root.package as Record<string, unknown>,
        runtimeType
      ),
    }
  }
  return applyRuntimeToDoc(root, runtimeType)
}

/** 实际提交的包：GPT 包应用运行形态覆盖；其余包原样提交（旧包 3-OS 字段由后端自动归一到 Linux）。 */
export function packageImportBody(input: {
  parsed: unknown
  facts: PackageRead | null
  codexRuntime: RuntimeType
}): unknown {
  const { parsed, facts } = input
  if (facts && facts.ok && facts.isCodex) {
    return applyPackageRuntimeOverride(parsed, input.codexRuntime)
  }
  return parsed
}

export function VmPackageImportCard() {
  const qc = useQueryClient()
  const createOptions = useQuery(vmCreateOptionsQueryOptions())
  const fileRef = useRef<HTMLInputElement>(null)
  const packageFieldId = useId()
  const progressLabelId = useId()
  const [text, setText] = useState('')
  const [parseError, setParseError] = useState('')
  const [result, setResult] = useState<ImportResult | null>(null)
  const [tick, setTick] = useState(0)
  const [codexRuntimeOverride, setCodexRuntimeOverride] =
    useState<RuntimeType | null>(null)
  const resetOverrides = () => {
    setCodexRuntimeOverride(null)
  }
  const importPackage = useMutation({
    mutationFn: (body: unknown) =>
      api<ImportResult>('/api/panel/vms/package', {
        method: 'POST',
        body: JSON.stringify(body),
      }),
    onSuccess: async (data) => {
      setResult(data)
      if (data?.platform === 'gemini' || data?.environment?.id) {
        const labelId =
          data.environment?.slot_code || data.environment?.id || 'Gemini 环境'
        toast.success(`已创建 ${labelId}`)
        await Promise.all([
          qc.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY }),
          qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
        ])
        return
      }
      const id = data?.vm?.id
      toast.success(
        data?.renamed_from
          ? `${data.renamed_from} 已占用，已创建 ${id}`
          : `已创建 ${id || '虚拟机'}`
      )
      await qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey })
    },
    onError: (e: Error) => toast.error(e.message || '导入失败'),
  })

  const busy = importPackage.isPending
  useEffect(() => {
    if (!busy) return
    const timer = window.setInterval(() => setTick((n) => n + 4), 400)
    return () => window.clearInterval(timer)
  }, [busy])

  const facts = parseError ? null : readPackageFacts(text)
  const geminiPackage = !!(facts && facts.ok && facts.isGemini)
  const codexPackage = !!(facts && facts.ok && facts.isCodex)
  const kvmAvail = kvmAvailabilityFromLocal({
    fetching: createOptions.isFetching,
    error: createOptions.error,
    kvm: createOptions.data?.kvm,
  })
  const kvmBlocked =
    kvmAvail.status === 'disabled' || kvmAvail.status === 'unknown'
  const rawCodexRuntime: RuntimeType =
    codexRuntimeOverride ??
    (facts && facts.ok ? facts.runtimeType : null) ??
    'host'
  const codexRuntime: RuntimeType =
    rawCodexRuntime === 'kvm' && kvmBlocked ? 'host' : rawCodexRuntime
  const codexRuntimeLabel =
    codexRuntime === 'host'
      ? '宿主机服务'
      : codexRuntime === 'kvm'
        ? '虚拟机 (KVM)'
        : '容器 (Docker)'

  const submit = () => {
    let parsed: unknown
    try {
      parsed = JSON.parse(text)
    } catch {
      setParseError('JSON 无效，请检查格式后重试')
      return
    }
    setParseError('')
    setTick(0)
    setResult(null)
    importPackage.mutate(
      packageImportBody({
        parsed,
        facts,
        codexRuntime,
      })
    )
  }

  const cragOsPackage = !!(
    facts &&
    facts.ok &&
    !facts.isCodex &&
    !facts.isGemini &&
    isCragDebian13Kernel(facts.kernel)
  )
  const progress = progressOf(result, busy, tick)
  const summary =
    facts && facts.ok
      ? [
          facts.stateless ? `v${facts.version} 无状态` : facts.id,
          facts.platform,
          facts.email !== '—' ? facts.email : null,
          codexPackage ? codexRuntimeLabel : facts.runtime,
          cragOsPackage ? 'CRAG Debian 13' : null,
          facts.fingerprint,
          facts.proxy,
          facts.credential,
        ]
          .filter(Boolean)
          .join(' · ')
      : ''

  return (
    <div className='space-y-4'>
      <p className='max-w-[62ch] text-sm leading-relaxed text-muted-foreground'>
        用一份无状态 JSON 包导入 Anthropic（Docker / KVM）、Gemini 或 Codex
        的整套凭证、邮箱、代理与环境指纹；导入时自动按顺序分配新槽位（兼容旧版
        v1 包）。
      </p>
      <div className='space-y-1.5'>
        <Label htmlFor={packageFieldId}>虚拟机包 JSON</Label>
        <Textarea
          id={packageFieldId}
          className='h-56 font-mono text-[13px] leading-relaxed'
          spellCheck={false}
          value={text}
          disabled={busy}
          placeholder='把 vm2api-vm-package 贴在这里'
          onChange={(e) => {
            setText(e.target.value)
            resetOverrides()
            if (parseError) setParseError('')
          }}
        />
      </div>
      {parseError ? (
        <p className='text-xs text-destructive'>{parseError}</p>
      ) : facts && !facts.ok ? (
        <p className='text-xs text-destructive'>{facts.error}</p>
      ) : summary ? (
        <div className='space-y-3'>
          <p className='truncate font-mono text-xs text-muted-foreground'>
            {summary}
          </p>
          {codexPackage ? (
            <div className='space-y-2 rounded-lg border bg-muted/20 p-3'>
              <div className='space-y-0.5'>
                <p className='text-xs font-medium text-foreground'>
                  GPT 运行形态
                </p>
                <p className='text-xs text-muted-foreground'>
                  默认直接使用宿主机服务（不使用容器 /
                  KVM）；如确需兼容旧方式也可改选 Docker 或 KVM。
                </p>
              </div>
              <ChoiceTiles
                label='导入包运行形态'
                value={codexRuntime}
                onChange={(next) => setCodexRuntimeOverride(next)}
                choices={[
                  {
                    value: 'host',
                    title: '宿主机服务（推荐）',
                    detail: '不使用容器 / KVM，复用宿主机 Rust Codex 内核。',
                  },
                  {
                    value: 'docker',
                    title: '容器 (Docker)',
                    detail: '兼容旧形态：创建轻量占位容器。',
                  },
                  {
                    value: 'kvm',
                    title: '虚拟机 (KVM)',
                    detail:
                      kvmAvail.status === 'disabled' ||
                      kvmAvail.status === 'unknown'
                        ? kvmAvail.reason
                        : '独立内核与硬件指纹，需宿主 /dev/kvm。',
                    disabled: kvmBlocked,
                  },
                ]}
              />
            </div>
          ) : null}
          {cragOsPackage ? (
            <p
              role='note'
              className='text-xs text-[color:var(--status-caution)]'
            >
              {CRAG_DEBIAN13_SLOT_NOTICE}
            </p>
          ) : null}
        </div>
      ) : null}
      {progress ? (
        <div className='space-y-2'>
          <div className='flex items-baseline justify-between gap-3'>
            <p id={progressLabelId} className='text-sm'>
              {progress.label}
            </p>
            <p className='text-xs text-muted-foreground tabular-nums'>
              {Math.round(progress.value)}%
            </p>
          </div>
          <Progress value={progress.value} aria-labelledby={progressLabelId} />
          {progress.detail ? (
            <p className='text-xs text-muted-foreground'>{progress.detail}</p>
          ) : null}
        </div>
      ) : null}
      <div className='flex flex-wrap gap-2'>
        <input
          ref={fileRef}
          type='file'
          accept='application/json,.json'
          className='hidden'
          onChange={(e) => {
            const file = e.target.files?.[0]
            e.target.value = ''
            if (!file) return
            file.text().then((raw) => {
              setText(raw)
              resetOverrides()
              setParseError('')
              setResult(null)
            })
          }}
        />
        <Button
          size='sm'
          variant='outline'
          disabled={busy}
          onClick={() => fileRef.current?.click()}
        >
          选择文件
        </Button>
        <Button
          size='sm'
          loading={busy}
          disabled={!text.trim() || busy}
          onClick={submit}
        >
          {busy
            ? '创建中…'
            : geminiPackage
              ? '导入并创建 Gemini 环境'
              : codexPackage && codexRuntime === 'host'
                ? '导入并创建宿主机槽'
                : '创建槽位'}
        </Button>
      </div>
    </div>
  )
}
