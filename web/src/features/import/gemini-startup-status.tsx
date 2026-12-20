import { Link } from '@tanstack/react-router'
import { Clock, LifeBuoy, Minus, Power, Unlink } from 'lucide-react'
import { fmtCountdown } from '@/lib/format'
import { useNow } from '@/hooks/use-now'
import { GeminiMaintenanceLink } from '@/features/settings/gemini-maintenance-link'
import { Field } from '@/features/vm/detail-section-primitives'
import type { GeminiInventory } from './gemini-environments'
import { geminiPayloadIssue } from './gemini-operations'

export const OAUTH_ISSUES = {
  gemini_oauth_tools_missing: '宿主缺少 Google 授权所需工具。',
  gemini_egress_unavailable: '宿主缺少可用的 kin-egress。',
  gemini_ipv4_forwarding_unavailable: '宿主 IPv4 转发未就绪。',
  gemini_sandbox_apparmor_restricted:
    '宿主机 AppArmor 限制了非特权 user namespace，导致 Gemini 沙箱无法启动，请前往「设置 → Gemini 维护」修复或在宿主机运行 prepare-gemini。',
  gemini_sandbox_unavailable:
    '宿主机非特权沙箱（bwrap）不可用，无法启动 Gemini 隔离进程。',
}

function SubscriptionExpiry({ seconds }: { seconds: number }) {
  const now = useNow(60_000)
  const expires = seconds * 1000
  if (!Number.isFinite(new Date(expires).getTime())) return null
  return (
    <Field label='订阅到期' compact>
      <Clock className='me-1 inline size-3.5' aria-hidden />
      {localTime(new Date(expires).toISOString())} ·{' '}
      {expires > now ? `剩余 ${fmtCountdown(expires - now)}` : '已到期'}
    </Field>
  )
}

export function GeminiStartupStatus({
  inventory,
}: {
  inventory: GeminiInventory
}) {
  if (!inventory.available)
    return (
      <div className='space-y-2'>
        <p role='status' className='text-sm'>
          <Power className='me-1 inline size-4' aria-hidden />
          {inventory.host_message || '未检测到可用的 Gemini 宿主服务。'}
        </p>
        <GeminiMaintenanceLink />
      </div>
    )
  const payloadIssue = geminiPayloadIssue(inventory)
  return (
    <div className='space-y-1 text-sm'>
      {payloadIssue ? (
        <p role='status'>
          <LifeBuoy className='me-1 inline size-4' aria-hidden />
          {payloadIssue}
        </p>
      ) : null}
      {inventory.payload_state === 'awaiting_redemption' ? (
        <p role='status'>
          CRAGGemini 内核已安装，等待兑换。请前往{' '}
          <Link to='/crag-subscription' className='text-primary underline'>
            订阅 CRAG
          </Link>{' '}
          兑换当前版本的 CRAGGemini 内核。
        </p>
      ) : null}
      {inventory.payload_state === 'install_on_create' ? (
        <p role='status'>首次创建时自动校验并安装 Gemini 内核和官方 CLI。</p>
      ) : null}
      {inventory.payload_mode === 'crag_subscription' ? (
        inventory.crag_subscription?.active ? (
          <>
            <p role='status'>
              CRAGGemini 宿主订阅已激活（授权名额{' '}
              {inventory.crag_subscription.used_slots ?? '—'} /{' '}
              {inventory.crag_subscription.slot_limit === 'unlimited'
                ? '不限'
                : inventory.crag_subscription.slot_limit}
              ，剩余{' '}
              {inventory.crag_subscription.available_slots ?? (
                <Minus className='inline size-4' aria-label='剩余名额未知' />
              )}
              ）。
            </p>
            {inventory.crag_subscription.expires_at ? (
              <SubscriptionExpiry
                seconds={inventory.crag_subscription.expires_at}
              />
            ) : null}
          </>
        ) : inventory.crag_subscription?.sync_pending ? (
          <p role='status'>
            CRAGGemini
            宿主订阅正在同步上次变更（已兑换记录仍保留），请点击「继续同步订阅」或稍候自动恢复。
          </p>
        ) : (
          <p role='status'>
            <Unlink className='me-1 inline size-4' aria-hidden />
            CRAGGemini 宿主订阅未激活：OAuth
            环境需先兑换订阅码并绑定授权名额后方可调度与测试（纯 API Key
            模式无需授权名额）。
          </p>
        )
      ) : null}
      {inventory.oauth_runtime_issue ? (
        <p role='status'>{OAUTH_ISSUES[inventory.oauth_runtime_issue]}</p>
      ) : null}
      {payloadIssue || inventory.oauth_runtime_issue ? (
        <GeminiMaintenanceLink />
      ) : null}
    </div>
  )
}

export function localTime(value?: string | null) {
  if (!value) return '—'
  const date = new Date(value)
  return Number.isNaN(date.getTime()) || date.getTime() <= 0
    ? '—'
    : date.toLocaleString()
}
