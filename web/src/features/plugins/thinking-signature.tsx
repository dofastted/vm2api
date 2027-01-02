import { useMutation, useQueryClient } from '@tanstack/react-query'
import type { ThinkingSignaturePlugin } from '@/types/panel-plugins'
import {
  AlertTriangle,
  Brain,
  CheckCircle2,
  KeyRound,
  Lock,
  RefreshCw,
  ShieldCheck,
  ShieldOff,
  Trash2,
} from 'lucide-react'
import { toast } from 'sonner'
import { fmtAgo } from '@/lib/format'
import { cn } from '@/lib/utils'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'
import { Label } from '@/components/ui/label'
import { Switch } from '@/components/ui/switch'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@/components/ui/table'
import {
  pluginDetailQueryOptions,
  pluginsListQueryOptions,
  runThinkingSignatureSelfTest,
  updateThinkingSignaturePlugin,
  type ThinkingSignatureUpdatePayload,
} from './queries'

function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return '0 B'
  if (bytes < 1024) return `${bytes} B`
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`
  return `${(bytes / (1024 * 1024)).toFixed(2)} MB`
}

function formatDurationNs(ns: number | null): string {
  if (ns == null || ns <= 0) return '—'
  if (ns < 1000) return `${ns} ns`
  if (ns < 1_000_000) return `${(ns / 1000).toFixed(1)} µs`
  return `${(ns / 1_000_000).toFixed(2)} ms`
}

function fmtEpochMs(ms: number | null): string {
  if (ms == null || ms <= 0) return '今日暂无'
  return fmtAgo(new Date(ms).toISOString())
}

function formatPct(num: number, den: number): string {
  if (den <= 0) return '—'
  return `${((num / den) * 100).toFixed(1)}%`
}

function statusBadge(status: ThinkingSignaturePlugin['stats']['status']) {
  switch (status) {
    case 'active':
      return (
        <Badge className='gap-1 bg-emerald-600 text-white hover:bg-emerald-600'>
          <ShieldCheck className='size-3.5' />
          已开启 · 实时加密保护中
        </Badge>
      )
    case 'key_missing':
      return (
        <Badge variant='destructive' className='gap-1'>
          <AlertTriangle className='size-3.5' />
          密钥缺失 · 已安全降级直通
        </Badge>
      )
    case 'load_error':
      return (
        <Badge variant='destructive' className='gap-1'>
          <AlertTriangle className='size-3.5' />
          配置加载异常 · 已安全降级直通
        </Badge>
      )
    default:
      return (
        <Badge variant='secondary' className='gap-1'>
          <ShieldOff className='size-3.5' />
          未开启 · 保持现状直通
        </Badge>
      )
  }
}

export function ThinkingSignaturePanel({
  plugin,
}: {
  plugin: ThinkingSignaturePlugin
}) {
  const qc = useQueryClient()
  const { stats, config } = plugin
  const { today, routing_compat: compat, last_self_test: selfTest } = stats
  const inboundTotalSigs =
    today.inbound_encrypted_signatures + today.inbound_plaintext_signatures

  const invalidate = async () => {
    await Promise.all([
      qc.invalidateQueries({ queryKey: pluginsListQueryOptions().queryKey }),
      qc.invalidateQueries({
        queryKey: pluginDetailQueryOptions(plugin.id).queryKey,
      }),
    ])
  }

  const updateMut = useMutation({
    mutationFn: (payload: ThinkingSignatureUpdatePayload) =>
      updateThinkingSignaturePlugin(payload),
    onSuccess: async (next, vars) => {
      qc.setQueryData(pluginDetailQueryOptions(plugin.id).queryKey, next)
      await invalidate()
      if (vars.action === 'generate_key') {
        toast.success('已生成本地 VPS 主密钥')
      } else if (vars.action === 'rotate_key') {
        toast.success('已完成密钥平滑轮换，旧密钥保留用于历史多轮解密')
      } else if (vars.action === 'prune_retired_keys') {
        toast.success('已清理所有历史兼容旧密钥')
      } else if (vars.enabled !== undefined) {
        toast.success(
          vars.enabled
            ? '已开启 Anthropic 思考签名加密保护'
            : '已关闭思考签名加密，恢复保持现状'
        )
      } else {
        toast.success('入站策略已更新')
      }
    },
    onError: (err: unknown) => {
      toast.error(err instanceof Error ? err.message : '操作失败')
    },
  })

  const selfTestMut = useMutation({
    mutationFn: () => runThinkingSignatureSelfTest(),
    onSuccess: async (res) => {
      await invalidate()
      if (res.report.ok) {
        toast.success(
          `无损往返自检通过（加密 ${res.report.encrypt_us} µs / 解密 ${res.report.decrypt_us} µs）`
        )
      } else {
        toast.error('自检未通过')
      }
    },
    onError: (err: unknown) => {
      toast.error(err instanceof Error ? err.message : '无损往返自检失败')
    },
  })

  const busy = updateMut.isPending || selfTestMut.isPending
  const hasKey = stats.active_key !== null

  return (
    <div className='space-y-4'>
      {/* 顶部状态与总开关 */}
      <Card>
        <CardHeader className='flex flex-col gap-3 sm:flex-row sm:items-start sm:justify-between'>
          <div className='space-y-1.5'>
            <div className='flex flex-wrap items-center gap-2'>
              <Lock className='size-5 text-primary' />
              <CardTitle className='text-lg'>{plugin.name}</CardTitle>
              {statusBadge(stats.status)}
            </div>
            <CardDescription className='max-w-3xl text-sm leading-relaxed'>
              开启后，所有 Anthropic 协议回传的{' '}
              <code className='rounded bg-muted px-1 py-0.5 text-xs'>
                thinking.signature
              </code>{' '}
              均通过本机 VPS 独占密钥进行{' '}
              <code className='rounded bg-muted px-1 py-0.5 text-xs'>
                {stats.algorithm}
              </code>{' '}
              高效率无损加密（信封前缀{' '}
              <code className='rounded bg-muted px-1 py-0.5 text-xs'>
                {stats.envelope_version}.
              </code>
              ），请求入站自动解密还原明文，避免思考签名被外部抓包提取解密或跨机复用。未开启时完全保持现状。
            </CardDescription>
          </div>
          <div className='flex shrink-0 items-center gap-3'>
            <Button
              size='sm'
              variant='outline'
              disabled={busy}
              onClick={() => void invalidate()}
            >
              <RefreshCw className='size-3.5' />
              刷新
            </Button>
            <div className='flex items-center gap-2 rounded-md border px-3 py-1.5'>
              <Label
                htmlFor='thinking-signature-enabled'
                className='text-sm font-medium'
              >
                加密开关
              </Label>
              <Switch
                id='thinking-signature-enabled'
                checked={plugin.enabled}
                disabled={busy}
                onCheckedChange={(checked) =>
                  updateMut.mutate({ enabled: checked })
                }
              />
            </div>
          </div>
        </CardHeader>

        <CardContent className='space-y-3 pt-0'>
          {stats.status === 'key_missing' ? (
            <div className='flex flex-col gap-2 rounded-md border border-destructive/40 bg-destructive/10 p-3 text-sm sm:flex-row sm:items-center sm:justify-between'>
              <div className='flex items-start gap-2 text-destructive'>
                <AlertTriangle className='mt-0.5 size-4 shrink-0' />
                <span>
                  数据库记录的主密钥（
                  <code className='font-mono'>
                    {config.active_key_id ?? '未知'}
                  </code>
                  ）在当前 VPS
                  本地磁盘缺失或不一致（常见于跨机恢复备份）。为避免请求异常，网关已自动降级为不加密直通。
                </span>
              </div>
              <Button
                size='sm'
                variant='destructive'
                disabled={busy}
                onClick={() => updateMut.mutate({ action: 'generate_key' })}
              >
                <KeyRound className='size-3.5' />
                重新生成本地密钥
              </Button>
            </div>
          ) : null}

          {stats.status === 'load_error' ? (
            <div className='flex flex-col gap-2 rounded-md border border-destructive/40 bg-destructive/10 p-3 text-sm sm:flex-row sm:items-center sm:justify-between'>
              <div className='flex items-start gap-2 text-destructive'>
                <AlertTriangle className='mt-0.5 size-4 shrink-0' />
                <span>
                  启动或主备切换时读取数据库配置/本地密钥文件失败或超时。为避免误用旧密钥，网关已安全降级为明文直通，并每
                  30 秒自动重试加载。
                </span>
              </div>
              <Button
                size='sm'
                variant='outline'
                disabled={busy}
                onClick={() => void invalidate()}
              >
                <RefreshCw className='size-3.5' />
                刷新状态
              </Button>
            </div>
          ) : null}

          <div className='flex flex-wrap items-center gap-x-4 gap-y-1.5 rounded-md border bg-muted/40 px-3 py-2 text-xs text-muted-foreground'>
            <span className='font-medium text-foreground'>
              Anthropic 会话策略联动：
            </span>
            <span>
              保留历史思考签名：
              <strong
                className={
                  compat.preserve_thinking_signatures
                    ? 'text-emerald-600 dark:text-emerald-400'
                    : 'text-foreground'
                }
              >
                {compat.preserve_thinking_signatures
                  ? '已开启'
                  : '关闭（剥离）'}
              </strong>
            </span>
            <span>
              切槽保留：
              <strong>
                {compat.preserve_thinking_signatures_on_switch
                  ? '已开启'
                  : '关闭'}
              </strong>
            </span>
            <span>
              指纹池替换：
              <strong>
                {compat.thinking_signature_pool_enabled ? '已开启' : '关闭'}
              </strong>
            </span>
            <span className='basis-full text-[11px] sm:basis-auto'>
              出站防抓包加密独立生效；入站解密还原后仍严格遵循上述会话策略。
            </span>
          </div>
        </CardContent>
      </Card>

      {/* 今日实时数据看板 */}
      <div className='space-y-2'>
        <div className='flex flex-wrap items-center justify-between gap-2'>
          <h3 className='text-sm font-semibold'>
            今日统计 · {today.date}（{today.timezone}）
          </h3>
          <span className='text-xs text-muted-foreground'>
            每 15 秒自动刷新并持久化至数据库，跨午夜自动归零
          </span>
        </div>
        <div className='grid gap-3 md:grid-cols-2 xl:grid-cols-4'>
          {/* 卡片 1：今日思考 */}
          <Card>
            <CardHeader className='pb-2'>
              <CardDescription className='flex items-center gap-1.5'>
                <Brain className='size-4 text-sky-600 dark:text-sky-400' />
                今日思考（Thinking）
              </CardDescription>
              <CardTitle className='text-2xl tabular-nums'>
                {today.outbound_thinking_blocks.toLocaleString()}
                <span className='ml-1.5 text-xs font-normal text-muted-foreground'>
                  出站思考块
                </span>
              </CardTitle>
            </CardHeader>
            <CardContent className='space-y-1 text-xs text-muted-foreground'>
              <div className='flex justify-between'>
                <span>出站含思考响应数</span>
                <span className='font-medium text-foreground tabular-nums'>
                  {today.outbound_thinking_responses.toLocaleString()}
                </span>
              </div>
              <div className='flex justify-between'>
                <span>入站带思考请求 / 块</span>
                <span className='font-medium text-foreground tabular-nums'>
                  {today.inbound_thinking_requests.toLocaleString()} /{' '}
                  {today.inbound_thinking_blocks.toLocaleString()}
                </span>
              </div>
              <div className='flex justify-between'>
                <span>redacted_thinking 透传块</span>
                <span className='font-medium text-foreground tabular-nums'>
                  {today.outbound_redacted_thinking_blocks.toLocaleString()}
                </span>
              </div>
            </CardContent>
          </Card>

          {/* 卡片 2：今日签名 */}
          <Card>
            <CardHeader className='pb-2'>
              <CardDescription className='flex items-center gap-1.5'>
                <KeyRound className='size-4 text-indigo-600 dark:text-indigo-400' />
                今日签名（Signature）
              </CardDescription>
              <CardTitle className='text-2xl tabular-nums'>
                {today.outbound_signatures.toLocaleString()}
                <span className='ml-1.5 text-xs font-normal text-muted-foreground'>
                  出站签名总数
                </span>
              </CardTitle>
            </CardHeader>
            <CardContent className='space-y-1 text-xs text-muted-foreground'>
              <div className='flex justify-between'>
                <span>入站携带签名总数</span>
                <span className='font-medium text-foreground tabular-nums'>
                  {inboundTotalSigs.toLocaleString()}
                </span>
              </div>
              <div className='flex justify-between'>
                <span>入站加密信封（{stats.envelope_version}）</span>
                <span className='font-medium text-emerald-600 tabular-nums dark:text-emerald-400'>
                  {today.inbound_encrypted_signatures.toLocaleString()}（
                  {formatPct(
                    today.inbound_encrypted_signatures,
                    inboundTotalSigs
                  )}
                  ）
                </span>
              </div>
              <div className='flex justify-between'>
                <span>入站未加密明文签名</span>
                <span className='font-medium text-foreground tabular-nums'>
                  {today.inbound_plaintext_signatures.toLocaleString()}
                </span>
              </div>
            </CardContent>
          </Card>

          {/* 卡片 3：今日加密与解密 */}
          <Card>
            <CardHeader className='pb-2'>
              <CardDescription className='flex items-center gap-1.5'>
                <ShieldCheck className='size-4 text-emerald-600 dark:text-emerald-400' />
                今日加密与解密（Cipher）
              </CardDescription>
              <CardTitle className='text-2xl tabular-nums'>
                {today.encrypted_count.toLocaleString()}
                <span className='ml-1.5 text-xs font-normal text-muted-foreground'>
                  次出站加密
                </span>
              </CardTitle>
            </CardHeader>
            <CardContent className='space-y-1 text-xs text-muted-foreground'>
              <div className='flex justify-between'>
                <span>流式 / 非流式加密</span>
                <span className='font-medium text-foreground tabular-nums'>
                  {today.encrypted_stream_count.toLocaleString()} /{' '}
                  {today.encrypted_non_stream_count.toLocaleString()}
                </span>
              </div>
              <div className='flex justify-between'>
                <span>无损解密（主密钥 / 旧密钥）</span>
                <span className='font-medium text-foreground tabular-nums'>
                  {today.decrypted_count.toLocaleString()}（
                  {today.decrypted_active_key_count.toLocaleString()} /{' '}
                  {today.decrypted_retired_key_count.toLocaleString()}）
                </span>
              </div>
              <div className='flex justify-between'>
                <span>异常/篡改密文拦截</span>
                <span
                  className={cn(
                    'font-medium tabular-nums',
                    today.decrypt_failed_count > 0
                      ? 'text-amber-600 dark:text-amber-400'
                      : 'text-foreground'
                  )}
                >
                  {today.decrypt_failed_count.toLocaleString()}
                </span>
              </div>
              <div className='flex justify-between'>
                <span>明文放行 / 剥离</span>
                <span className='font-medium text-foreground tabular-nums'>
                  {today.plaintext_passthrough_count.toLocaleString()} /{' '}
                  {today.plaintext_stripped_count.toLocaleString()}
                </span>
              </div>
            </CardContent>
          </Card>

          {/* 卡片 4：载荷与运行性能 */}
          <Card>
            <CardHeader className='pb-2'>
              <CardDescription className='flex items-center gap-1.5'>
                <Lock className='size-4 text-muted-foreground' />
                加密载荷与运行状态
              </CardDescription>
              <CardTitle className='text-2xl tabular-nums'>
                {formatDurationNs(today.last_op_duration_ns)}
                <span className='ml-1.5 text-xs font-normal text-muted-foreground'>
                  最近耗时
                </span>
              </CardTitle>
            </CardHeader>
            <CardContent className='space-y-1 text-xs text-muted-foreground'>
              <div className='flex justify-between'>
                <span>受保护原始 → 加密信封</span>
                <span className='font-medium text-foreground tabular-nums'>
                  {formatBytes(today.plain_signature_bytes)} →{' '}
                  {formatBytes(today.encrypted_signature_bytes)}
                </span>
              </div>
              <div className='flex justify-between'>
                <span>最近加密 / 解密时间</span>
                <span className='font-medium text-foreground'>
                  {fmtEpochMs(today.last_encrypt_at_ms)} /{' '}
                  {fmtEpochMs(today.last_decrypt_at_ms)}
                </span>
              </div>
              <div className='flex justify-between'>
                <span>算法与 Nonce 机制</span>
                <span className='font-mono text-[11px] text-foreground'>
                  {stats.algorithm} · {stats.envelope_version}
                </span>
              </div>
            </CardContent>
          </Card>
        </div>
      </div>

      {/* 本地 VPS 密钥环与无损往返自检 */}
      <Card>
        <CardHeader className='flex flex-col gap-3 sm:flex-row sm:items-start sm:justify-between'>
          <div className='space-y-1'>
            <CardTitle className='text-base'>本地 VPS 密钥环</CardTitle>
            <CardDescription>
              存储位置：
              <code className='rounded bg-muted px-1 py-0.5 text-xs'>
                {stats.key_storage}
              </code>
              。密钥仅留本地 VPS
              使用，不写入数据库、不进入备份包、不提供明文导出。
            </CardDescription>
          </div>
          <div className='flex flex-wrap gap-2'>
            <Button
              size='sm'
              variant='outline'
              disabled={busy || !hasKey}
              onClick={() => selfTestMut.mutate()}
            >
              <CheckCircle2 className='size-3.5' />
              无损往返自检
            </Button>
            <Button
              size='sm'
              disabled={busy}
              onClick={() =>
                updateMut.mutate({
                  action: hasKey ? 'rotate_key' : 'generate_key',
                })
              }
            >
              <KeyRound className='size-3.5' />
              {hasKey ? '平滑轮换密钥' : '生成本地密钥'}
            </Button>
            {stats.retired_keys.length > 0 ? (
              <Button
                size='sm'
                variant='outline'
                disabled={busy}
                onClick={() =>
                  updateMut.mutate({ action: 'prune_retired_keys' })
                }
              >
                <Trash2 className='size-3.5' />
                清理历史旧密钥（{stats.retired_keys.length}）
              </Button>
            ) : null}
          </div>
        </CardHeader>
        <CardContent className='space-y-3'>
          {stats.active_key ? (
            <div className='grid gap-2 rounded-md border bg-muted/30 p-3 text-xs sm:grid-cols-3'>
              <div>
                <div className='text-muted-foreground'>当前主密钥 Key ID</div>
                <div className='mt-0.5 font-mono text-sm font-semibold'>
                  {stats.active_key.key_id}
                </div>
              </div>
              <div>
                <div className='text-muted-foreground'>SHA-256 指纹</div>
                <div className='mt-0.5 font-mono text-sm'>
                  {stats.active_key.fingerprint_sha256}
                </div>
              </div>
              <div>
                <div className='text-muted-foreground'>创建时间 / 最近轮换</div>
                <div className='mt-0.5 font-medium'>
                  {fmtAgo(stats.active_key.created_at)}
                  {config.key_rotated_at
                    ? `（轮换于 ${fmtAgo(config.key_rotated_at)}）`
                    : ''}
                </div>
              </div>
            </div>
          ) : (
            <div className='rounded-md border border-dashed p-4 text-center text-xs text-muted-foreground'>
              当前 VPS
              尚未生成本地密钥。点击「生成本地密钥」，或直接打开右上角「加密开关」自动初始化。
            </div>
          )}

          {selfTest ? (
            <div className='flex flex-wrap items-center gap-x-4 gap-y-1 rounded-md border border-emerald-500/30 bg-emerald-500/5 px-3 py-2 text-xs'>
              <span className='flex items-center gap-1 font-medium text-emerald-700 dark:text-emerald-400'>
                <CheckCircle2 className='size-3.5' />
                最近无损自检通过
              </span>
              <span>
                Key ID：<code className='font-mono'>{selfTest.key_id}</code>
              </span>
              <span>
                往返字节：{selfTest.sample_plain_bytes} →{' '}
                {selfTest.sample_encrypted_bytes} B（100% 无损一致）
              </span>
              <span>
                篡改校验：{selfTest.tamper_rejected ? '已拦截' : '失败'}
              </span>
              <span>
                耗时：加密 {selfTest.encrypt_us} µs / 解密 {selfTest.decrypt_us}{' '}
                µs
              </span>
              <span className='text-muted-foreground'>
                {fmtAgo(selfTest.tested_at)}
              </span>
            </div>
          ) : null}

          {stats.retired_keys.length > 0 ? (
            <div className='rounded-md border'>
              <Table>
                <TableHeader>
                  <TableRow>
                    <TableHead>历史兼容 Key ID</TableHead>
                    <TableHead>SHA-256 指纹</TableHead>
                    <TableHead>创建时间</TableHead>
                    <TableHead>退居时间</TableHead>
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {stats.retired_keys.map((k) => (
                    <TableRow key={k.key_id}>
                      <TableCell className='font-mono text-xs'>
                        {k.key_id}
                      </TableCell>
                      <TableCell className='font-mono text-xs'>
                        {k.fingerprint_sha256}
                      </TableCell>
                      <TableCell className='text-xs text-muted-foreground'>
                        {fmtAgo(k.created_at)}
                      </TableCell>
                      <TableCell className='text-xs text-muted-foreground'>
                        {fmtAgo(k.retired_at)}
                      </TableCell>
                    </TableRow>
                  ))}
                </TableBody>
              </Table>
            </div>
          ) : null}
        </CardContent>
      </Card>

      {/* 入站策略 */}
      <Card>
        <CardContent className='flex items-center justify-between gap-4 py-4'>
          <div className='space-y-0.5'>
            <Label
              htmlFor='thinking-signature-strip-unencrypted'
              className='text-sm font-medium'
            >
              剥离未加密的外部明文入站签名
            </Label>
            <p className='text-xs text-muted-foreground'>
              默认关闭，平滑兼容开启插件前正在进行的多轮对话。开启后，入站不带{' '}
              <code className='rounded bg-muted px-1 py-0.5 text-[11px]'>
                {stats.envelope_version}.
              </code>{' '}
              信封前缀的历史思考签名会被视为外部未授信签名并安全剥离。
            </p>
          </div>
          <Switch
            id='thinking-signature-strip-unencrypted'
            checked={config.strip_unencrypted_inbound}
            disabled={busy}
            onCheckedChange={(checked) =>
              updateMut.mutate({ strip_unencrypted_inbound: checked })
            }
          />
        </CardContent>
      </Card>
    </div>
  )
}
