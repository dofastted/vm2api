import { useEffect, useId, useRef, useState } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import type { TwoFactorSetup, TwoFactorStatus } from '@/types/panel-auth'
import { KeyRound, ShieldCheck, ShieldOff } from 'lucide-react'
import { QRCodeSVG } from 'qrcode.react'
import { toast } from 'sonner'
import {
  twoFactorDisableRequest,
  twoFactorEnableRequest,
  twoFactorRecoveryRequest,
  twoFactorSetupRequest,
} from '@/lib/api'
import { copyText } from '@/lib/clipboard'
import { fmtExpiresAt } from '@/lib/format'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { Input } from '@/components/ui/input'
import {
  InputOTP,
  InputOTPGroup,
  InputOTPSlot,
} from '@/components/ui/input-otp'
import { Label } from '@/components/ui/label'
import { Separator } from '@/components/ui/separator'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { TWO_FACTOR_QUERY_KEY } from './queries'

const OTP_SLOTS = [0, 1, 2, 3, 4, 5]

function CopyIcon() {
  return (
    <svg
      viewBox='0 0 24 24'
      fill='none'
      stroke='currentColor'
      strokeWidth='2'
      strokeLinecap='round'
      strokeLinejoin='round'
      className='size-3.5'
      aria-hidden='true'
    >
      <rect width='14' height='14' x='8' y='8' rx='2' ry='2' />
      <path d='M4 16c-1.1 0-2-.9-2-2V4c0-1.1.9-2 2-2h10c1.1 0 2 .9 2 2' />
    </svg>
  )
}

function splitGroups(secret: string): string {
  return secret.replace(/(.{4})/g, '$1 ').trim()
}

/** 需要密码再认证的三个入口：绑定、关闭、重新生成恢复码。 */
type Intent = 'setup' | 'disable' | 'recovery'

type Flow =
  | { step: 'idle' }
  | { step: 'password'; intent: Intent }
  /** 密钥已生成但未确认，此时登录还不拦。 */
  | { step: 'verify'; setup: TwoFactorSetup }
  /** 恢复码只在这一步出现，离开后无法再看。 */
  | { step: 'codes'; codes: string[] }

export function TwoFactorPane({ status }: { status: TwoFactorStatus }) {
  const queryClient = useQueryClient()
  const confirmFormId = useId()
  const [flow, setFlow] = useState<Flow>({ step: 'idle' })
  const [password, setPassword] = useState('')
  const [code, setCode] = useState('')
  const [acknowledged, setAcknowledged] = useState(false)
  const [formError, setFormError] = useState('')
  const setupTriggerRef = useRef<HTMLButtonElement>(null)
  const recoveryTriggerRef = useRef<HTMLButtonElement>(null)
  const disableTriggerRef = useRef<HTMLButtonElement>(null)
  const lastIntentRef = useRef<Intent | null>(null)
  const codesHeadingRef = useRef<HTMLHeadingElement>(null)
  const focusReturnTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null)

  useEffect(() => {
    return () => {
      if (focusReturnTimerRef.current) clearTimeout(focusReturnTimerRef.current)
    }
  }, [])

  const refresh = () =>
    queryClient.invalidateQueries({ queryKey: TWO_FACTOR_QUERY_KEY })

  function reset() {
    setFlow({ step: 'idle' })
    setPassword('')
    setCode('')
    setAcknowledged(false)
    setFormError('')
  }

  function cancelFlow() {
    const intent = lastIntentRef.current
    reset()
    if (typeof document === 'undefined') return
    const target =
      intent === 'setup'
        ? setupTriggerRef.current
        : intent === 'recovery'
          ? recoveryTriggerRef.current
          : intent === 'disable'
            ? disableTriggerRef.current
            : null
    if (!target) return
    if (typeof requestAnimationFrame === 'function') {
      requestAnimationFrame(() => target.focus())
    }
    if (focusReturnTimerRef.current) clearTimeout(focusReturnTimerRef.current)
    focusReturnTimerRef.current = setTimeout(() => {
      focusReturnTimerRef.current = null
      if (
        target.isConnected &&
        (document.activeElement === document.body ||
          document.activeElement === document.documentElement)
      ) {
        target.focus()
      }
    }, 220)
  }

  function startFlow(intent: Intent) {
    lastIntentRef.current = intent
    setFormError('')
    setFlow({ step: 'password', intent })
  }

  function focusCodesHeading() {
    if (typeof requestAnimationFrame === 'function') {
      requestAnimationFrame(() => codesHeadingRef.current?.focus())
    }
  }

  const setupMutation = useMutation({
    mutationFn: () => twoFactorSetupRequest(password),
    onSuccess: (setup) => {
      setPassword('')
      setCode('')
      setFormError('')
      setFlow({ step: 'verify', setup })
    },
    onError: (error: Error) => {
      setFormError(error.message)
      toast.error(error.message)
    },
  })

  const enableMutation = useMutation({
    mutationFn: (value: string) => twoFactorEnableRequest(value),
    onSuccess: async (result) => {
      toast.success('两步验证已开启')
      setCode('')
      setFormError('')
      setFlow({ step: 'codes', codes: result.recovery_codes })
      focusCodesHeading()
      await refresh()
    },
    onError: (error: Error) => {
      setCode('')
      setFormError(error.message)
      toast.error(error.message)
    },
  })

  const disableMutation = useMutation({
    mutationFn: () => twoFactorDisableRequest(password, code.trim()),
    onSuccess: async () => {
      toast.success('两步验证已关闭')
      reset()
      await refresh()
    },
    onError: (error: Error) => {
      setFormError(error.message)
      toast.error(error.message)
    },
  })

  const recoveryMutation = useMutation({
    mutationFn: () => twoFactorRecoveryRequest(password),
    onSuccess: async (result) => {
      toast.success('已生成新的恢复码，旧的全部失效')
      setPassword('')
      setFormError('')
      setFlow({ step: 'codes', codes: result.recovery_codes })
      focusCodesHeading()
      await refresh()
    },
    onError: (error: Error) => {
      setFormError(error.message)
      toast.error(error.message)
    },
  })

  const pending =
    setupMutation.isPending ||
    enableMutation.isPending ||
    disableMutation.isPending ||
    recoveryMutation.isPending

  const confirmIntent =
    flow.step === 'password' &&
    (flow.intent === 'recovery' || flow.intent === 'disable')
      ? flow.intent
      : null

  async function copy(text: string, label: string) {
    const ok = await copyText(text)
    if (ok) toast.success(`${label}已复制`)
    else toast.error(`${label}复制失败，请手动选择`)
  }

  function submitPassword(intent: Intent) {
    if (pending) return
    if (!password) {
      setFormError('请输入当前密码')
      return
    }
    if (intent === 'disable' && !code.trim()) {
      setFormError('请输入验证码或恢复码')
      return
    }
    if (intent === 'setup') setupMutation.mutate()
    else if (intent === 'recovery') recoveryMutation.mutate()
    else disableMutation.mutate()
  }

  return (
    <Card>
      <CardHeader className='flex flex-row items-center justify-between gap-2'>
        <CardTitle className='flex items-center gap-2'>
          <ShieldCheck aria-hidden className='size-4' />
          两步验证
        </CardTitle>
        {status.enabled ? (
          <Badge variant='default'>已开启</Badge>
        ) : status.pending ? (
          <Badge variant='secondary'>待确认</Badge>
        ) : (
          <Badge variant='outline'>未开启</Badge>
        )}
      </CardHeader>
      <CardContent className='space-y-4'>
        <p className='text-sm text-muted-foreground'>
          开启后，登录控制台除密码外还需输入验证器 App 的 6 位动态验证码
          （TOTP，30 秒一轮）。API 密钥调用不受影响。
        </p>

        {status.enabled ? (
          <div className='rounded-lg border px-4 py-3 text-sm'>
            <div className='flex flex-wrap items-center justify-between gap-2'>
              <span className='text-muted-foreground'>
                开启时间：
                {status.confirmed_at ? fmtExpiresAt(status.confirmed_at) : '—'}
              </span>
              <span
                className={
                  status.recovery_remaining === 0
                    ? 'font-medium text-destructive'
                    : 'text-muted-foreground'
                }
              >
                剩余恢复码：{status.recovery_remaining} /{' '}
                {status.recovery_total}
              </span>
            </div>
            {status.recovery_remaining === 0 ? (
              <p className='mt-2 text-xs text-destructive'>
                恢复码已全部用完。丢失验证器后将无法自助登录，建议立即重新生成。
              </p>
            ) : null}
          </div>
        ) : null}

        {flow.step === 'idle' || confirmIntent !== null ? (
          <div className='flex flex-wrap gap-2'>
            {status.enabled ? (
              <>
                <Button
                  ref={recoveryTriggerRef}
                  type='button'
                  variant='destructive-outline'
                  onClick={() => startFlow('recovery')}
                >
                  <KeyRound aria-hidden className='size-4' />
                  重新生成恢复码
                </Button>
                <Button
                  ref={disableTriggerRef}
                  type='button'
                  variant='destructive-outline'
                  onClick={() => startFlow('disable')}
                >
                  <ShieldOff aria-hidden className='size-4' />
                  关闭两步验证
                </Button>
              </>
            ) : (
              <Button
                ref={setupTriggerRef}
                type='button'
                onClick={() => startFlow('setup')}
              >
                <ShieldCheck aria-hidden className='size-4' />
                {status.pending ? '重新绑定验证器' : '开启两步验证'}
              </Button>
            )}
          </div>
        ) : null}

        {flow.step === 'password' && flow.intent === 'setup' ? (
          <form
            autoComplete='off'
            className='space-y-3 rounded-lg border p-4'
            onSubmit={(event) => {
              event.preventDefault()
              setFormError('')
              submitPassword('setup')
            }}
          >
            <h3 className='text-sm font-medium'>开启两步验证</h3>
            <div className='space-y-2'>
              <Label htmlFor='twofa-password'>当前密码</Label>
              <Input
                id='twofa-password'
                type='password'
                autoComplete='current-password'
                autoFocus
                aria-invalid={Boolean(formError)}
                aria-describedby={
                  formError
                    ? 'twofa-password-error twofa-password-help'
                    : 'twofa-password-help'
                }
                value={password}
                onChange={(e) => {
                  setFormError('')
                  setPassword(e.target.value)
                }}
              />
              <p
                id='twofa-password-help'
                className='text-xs text-muted-foreground'
              >
                改动两步验证需要再次验证密码。
              </p>
            </div>
            {formError ? (
              <p
                id='twofa-password-error'
                role='alert'
                className='text-xs text-destructive'
              >
                {formError}
              </p>
            ) : null}
            <div className='flex gap-2'>
              <Button
                type='submit'
                loading={pending}
                disabled={pending || !password}
              >
                验证并继续
              </Button>
              <Button
                type='button'
                variant='outline'
                onClick={cancelFlow}
                disabled={pending}
              >
                取消
              </Button>
            </div>
          </form>
        ) : null}

        {flow.step === 'verify' ? (
          <form
            autoComplete='off'
            className='space-y-4 rounded-lg border p-4'
            onSubmit={(event) => {
              event.preventDefault()
              if (enableMutation.isPending) return
              setFormError('')
              enableMutation.mutate(code)
            }}
          >
            <h3 className='text-sm font-medium'>扫码绑定验证器</h3>
            <div className='flex flex-wrap items-start gap-4'>
              {/* 二维码需要浅底才扫得动，深色模式下也保持白底。 */}
              <div className='rounded-lg bg-white p-3'>
                <QRCodeSVG
                  value={flow.setup.uri}
                  size={160}
                  level='M'
                  role='img'
                  aria-label='两步验证绑定二维码（可配合右侧密钥手动输入）'
                />
              </div>
              <div className='min-w-48 flex-1 space-y-2'>
                <Label htmlFor='twofa-secret'>手动输入密钥</Label>
                <Input
                  id='twofa-secret'
                  readOnly
                  className='font-mono text-xs'
                  value={splitGroups(flow.setup.secret)}
                  onFocus={(e) => e.currentTarget.select()}
                />
                <div className='flex flex-wrap gap-2'>
                  <Button
                    type='button'
                    variant='outline'
                    size='sm'
                    onClick={() => void copy(flow.setup.secret, '密钥')}
                  >
                    <CopyIcon />
                    复制密钥
                  </Button>
                  <Button
                    type='button'
                    variant='ghost'
                    size='sm'
                    onClick={() => void copy(flow.setup.uri, '绑定链接')}
                  >
                    <CopyIcon />
                    复制 otpauth 链接
                  </Button>
                </div>
                <p className='text-xs text-muted-foreground'>
                  {flow.setup.algorithm} · {flow.setup.digits} 位 ·{' '}
                  {flow.setup.period} 秒
                </p>
              </div>
            </div>
            <Separator />
            <div className='space-y-2'>
              <Label htmlFor='twofa-verify-code'>输入 App 显示的验证码</Label>
              <InputOTP
                id='twofa-verify-code'
                inputMode='numeric'
                maxLength={6}
                autoFocus
                aria-invalid={Boolean(formError)}
                aria-describedby={
                  formError
                    ? 'twofa-verify-error twofa-verify-help'
                    : 'twofa-verify-help'
                }
                value={code}
                onChange={(next) => {
                  setFormError('')
                  setCode(next)
                }}
                onComplete={(value) => {
                  if (enableMutation.isPending) return
                  setFormError('')
                  enableMutation.mutate(value)
                }}
              >
                <InputOTPGroup>
                  {OTP_SLOTS.map((index) => (
                    <InputOTPSlot key={index} index={index} />
                  ))}
                </InputOTPGroup>
              </InputOTP>
              <p
                id='twofa-verify-help'
                className='text-xs text-muted-foreground'
              >
                验证通过才会真正开启，中途放弃不影响现在的登录方式。
              </p>
              {formError ? (
                <p
                  id='twofa-verify-error'
                  role='alert'
                  className='text-xs text-destructive'
                >
                  {formError}
                </p>
              ) : null}
            </div>
            <div className='flex gap-2'>
              <Button
                type='submit'
                loading={pending}
                disabled={pending || code.length < 6}
              >
                验证并开启
              </Button>
              <Button
                type='button'
                variant='outline'
                onClick={cancelFlow}
                disabled={pending}
              >
                取消
              </Button>
            </div>
          </form>
        ) : null}

        {flow.step === 'codes' ? (
          <div className='space-y-3 rounded-lg border border-amber-500/40 bg-amber-500/5 p-4'>
            <h3
              ref={codesHeadingRef}
              tabIndex={-1}
              className='text-sm font-medium outline-none'
            >
              保存恢复码
            </h3>
            <p className='text-xs text-muted-foreground'>
              每个恢复码只能用一次，可在丢失验证器时代替验证码登录。
              离开本页后不再显示，请立刻保存到安全的地方。
            </p>
            <ul className='grid grid-cols-2 gap-2 font-mono text-sm'>
              {flow.codes.map((item) => (
                <li
                  key={item}
                  className='rounded-md border bg-background px-2 py-1 text-center tracking-widest'
                >
                  {item}
                </li>
              ))}
            </ul>
            <div className='flex flex-wrap items-center gap-2'>
              <Button
                type='button'
                variant='outline'
                size='sm'
                onClick={() => void copy(flow.codes.join('\n'), '恢复码')}
              >
                <CopyIcon />
                复制全部
              </Button>
              <div className='flex items-center gap-2'>
                <input
                  id='twofa-codes-saved'
                  type='checkbox'
                  checked={acknowledged}
                  onChange={(e) => setAcknowledged(e.target.checked)}
                  className='relative size-4 shrink-0 cursor-pointer rounded-[4px] border border-input accent-primary focus-visible:ring-[3px] focus-visible:ring-ring/50 focus-visible:outline-none pointer-coarse:after:absolute pointer-coarse:after:top-1/2 pointer-coarse:after:left-1/2 pointer-coarse:after:min-h-11 pointer-coarse:after:min-w-11 pointer-coarse:after:-translate-x-1/2 pointer-coarse:after:-translate-y-1/2'
                />
                <Label
                  htmlFor='twofa-codes-saved'
                  className='flex min-h-6 cursor-pointer items-center py-1 text-sm font-normal pointer-coarse:min-h-11'
                >
                  我已妥善保存
                </Label>
              </div>
              <Button
                type='button'
                size='sm'
                className='ms-auto'
                disabled={!acknowledged}
                onClick={reset}
              >
                完成保存
              </Button>
            </div>
          </div>
        ) : null}
      </CardContent>

      <ConfirmDialog
        open={confirmIntent !== null}
        onOpenChange={(next) => {
          if (!next && !pending) cancelFlow()
        }}
        title={
          confirmIntent === 'recovery'
            ? '重新生成恢复码？'
            : '确认关闭两步验证？'
        }
        desc={
          confirmIntent === 'recovery'
            ? '验证当前密码后将立即生成一组新的恢复码，旧恢复码会全部失效且无法恢复。'
            : '关闭后登录控制台将不再要求动态验证码，当前所有恢复码也会立即作废。'
        }
        destructive
        isLoading={
          confirmIntent === 'recovery'
            ? recoveryMutation.isPending
            : disableMutation.isPending
        }
        disabled={
          pending || !password || (confirmIntent === 'disable' && !code.trim())
        }
        form={confirmFormId}
        cancelBtnText='取消'
        confirmText={
          confirmIntent === 'recovery'
            ? '确认重新生成恢复码'
            : '确认关闭两步验证'
        }
      >
        <form
          id={confirmFormId}
          noValidate
          autoComplete='off'
          className='space-y-3 pt-1'
          onSubmit={(event) => {
            event.preventDefault()
            if (!confirmIntent) return
            setFormError('')
            submitPassword(confirmIntent)
          }}
        >
          <div className='space-y-1.5'>
            <Label htmlFor='twofa-confirm-password'>当前密码</Label>
            <Input
              id='twofa-confirm-password'
              type='password'
              autoComplete='current-password'
              autoFocus
              aria-invalid={Boolean(formError)}
              aria-describedby={
                formError
                  ? 'twofa-confirm-error twofa-confirm-help'
                  : 'twofa-confirm-help'
              }
              value={password}
              onChange={(e) => {
                setFormError('')
                setPassword(e.target.value)
              }}
            />
            <p
              id='twofa-confirm-help'
              className='text-xs text-muted-foreground'
            >
              改动两步验证需要再次验证密码。
            </p>
          </div>
          {confirmIntent === 'disable' ? (
            <div className='space-y-1.5'>
              <Label htmlFor='twofa-confirm-code'>验证码或恢复码</Label>
              <Input
                id='twofa-confirm-code'
                className='font-mono tracking-widest'
                autoComplete='one-time-code'
                placeholder='6 位验证码 / XXXXX-XXXXX'
                aria-invalid={Boolean(formError)}
                aria-describedby={formError ? 'twofa-confirm-error' : undefined}
                value={code}
                onChange={(e) => {
                  setFormError('')
                  setCode(e.target.value)
                }}
              />
            </div>
          ) : null}
          {formError ? (
            <p
              id='twofa-confirm-error'
              role='alert'
              className='text-xs text-destructive'
            >
              {formError}
            </p>
          ) : null}
        </form>
      </ConfirmDialog>
    </Card>
  )
}
