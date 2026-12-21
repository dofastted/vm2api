import { useRef, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import type {
  CustomSpec,
  CustomSpecOs,
  StrippedReport,
} from '@/types/panel-computer-specs'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Textarea } from '@/components/ui/textarea'
import { Segmented } from '@/components/choice-tiles'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { VM_LOCALES } from '@/features/vm/create-options'
import {
  MAC_SPEC_IMPORT_MAX_CHARS,
  SPEC_OS_OPTIONS,
  draftFromSpec,
  emptySpecDraft,
  fieldsFor,
  parseMacSpecImport,
  specDraftErrors,
  specPayload,
  specPreviewRows,
  strippedSummary,
  type SpecDraft,
} from './custom-spec-model'
import { customSpecsQueryOptions, invalidateSpecData } from './queries'
import { PencilIcon, PlusIcon, Trash2Icon } from './spec-icons'

export { strippedSummary } from './custom-spec-model'

const NONE = '__none__'

function osLabel(os: CustomSpecOs): string {
  return SPEC_OS_OPTIONS.find(([id]) => id === os)?.[1] ?? os
}

function specSummary(s: CustomSpec): string {
  const hw = s.hardware
  if (s.os === 'macos')
    return [
      hw.model_identifier,
      hw.chip_brand,
      hw.ram_gb ? `${hw.ram_gb} GB` : '',
    ]
      .filter(Boolean)
      .join(' · ')
  return [
    hw.manufacturer,
    hw.product_name,
    hw.cpu_model,
    hw.ram_gb ? `${hw.ram_gb} GB` : '',
  ]
    .filter(Boolean)
    .join(' · ')
}

function FieldError({ id, text }: { id?: string; text?: string }) {
  if (!text) return null
  return (
    <p id={id} role='alert' className='text-xs text-[color:var(--status-bad)]'>
      {text}
    </p>
  )
}

function errA11y(id: string, err?: string) {
  return err ? ({ 'aria-invalid': true, 'aria-describedby': id } as const) : {}
}

function SpecFieldRow({
  id,
  label,
  required,
  errorId,
  error,
  children,
}: {
  id: string
  label: string
  required?: boolean
  errorId?: string
  error?: string
  children: React.ReactNode
}) {
  return (
    <div className='space-y-1'>
      <Label htmlFor={id}>
        {label}
        {required ? (
          <span className='text-[color:var(--status-bad)]'> *</span>
        ) : null}
      </Label>
      {children}
      <FieldError id={errorId ?? `${id}-error`} text={error} />
    </div>
  )
}

function errorFieldId(key: string) {
  if (key === 'name') return 'custom-spec-name'
  if (key === 'mac_oui') return 'custom-spec-oui'
  if (key === 'preset.locale') return 'custom-spec-locale'
  if (key === 'preset.timezone') return 'custom-spec-tz'
  if (key.startsWith('hardware.'))
    return `custom-spec-hw-${key.slice('hardware.'.length)}`
  return undefined
}

/**
 * 把用户自带的 macOS 特征值（JSON）填进当前草稿。只填表单，不直接保存：
 * 保存仍走同一套字段校验与 `/api/panel/computer-specs` 后端校验。
 */
function MacSpecImport({
  currentName,
  onApply,
}: {
  currentName: string
  onApply: (draft: SpecDraft) => void
}) {
  const fileRef = useRef<HTMLInputElement>(null)
  const [text, setText] = useState('')
  const [error, setError] = useState('')
  const [ignored, setIgnored] = useState<string[] | null>(null)
  const apply = (raw: string) => {
    const res = parseMacSpecImport(raw, currentName)
    if (!res.ok) {
      setError(res.error)
      setIgnored(null)
      return
    }
    setError('')
    setIgnored(res.ignored)
    onApply(res.draft)
  }
  return (
    <fieldset className='space-y-2 rounded-md border border-dashed p-3'>
      <legend className='px-1 text-xs font-medium text-muted-foreground'>
        导入 macOS 特征值（可选）
      </legend>
      <p className='text-xs text-muted-foreground'>
        粘贴一台 Mac 的公开规格 JSON（本页保存格式，或 kin-computer --spec-file
        格式），填入下方表单后照常校验、保存。序列号、UUID、MAC
        后三字节等个人设备标识不会导入，每槽独立随机派生。
      </p>
      <Label htmlFor='custom-spec-import' className='sr-only'>
        macOS 特征值 JSON
      </Label>
      <Textarea
        id='custom-spec-import'
        className='h-24 font-mono text-xs'
        spellCheck={false}
        maxLength={MAC_SPEC_IMPORT_MAX_CHARS}
        placeholder='{"model_identifier": "Mac14,2", "chip_brand": "Apple M2", …}'
        value={text}
        onChange={(e) => {
          setText(e.target.value)
          setError('')
          setIgnored(null)
        }}
        {...(error
          ? {
              'aria-invalid': true,
              'aria-describedby': 'custom-spec-import-error',
            }
          : {})}
      />
      <div className='flex flex-wrap items-center gap-2'>
        <input
          ref={fileRef}
          type='file'
          accept='application/json,.json'
          className='hidden'
          onChange={(e) => {
            const file = e.target.files?.[0]
            e.target.value = ''
            if (!file) return
            if (file.size > MAC_SPEC_IMPORT_MAX_CHARS) {
              setError('内容超过 64 KiB 上限')
              return
            }
            void file.text().then((raw) => {
              setText(raw)
              apply(raw)
            })
          }}
        />
        <Button
          type='button'
          size='sm'
          variant='outline'
          onClick={() => fileRef.current?.click()}
        >
          选择文件
        </Button>
        <Button
          type='button'
          size='sm'
          variant='outline'
          disabled={!text.trim()}
          onClick={() => apply(text)}
        >
          填入表单
        </Button>
        {error ? (
          <span
            id='custom-spec-import-error'
            role='alert'
            className='text-xs text-[color:var(--status-bad)]'
          >
            {error}
          </span>
        ) : ignored ? (
          <span role='status' className='text-xs text-muted-foreground'>
            已填入表单，核对后保存
          </span>
        ) : null}
      </div>
      {ignored?.length ? (
        <p
          role='note'
          data-testid='custom-spec-import-ignored'
          className='text-xs break-words text-[color:var(--status-caution)]'
        >
          未导入 {ignored.length} 个字段（不在规格白名单或格式不对，含序列号 /
          UUID 等个人设备标识）：{ignored.join('、')}
        </p>
      ) : null}
    </fieldset>
  )
}

function SpecEditor({
  initial,
  editingId,
  onDone,
}: {
  initial: SpecDraft
  editingId: string | null
  onDone: () => void
}) {
  const qc = useQueryClient()
  const formRef = useRef<HTMLFormElement>(null)
  const [d, setD] = useState<SpecDraft>(initial)
  const [touched, setTouched] = useState(false)
  const errors = specDraftErrors(d)
  const firstError = Object.values(errors)[0]
  const set = (patch: Partial<SpecDraft>) => {
    setTouched(true)
    setD((prev) => ({ ...prev, ...patch }))
  }
  const setHw = (key: string, value: string) =>
    set({ hardware: { ...d.hardware, [key]: value } })

  const save = useMutation({
    mutationFn: () =>
      api<{ item: CustomSpec; report: StrippedReport }>(
        editingId
          ? `/api/panel/computer-specs/${encodeURIComponent(editingId)}`
          : '/api/panel/computer-specs',
        {
          method: editingId ? 'PUT' : 'POST',
          body: JSON.stringify(specPayload(d)),
        }
      ),
    onSuccess: async (res) => {
      const stripped = strippedSummary(res.report?.stripped_fields)
      toast.success(editingId ? '规格已更新' : '规格已保存', {
        description: stripped || undefined,
      })
      await invalidateSpecData(qc, customSpecsQueryOptions().queryKey)
      onDone()
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const show = (key: string) => (touched ? errors[key] : undefined)
  const preview = specPreviewRows(d)

  function handleSubmit(event: React.FormEvent<HTMLFormElement>) {
    event.preventDefault()
    setTouched(true)
    const firstKey = Object.keys(errors)[0]
    if (firstKey) {
      const id = errorFieldId(firstKey)
      if (id) formRef.current?.querySelector<HTMLElement>(`#${id}`)?.focus()
      return
    }
    save.mutate()
  }

  return (
    <div className='grid gap-x-8 gap-y-5 rounded-md border p-4 lg:grid-cols-[minmax(0,1fr)_18rem]'>
      <form
        ref={formRef}
        noValidate
        autoComplete='off'
        className='min-w-0 space-y-4'
        onSubmit={handleSubmit}
      >
        <div className='flex flex-wrap items-end gap-4'>
          <div className='min-w-48 flex-1 space-y-1.5'>
            <Label htmlFor='custom-spec-name'>名称</Label>
            <Input
              id='custom-spec-name'
              value={d.name}
              maxLength={64}
              onChange={(e) => set({ name: e.target.value })}
              {...errA11y('custom-spec-name-error', show('name'))}
            />
            <FieldError id='custom-spec-name-error' text={show('name')} />
          </div>
          <div className='space-y-1.5'>
            <span
              id='custom-spec-os-label'
              className='block text-sm leading-none font-medium'
            >
              系统
            </span>
            <Segmented
              label='自定义规格系统'
              value={d.os}
              onChange={(os) => set({ os, hardware: {} })}
              options={SPEC_OS_OPTIONS.map(([value, label]) => ({
                value,
                label,
              }))}
            />
          </div>
        </div>

        {d.os === 'macos' ? (
          <MacSpecImport
            currentName={d.name}
            onApply={(next) => {
              setTouched(true)
              setD(next)
            }}
          />
        ) : null}

        <fieldset className='space-y-2'>
          <legend className='text-xs font-medium text-muted-foreground'>
            {d.os === 'macos'
              ? 'Apple 真机硬件'
              : 'PC 真机硬件（SMBIOS / DMI）'}
          </legend>
          <div className='grid gap-3 sm:grid-cols-2 xl:grid-cols-3'>
            {fieldsFor(d.os).map((f) => {
              const id = `custom-spec-hw-${f.key}`
              const err = show(`hardware.${f.key}`)
              return (
                <SpecFieldRow
                  key={f.key}
                  id={id}
                  label={f.label}
                  required={f.required}
                  error={err}
                >
                  {f.options ? (
                    <Select
                      value={d.hardware[f.key] || NONE}
                      onValueChange={(v) => setHw(f.key, v === NONE ? '' : v)}
                    >
                      <SelectTrigger
                        id={id}
                        aria-label={f.label}
                        {...errA11y(`${id}-error`, err)}
                      >
                        <SelectValue />
                      </SelectTrigger>
                      <SelectContent>
                        {!f.required ? (
                          <SelectItem value={NONE}>不指定</SelectItem>
                        ) : null}
                        {f.options.map((o) => (
                          <SelectItem key={o} value={o}>
                            {o}
                          </SelectItem>
                        ))}
                      </SelectContent>
                    </Select>
                  ) : (
                    <Input
                      id={id}
                      inputMode={f.kind === 'int' ? 'numeric' : undefined}
                      placeholder={f.placeholder}
                      value={d.hardware[f.key] ?? ''}
                      onChange={(e) => setHw(f.key, e.target.value)}
                      {...errA11y(`${id}-error`, err)}
                      className={cn(f.kind === 'int' && 'tabular-nums')}
                    />
                  )}
                </SpecFieldRow>
              )
            })}
          </div>
        </fieldset>

        <fieldset className='space-y-2'>
          <legend className='text-xs font-medium text-muted-foreground'>
            网卡与预设
          </legend>
          <div className='grid gap-3 sm:grid-cols-2 xl:grid-cols-4'>
            <SpecFieldRow
              id='custom-spec-oui'
              label='MAC 前缀（可选）'
              errorId='custom-spec-oui-error'
              error={show('mac_oui')}
            >
              <Input
                id='custom-spec-oui'
                className='font-mono tabular-nums'
                placeholder={d.os === 'macos' ? '3c:22:fb' : '00:1b:21'}
                value={d.macOui}
                onChange={(e) => set({ macOui: e.target.value })}
                {...errA11y('custom-spec-oui-error', show('mac_oui'))}
              />
            </SpecFieldRow>
            <SpecFieldRow id='custom-spec-theme' label='主题'>
              <Select
                value={d.theme || NONE}
                onValueChange={(v) =>
                  set({ theme: v === NONE ? '' : (v as 'light' | 'dark') })
                }
              >
                <SelectTrigger id='custom-spec-theme' aria-label='主题'>
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value={NONE}>默认（dark）</SelectItem>
                  <SelectItem value='dark'>dark</SelectItem>
                  <SelectItem value='light'>light</SelectItem>
                </SelectContent>
              </Select>
            </SpecFieldRow>
            <SpecFieldRow
              id='custom-spec-locale'
              label='语言'
              errorId='custom-spec-locale-error'
              error={show('preset.locale')}
            >
              <Select
                value={d.locale || NONE}
                onValueChange={(v) => set({ locale: v === NONE ? '' : v })}
              >
                <SelectTrigger
                  id='custom-spec-locale'
                  aria-label='语言'
                  {...errA11y(
                    'custom-spec-locale-error',
                    show('preset.locale')
                  )}
                >
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value={NONE}>跟随槽位</SelectItem>
                  {VM_LOCALES.map(([id, label]) => (
                    <SelectItem key={id} value={id}>
                      {label} ({id.replace('.UTF-8', '')})
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </SpecFieldRow>
            <SpecFieldRow
              id='custom-spec-tz'
              label='时区'
              errorId='custom-spec-tz-error'
              error={show('preset.timezone')}
            >
              <Input
                id='custom-spec-tz'
                placeholder='跟随出口'
                value={d.timezone}
                onChange={(e) => set({ timezone: e.target.value })}
                {...errA11y('custom-spec-tz-error', show('preset.timezone'))}
              />
            </SpecFieldRow>
          </div>
        </fieldset>

        <div className='flex flex-wrap items-center gap-2'>
          <Button
            type='submit'
            size='sm'
            loading={save.isPending}
            disabled={save.isPending}
          >
            {save.isPending ? '保存中…' : editingId ? '更新规格' : '保存规格'}
          </Button>
          <Button type='button' size='sm' variant='ghost' onClick={onDone}>
            取消
          </Button>
          {touched && firstError ? (
            <span
              role='alert'
              className='text-xs text-[color:var(--status-bad)]'
            >
              {firstError}
            </span>
          ) : null}
        </div>
      </form>

      <aside className='space-y-2'>
        <h3 className='text-xs font-medium text-muted-foreground'>写入预览</h3>
        <p className='text-xs text-muted-foreground'>
          序列号、UUID、MAC 后三字节与主机名不在这里填，每槽由 kin-computer
          独立随机派生。
        </p>
        <dl className='space-y-1 font-mono text-[11px] leading-5'>
          {preview.map((r) => (
            <div
              key={`${r.file}:${r.key}`}
              className='grid grid-cols-[minmax(0,1fr)_minmax(0,1fr)] gap-x-2'
            >
              <dt
                className='truncate text-muted-foreground'
                title={`${r.file} · ${r.key}`}
              >
                {r.key}
              </dt>
              <dd
                className={cn(
                  'min-w-0 break-words',
                  r.derived && 'font-sans text-muted-foreground'
                )}
              >
                {r.value}
              </dd>
            </div>
          ))}
        </dl>
        <p className='text-[11px] text-muted-foreground'>
          文件：identity.json · slot-hardware-manifest.json ·
          10-slot-preset.json
        </p>
      </aside>
    </div>
  )
}

/** 全员共享的自定义规格：列表 + 新建 / 编辑 / 删除，所有成员都能改。 */
export function CustomSpecManager() {
  const qc = useQueryClient()
  const specs = useQuery(customSpecsQueryOptions())
  const [editing, setEditing] = useState<{
    id: string | null
    draft: SpecDraft
  } | null>(null)
  const [pendingDelete, setPendingDelete] = useState<CustomSpec | null>(null)
  const remove = useMutation({
    mutationFn: (id: string) =>
      api(`/api/panel/computer-specs/${encodeURIComponent(id)}`, {
        method: 'DELETE',
      }),
    onSuccess: async () => {
      toast.success('规格已删除；已用它创建的槽位不受影响')
      setPendingDelete(null)
      await invalidateSpecData(qc, customSpecsQueryOptions().queryKey)
    },
    onError: (error: Error) => toast.error(error.message),
  })
  const items = specs.data ?? []

  return (
    <div className='space-y-3'>
      {specs.error ? (
        <p className='text-xs text-[color:var(--status-bad)]'>
          {specs.error.message}
        </p>
      ) : null}
      {items.length ? (
        <ul className='divide-y rounded-md border'>
          {items.map((s) => (
            <li
              key={s.id}
              className='flex flex-wrap items-center gap-x-3 gap-y-1 px-3 py-2'
            >
              <span className='font-medium'>{s.name}</span>
              <span className='text-xs text-muted-foreground'>
                {osLabel(s.os)}
              </span>
              <span className='min-w-0 flex-1 truncate text-xs text-muted-foreground tabular-nums'>
                {specSummary(s)}
              </span>
              {s.updated_by ? (
                <span className='text-[11px] text-muted-foreground'>
                  {s.updated_by} 更新
                </span>
              ) : null}
              <span className='flex gap-1.5'>
                <Button
                  type='button'
                  size='sm'
                  variant='ghost'
                  onClick={() =>
                    setEditing({ id: s.id, draft: draftFromSpec(s) })
                  }
                >
                  <PencilIcon className='size-3.5' />
                  编辑
                </Button>
                <Button
                  type='button'
                  size='sm'
                  variant='destructive-outline'
                  onClick={() => setPendingDelete(s)}
                >
                  <Trash2Icon className='size-3.5' />
                  删除规格
                </Button>
              </span>
            </li>
          ))}
        </ul>
      ) : !specs.isLoading ? (
        <p className='text-sm text-muted-foreground'>
          还没有自定义规格。手动填写一台真机的公开规格，所有成员建槽时都可在「规格来源」里选它。
        </p>
      ) : null}

      {editing ? (
        <SpecEditor
          key={editing.id ?? 'new'}
          initial={editing.draft}
          editingId={editing.id}
          onDone={() => setEditing(null)}
        />
      ) : (
        <Button
          type='button'
          size='sm'
          variant='outline'
          onClick={() => setEditing({ id: null, draft: emptySpecDraft() })}
        >
          <PlusIcon className='size-3.5' />
          新建自定义规格
        </Button>
      )}

      <ConfirmDialog
        open={!!pendingDelete}
        onOpenChange={(open) => !open && setPendingDelete(null)}
        title='删除自定义规格'
        desc={`删除「${pendingDelete?.name ?? ''}」？这份规格全员共享，删除后所有成员都看不到它；已用它创建的槽位保留自己的固定副本，不受影响。`}
        destructive
        confirmText='删除规格'
        isLoading={remove.isPending}
        handleConfirm={() => pendingDelete && remove.mutate(pendingDelete.id)}
      />
    </div>
  )
}
