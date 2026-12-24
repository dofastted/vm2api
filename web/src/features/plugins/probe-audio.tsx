import { useRef, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import type { PluginDetail, ProbeAudioKind } from '@/types/panel-plugins'
import { Play, Save, Trash2, Upload } from 'lucide-react'
import { toast } from 'sonner'
import { cn } from '@/lib/utils'
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from '@/components/ui/alert-dialog'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { RadioGroup, RadioGroupItem } from '@/components/ui/radio-group'
import { Textarea } from '@/components/ui/textarea'
import {
  deletePluginAudio,
  pluginAudioQueryOptions,
  updatePlugin,
  uploadPluginAudio,
} from './queries'

const MAX_BYTES = 4_000_000

function readBase64(file: File): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader()
    reader.onload = () => resolve(String(reader.result).split(',')[1] ?? '')
    reader.onerror = () => reject(new Error('读取文件失败'))
    reader.readAsDataURL(file)
  })
}

/** Fetches the clip only once someone asks to hear it. */
function Listen({
  pluginId,
  kind,
  version,
  label,
}: {
  pluginId: string
  kind: ProbeAudioKind
  version: string
  label: string
}) {
  const [wanted, setWanted] = useState(false)
  const clip = useQuery({
    ...pluginAudioQueryOptions(pluginId, kind, version),
    enabled: wanted,
  })

  if (clip.data) {
    return (
      <audio
        controls
        autoPlay
        src={clip.data.data_url}
        aria-label={label}
        className='h-10 w-full max-w-xs'
      />
    )
  }
  return (
    <Button
      size='sm'
      variant='outline'
      className='h-11 xl:h-8'
      aria-label={clip.isError ? undefined : label}
      loading={wanted && clip.isFetching}
      onClick={() => {
        setWanted(true)
        if (clip.isError) void clip.refetch()
      }}
    >
      <Play className='size-3.5' />
      {clip.isError ? '加载失败，重试' : '试听'}
    </Button>
  )
}

export function ProbeAudioPanel({ plugin }: { plugin: PluginDetail }) {
  const qc = useQueryClient()
  const saved = plugin.config.probe_audio ?? 'digits'
  const custom = plugin.custom_audio ?? null
  const [picked, setPicked] = useState<ProbeAudioKind | null>(null)
  const [answerDraft, setAnswerDraft] = useState<string | null>(null)
  const [promptDraft, setPromptDraft] = useState<string | null>(null)
  const [file, setFile] = useState<File | null>(null)
  const [confirmDelete, setConfirmDelete] = useState(false)
  const fileInput = useRef<HTMLInputElement>(null)

  const selected = picked ?? saved
  const answer = answerDraft ?? custom?.answer ?? ''
  const prompt = promptDraft ?? custom?.prompt ?? ''

  const apply = (updated: PluginDetail) => {
    qc.setQueryData(['panel', 'plugins', plugin.id, 50], updated)
    void qc.invalidateQueries({ queryKey: ['panel', 'plugins'] })
  }
  const clearForm = () => {
    setAnswerDraft(null)
    setPromptDraft(null)
    setFile(null)
    if (fileInput.current) fileInput.current.value = ''
  }

  const selectMutation = useMutation({
    mutationFn: (probe_audio: ProbeAudioKind) =>
      updatePlugin(plugin.id, { config: { probe_audio } }),
    onSuccess: (updated) => {
      apply(updated)
      setPicked(null)
      toast.success('检测音频已保存')
    },
    onError: (err: Error) => toast.error(err.message || '保存失败'),
  })

  const uploadMutation = useMutation({
    mutationFn: async () =>
      uploadPluginAudio(plugin.id, {
        answer: answer.trim(),
        prompt: prompt.trim(),
        ...(file
          ? { data: await readBase64(file), filename: file.name }
          : undefined),
      }),
    onSuccess: (updated) => {
      apply(updated)
      clearForm()
      toast.success('自定义音频已保存')
    },
    onError: (err: Error) => toast.error(err.message || '上传失败'),
  })

  const deleteMutation = useMutation({
    mutationFn: () => deletePluginAudio(plugin.id),
    onSuccess: (updated) => {
      apply(updated)
      clearForm()
      setPicked(null)
      toast.success(
        saved === 'custom' ? '已删除，检测改回「数字」' : '已删除自定义音频'
      )
    },
    onError: (err: Error) => toast.error(err.message || '删除失败'),
  })

  const submitUpload = () => {
    if (!custom && !file) return toast.error('请选择 WAV 文件')
    if (file && file.size > MAX_BYTES) {
      return toast.error('音频文件不能超过 4 MB')
    }
    if (!answer.trim()) return toast.error('请填写正确答案')
    uploadMutation.mutate()
  }

  const options: Array<{
    value: ProbeAudioKind
    title: string
    detail: string
  }> = [
    {
      value: 'minimal',
      title: '最简',
      detail:
        '约 0.1 秒静音，最省额度。按输入 token 判断，只在 gpt-6.3-astra 上能判定。',
    },
    {
      value: 'digits',
      title: '数字',
      detail: '约 2 秒语音「742」，听对才算通过。',
    },
    {
      value: 'custom',
      title: '自定义',
      detail: custom
        ? `${custom.filename || '已上传'} · ${(custom.duration_ms / 1000).toFixed(1)} 秒`
        : '上传音频并填写正确答案后可选。',
    },
  ]

  return (
    <Card>
      <CardHeader>
        <CardTitle className='text-sm'>检测音频</CardTitle>
        <CardDescription>
          保存后，定时、批量、单账号和恢复检测都用它。
        </CardDescription>
      </CardHeader>
      <CardContent className='space-y-5'>
        <RadioGroup
          aria-label='检测音频'
          value={selected}
          onValueChange={(v) => setPicked(v as ProbeAudioKind)}
          className='grid gap-3 lg:grid-cols-3'
        >
          {options.map((o) => {
            const unavailable = o.value === 'custom' && !custom
            const id = `probe-audio-${o.value}`
            return (
              <div
                key={o.value}
                data-audio={o.value}
                className={cn(
                  'flex min-w-0 flex-col gap-2 rounded-lg border p-3',
                  selected === o.value &&
                    'border-select-border bg-select-surface'
                )}
              >
                <div className='flex min-h-11 items-center gap-2 xl:min-h-0'>
                  <RadioGroupItem
                    id={id}
                    value={o.value}
                    disabled={unavailable}
                  />
                  <Label
                    htmlFor={id}
                    className='flex-1 cursor-pointer self-stretch'
                  >
                    {o.title}
                  </Label>
                  {saved === o.value ? <Badge>使用中</Badge> : null}
                </div>
                <p className='text-xs [overflow-wrap:anywhere] text-muted-foreground'>
                  {o.detail}
                </p>
                <div className='mt-auto flex min-h-10 items-center'>
                  {o.value === 'minimal' ? (
                    <span className='text-xs text-muted-foreground'>
                      静音，无需试听
                    </span>
                  ) : unavailable ? null : (
                    <Listen
                      key={o.value === 'custom' ? custom?.updated_at : o.value}
                      pluginId={plugin.id}
                      kind={o.value}
                      version={
                        o.value === 'custom' ? (custom?.updated_at ?? '') : ''
                      }
                      label={`试听${o.title}音频`}
                    />
                  )}
                </div>
              </div>
            )
          })}
        </RadioGroup>

        <Button
          size='sm'
          className='h-11 xl:h-8'
          disabled={selected === saved}
          loading={selectMutation.isPending}
          onClick={() => selectMutation.mutate(selected)}
        >
          <Save className='size-3.5' />
          保存选择
        </Button>

        <fieldset className='space-y-3 border-t pt-4'>
          <legend className='text-sm font-medium'>自定义音频</legend>
          <div className='grid gap-3 sm:grid-cols-2'>
            <div className='space-y-1.5'>
              <Label htmlFor='probe-audio-file'>
                {custom ? '替换文件' : '音频文件'}
              </Label>
              <Input
                ref={fileInput}
                id='probe-audio-file'
                type='file'
                accept='.wav,audio/wav'
                className='h-11 xl:h-9'
                onChange={(e) => setFile(e.target.files?.[0] ?? null)}
              />
              <p className='text-[11px] text-muted-foreground'>
                16-bit PCM WAV，0.5–20 秒，不超过 4 MB
              </p>
            </div>
            <div className='space-y-1.5'>
              <Label htmlFor='probe-audio-answer'>正确答案</Label>
              <Input
                id='probe-audio-answer'
                className='h-11 xl:h-9'
                maxLength={500}
                value={answer}
                onChange={(e) => setAnswerDraft(e.target.value)}
              />
              <p className='text-[11px] text-muted-foreground'>
                音频里说的内容；比对时忽略标点、空格和大小写
              </p>
            </div>
            <div className='space-y-1.5 sm:col-span-2'>
              <Label htmlFor='probe-audio-prompt'>提示词（选填）</Label>
              <Textarea
                id='probe-audio-prompt'
                maxLength={1000}
                placeholder='留空使用听写提示词'
                value={prompt}
                onChange={(e) => setPromptDraft(e.target.value)}
              />
            </div>
          </div>
          <div className='flex flex-wrap gap-2'>
            <Button
              size='sm'
              variant='outline'
              className='h-11 xl:h-8'
              loading={uploadMutation.isPending}
              disabled={!file && answerDraft === null && promptDraft === null}
              onClick={submitUpload}
            >
              <Upload className='size-3.5' />
              {file || !custom ? '上传' : '保存修改'}
            </Button>
            {custom ? (
              <Button
                size='sm'
                variant='outline'
                className='h-11 xl:h-8'
                loading={deleteMutation.isPending}
                onClick={() => setConfirmDelete(true)}
              >
                <Trash2 className='size-3.5' />
                删除
              </Button>
            ) : null}
          </div>
        </fieldset>
      </CardContent>

      <AlertDialog open={confirmDelete} onOpenChange={setConfirmDelete}>
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>删除自定义音频？</AlertDialogTitle>
            <AlertDialogDescription>
              {saved === 'custom'
                ? '它正在使用中。删除后检测改回「数字」。'
                : '删除后需要重新上传才能使用。'}
            </AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel>取消</AlertDialogCancel>
            <AlertDialogAction onClick={() => deleteMutation.mutate()}>
              删除
            </AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </Card>
  )
}
