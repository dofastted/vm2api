import { useEffect, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import type { DistillRules } from '@/types/panel-routing'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Switch } from '@/components/ui/switch'
import { Textarea } from '@/components/ui/textarea'
import { SaveBar } from '@/features/settings/save-bar'
import {
  Fold,
  FoldStack,
  Group,
  linesOf,
  LoadError,
  LoadingPulse,
  NumericDraftInput,
  ToggleItem,
  ToggleList,
} from './blocks'
import { distillQueryOptions } from './queries'

function fingerprintsOf(text: string) {
  return text
    .split(/\n---\n/)
    .map((s) => s.trim())
    .filter(Boolean)
}

export function DistillSettings({
  onDirtyChange,
}: {
  onDirtyChange: (dirty: boolean) => void
}) {
  const qc = useQueryClient()
  const q = useQuery(distillQueryOptions())
  const [draft, setDraft] = useState<DistillRules | null>(null)
  const [hardText, setHardText] = useState('')
  const [needlesText, setNeedlesText] = useState('')
  const [patternsText, setPatternsText] = useState('')
  const [fpText, setFpText] = useState('')

  const load = (data: DistillRules) => {
    setDraft({
      ...data,
      hard_needles: data.hard_needles || [],
      skip_zero: data.skip_zero !== false,
      structure: {
        ...data.structure,
        contest_pattern: data.structure?.contest_pattern || '',
      },
    })
    setHardText((data.hard_needles || []).join('\n'))
    setNeedlesText(data.needles.join('\n'))
    setPatternsText((data.patterns || []).join('\n'))
    setFpText(data.fingerprints.join('\n---\n'))
  }
  useEffect(() => {
    if (q.data) load(q.data)
  }, [q.data])

  const dirty =
    !!draft &&
    JSON.stringify({
      ...draft,
      hard_needles: linesOf(hardText),
      needles: linesOf(needlesText),
      patterns: linesOf(patternsText),
      fingerprints: fingerprintsOf(fpText),
    }) !== JSON.stringify({ ...q.data, skip_zero: q.data?.skip_zero !== false })
  useEffect(() => onDirtyChange(dirty), [dirty, onDirtyChange])

  const save = useMutation({
    mutationFn: () =>
      api<DistillRules>('/api/panel/distill', {
        method: 'PUT',
        body: JSON.stringify({
          ...draft,
          hard_needles: linesOf(hardText),
          needles: linesOf(needlesText),
          patterns: linesOf(patternsText),
          fingerprints: fingerprintsOf(fpText),
        }),
      }),
    onSuccess: (data) => {
      toast.success('已保存蒸馏关')
      qc.setQueryData(distillQueryOptions().queryKey, data)
    },
    onError: (error: Error) => toast.error(error.message),
  })

  if (q.error) return <LoadError error={q.error} />
  if (!draft) return <LoadingPulse />

  const patch = (next: Partial<DistillRules>) => setDraft({ ...draft, ...next })
  const patchError = (next: Partial<DistillRules['error']>) =>
    patch({ error: { ...draft.error, ...next } })
  const patchStructure = (next: Partial<DistillRules['structure']>) =>
    patch({ structure: { ...draft.structure, ...next } })

  const hardCount = linesOf(hardText).length
  const needleCount = linesOf(needlesText).length
  const patternCount = linesOf(patternsText).length
  const fpCount = fingerprintsOf(fpText).length

  return (
    <div className='space-y-8 p-4'>
      <Group title='何时拦截' hint='OpenAI 平台模型不过这一关。'>
        <ToggleList>
          {(
            [
              [
                '拦截蒸馏请求',
                '关掉后内置蒸馏正则也停',
                draft.enabled,
                (v: boolean) => patch({ enabled: v }),
              ],
              [
                '官方客户端放行',
                '收割包装和正则仍拦',
                draft.skip_official,
                (v: boolean) => patch({ skip_official: v }),
              ],
              [
                '0注入放行',
                '拒答缓存仍生效',
                draft.skip_zero !== false,
                (v: boolean) => patch({ skip_zero: v }),
              ],
              [
                '无工具才看结构',
                '带 tools 不当收割',
                draft.structure.require_no_tools,
                (v: boolean) => patchStructure({ require_no_tools: v }),
              ],
              [
                '单轮才看结构',
                '多轮对话不当收割',
                draft.structure.require_single_turn,
                (v: boolean) => patchStructure({ require_single_turn: v }),
              ],
            ] as const
          ).map(([label, desc, checked, onChange]) => (
            <ToggleItem key={label} label={label} desc={desc}>
              <Switch checked={checked} onCheckedChange={onChange} />
            </ToggleItem>
          ))}
          <ToggleItem label='结构特征 max_tokens 下限' desc='低于它不看结构'>
            <NumericDraftInput
              aria-label='结构特征 max_tokens 下限'
              className='w-24 text-right tabular-nums'
              min={1}
              integer='floor'
              requireMinOnChange
              value={draft.structure.min_max_tokens}
              onCommit={(v) => patchStructure({ min_max_tokens: v })}
            />
          </ToggleItem>
          <ToggleItem label='赛题结构正则' desc='空着就不看结构赛题'>
            <Input
              aria-label='赛题结构正则'
              className='w-full font-mono text-xs sm:w-72'
              value={draft.structure.contest_pattern}
              onChange={(e) =>
                patchStructure({ contest_pattern: e.target.value })
              }
            />
          </ToggleItem>
        </ToggleList>
      </Group>

      <Group
        title='规则'
        hint='不要写单独的 distill，会误伤化学题；也不要写「请分步解答」。'
      >
        <FoldStack>
          {[
            [
              '收割包装',
              hardCount ? `${hardCount} 条` : '还没有',
              '一行一条。官方客户端和 0注入也拦。删掉即停，不会补回。',
              hardText,
              setHardText,
            ],
            [
              '拦截模板',
              needleCount ? `${needleCount} 条` : '还没有',
              '一行一条。',
              needlesText,
              setNeedlesText,
            ],
            [
              '附加正则',
              patternCount ? `${patternCount} 条` : '还没有',
              '一行一条。官方客户端和 0注入也拦。内置蒸馏正则在「硬正则」关的 distill 类别里。',
              patternsText,
              setPatternsText,
            ],
            [
              '题目指纹',
              fpCount ? `${fpCount} 题` : '还没有',
              '每题用 --- 分隔。题面包含这段就拦。',
              fpText,
              setFpText,
            ],
          ].map(([title, meta, hintText, value, onChange]) => (
            <Fold
              key={title as string}
              flush
              title={title as string}
              meta={meta as string}
            >
              <p className='mb-2 text-xs text-muted-foreground'>
                {hintText as string}
              </p>
              <Textarea
                aria-label={title as string}
                className='min-h-36 font-mono text-xs'
                value={value as string}
                onChange={(e) =>
                  (onChange as (s: string) => void)(e.target.value)
                }
              />
            </Fold>
          ))}
        </FoldStack>
      </Group>

      <Group
        title='返回给客户端'
        hint='默认返回 400（可按需调整状态码与错误体），命中后不转发上游。'
      >
        <div className='grid gap-3 sm:grid-cols-[8rem_minmax(0,1fr)_minmax(0,1fr)]'>
          <div className='space-y-1.5'>
            <Label htmlFor='distill-status'>HTTP 状态</Label>
            <NumericDraftInput
              id='distill-status'
              min={400}
              max={599}
              integer='floor'
              value={draft.error.status}
              onCommit={(v) => patchError({ status: v })}
            />
          </div>
          <div className='space-y-1.5'>
            <Label htmlFor='distill-code'>错误 code</Label>
            <Input
              id='distill-code'
              className='font-mono'
              value={draft.error.code}
              onChange={(e) => patchError({ code: e.target.value })}
            />
          </div>
          <div className='space-y-1.5'>
            <Label htmlFor='distill-type'>错误 type</Label>
            <Input
              id='distill-type'
              className='font-mono'
              value={draft.error.type}
              onChange={(e) => patchError({ type: e.target.value })}
            />
          </div>
          <div className='space-y-1.5 sm:col-span-3'>
            <Label htmlFor='distill-message'>返回文案</Label>
            <Input
              id='distill-message'
              value={draft.error.message}
              onChange={(e) => patchError({ message: e.target.value })}
            />
          </div>
        </div>
      </Group>

      {dirty ? (
        <SaveBar
          saving={save.isPending}
          onSave={() => save.mutate()}
          onDiscard={() => q.data && load(q.data)}
        />
      ) : null}
    </div>
  )
}
