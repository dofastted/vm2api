import { useCallback, useId, useRef, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { getRouteApi } from '@tanstack/react-router'
import { VIEW_TITLES, backendSupportsViewerRoles } from '@/config/nav'
import type { PanelRole } from '@/types/panel-auth'
import type { PanelUser } from '@/types/panel-users'
import { KeyRound, Pencil, Plus, ShieldOff, Trash2 } from 'lucide-react'
import { toast } from 'sonner'
import { useAuthStore } from '@/stores/auth-store'
import { api, resetUserTwoFactorRequest } from '@/lib/api'
import { fmtAgo } from '@/lib/format'
import { consumeSubmitEnter } from '@/lib/submit-enter'
import { cn } from '@/lib/utils'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Switch } from '@/components/ui/switch'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@/components/ui/table'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { PageHeader } from '@/components/page-header'
import { TableSkeleton } from '@/components/page-skeletons'
import { PasswordInput } from '@/components/password-input'
import { QueryGate } from '@/components/query-gate'
import { usersQueryOptions } from '@/features/users/queries'
import {
  CONCURRENCY_DEFAULT,
  CONCURRENCY_MAX,
  CONCURRENCY_MIN,
  concurrencyLabel,
  parseConcurrency,
} from '@/features/users/user-concurrency'
import { UserVmDirectory } from '@/features/users/user-vm-directory'
import { userVmPageOf, type UsersSearch } from '@/features/users/user-vm-search'

// Mirrors assertPassword() in src/lib/admin/panel-users.mjs.
const PASSWORD_MIN = 8
const PASSWORD_MAX = 128
const USERNAME_PATTERN_SRC = '[A-Za-z][A-Za-z0-9._\\-]{1,31}'
const USERNAME_PATTERN = new RegExp(`^${USERNAME_PATTERN_SRC}$`, 'v')

function parseQuota(raw: string): number | null {
  const trimmed = raw.trim()
  if (!/^\d+$/.test(trimmed)) return null
  const n = Number(trimmed)
  return Number.isSafeInteger(n) && n >= 0 && n <= 100 ? n : null
}

const ROLE_LABELS: Record<PanelRole, string> = {
  admin: '管理员',
  super: '运维',
  user: '租户',
  gemini_viewer: 'Gemini 只读客户',
  pool_viewer: '号池只读（商务站）',
}

const BASE_ROLES: PanelRole[] = ['admin', 'super', 'user']

/**
 * 角色下拉可选的值。老后端的 `assert_role` 只认 admin / super / user，
 * 只有 `/me` 下发了新版 AFO 视图（后端已支持只读客户）时才列出两个只读角色；
 * 编辑一个本来就是只读客户的账号时，保留他现有的角色。
 */
export function selectableRoles(
  views: readonly string[] | null | undefined,
  current?: PanelRole
): PanelRole[] {
  const roles = backendSupportsViewerRoles(views)
    ? (Object.keys(ROLE_LABELS) as PanelRole[])
    : [...BASE_ROLES]
  if (current && !roles.includes(current)) roles.push(current)
  return roles
}

function userErrText(raw: string): string {
  const v = raw.trim()
  if (!v) return '请输入用户名'
  return USERNAME_PATTERN.test(v)
    ? ''
    : '用户名需为 2–32 位，字母开头，仅字母数字 . _ -'
}

function pwErrText(pass: string): string {
  if (!pass) return '请输入密码'
  if (pass.length < PASSWORD_MIN) return `密码至少 ${PASSWORD_MIN} 位`
  return pass.length > PASSWORD_MAX ? `密码最多 ${PASSWORD_MAX} 位` : ''
}

function confirmErrText(pass: string, confirm: string): string {
  if (!confirm) return '请再次输入密码'
  return pass === confirm ? '' : '两次输入的密码不一致'
}

function firstPwBadId(uid: string, pass: string, confirm: string): string {
  return pwErrText(pass)
    ? `${uid}-pn`
    : confirmErrText(pass, confirm)
      ? `${uid}-pc`
      : ''
}

const route = getRouteApi('/_authenticated/users')

type VmSearchPatch = { page?: number; size?: number; q?: string }

/** Route binding: keeps the tab, page, size and search in the URL. */
export function UsersRoutePage() {
  const navigate = route.useNavigate()
  const search = route.useSearch()
  const onVmSearch = useCallback(
    (next: VmSearchPatch) =>
      void navigate({
        search: (prev) => ({
          ...prev,
          ...next,
          view: 'vms' as const,
          q: next.q === undefined ? prev.q : next.q || undefined,
        }),
      }),
    [navigate]
  )
  const onViewChange = useCallback(
    (next: string) =>
      void navigate({ search: next === 'vms' ? { view: 'vms' } : {} }),
    [navigate]
  )
  return (
    <UsersPage
      search={search}
      onVmSearch={onVmSearch}
      onViewChange={onViewChange}
    />
  )
}

export function UsersPage({
  search = {},
  onVmSearch = () => {},
  onViewChange = () => {},
}: {
  search?: UsersSearch
  onVmSearch?: (next: VmSearchPatch) => void
  onViewChange?: (next: string) => void
} = {}) {
  const qc = useQueryClient()
  const view = search.view === 'vms' ? 'vms' : 'users'
  const vmPage = userVmPageOf(search)
  const me = useAuthStore((s) => s.me)
  const q = useQuery(usersQueryOptions())
  const items = q.data?.items || []
  const [createOpen, setCreateOpen] = useState(false)
  const [edit, setEdit] = useState<PanelUser | null>(null)
  const [pwTarget, setPwTarget] = useState<PanelUser | null>(null)
  const [del, setDel] = useState<PanelUser | null>(null)
  const [delInput, setDelInput] = useState('')
  const delInputId = useId()
  const [twoFaReset, setTwoFaReset] = useState<PanelUser | null>(null)
  const moreTriggerRefs = useRef<Record<string, HTMLButtonElement | null>>({})
  const confirmReturnFocusRef = useRef<HTMLElement | null>(null)
  const refresh = () =>
    qc.invalidateQueries({ queryKey: usersQueryOptions().queryKey })

  const resetTwoFa = useMutation({
    mutationFn: (id: string) => resetUserTwoFactorRequest(id),
    onSuccess: async () => {
      toast.success('两步验证已重置')
      setTwoFaReset(null)
      await refresh()
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const deleteUser = useMutation({
    mutationFn: (id: string) =>
      api(`/api/panel/users/${encodeURIComponent(id)}`, {
        method: 'DELETE',
      }),
    onSuccess: async () => {
      toast.success('已删除')
      setDel(null)
      setDelInput('')
      await refresh()
    },
    onError: (error: Error) => toast.error(error.message),
  })

  return (
    <PageHeader
      title={VIEW_TITLES.users}
      extra={
        <Button onClick={() => setCreateOpen(true)}>
          <Plus aria-hidden='true' />
          新建用户
        </Button>
      }
    >
      <Tabs value={view} onValueChange={onViewChange} className='space-y-4'>
        <TabsList>
          <TabsTrigger value='users'>用户</TabsTrigger>
          <TabsTrigger value='vms'>用户与虚拟机</TabsTrigger>
        </TabsList>
        <TabsContent value='vms'>
          <UserVmDirectory
            page={vmPage.page}
            size={vmPage.size}
            q={vmPage.q}
            onChange={onVmSearch}
          />
        </TabsContent>
        <TabsContent value='users'>
          <QueryGate
            loading={q.isLoading}
            error={q.error}
            onRetry={() => void q.refetch()}
            skeleton={<TableSkeleton rows={8} columns={8} />}
          >
            <div className='rounded-md border'>
              <Table aria-label='用户列表'>
                <TableHeader>
                  <TableRow>
                    <TableHead>用户名</TableHead>
                    <TableHead>角色</TableHead>
                    <TableHead>状态</TableHead>
                    <TableHead>两步验证</TableHead>
                    <TableHead>自建配额</TableHead>
                    <TableHead>用户并发上限</TableHead>
                    <TableHead>最近登录</TableHead>
                    <TableHead className='text-end'>操作</TableHead>
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {items.length === 0 ? (
                    <TableRow>
                      <TableCell
                        colSpan={8}
                        className='h-24 text-center text-muted-foreground'
                      >
                        暂无用户
                      </TableCell>
                    </TableRow>
                  ) : null}
                  {items.map((u) => {
                    const isSelf = u.username === me?.user
                    return (
                      <TableRow key={u.id}>
                        <TableCell className='font-medium'>
                          {u.username}
                          {isSelf ? (
                            <span className='ms-2 text-xs text-muted-foreground'>
                              (当前)
                            </span>
                          ) : null}
                        </TableCell>
                        <TableCell>
                          <Badge
                            variant={
                              u.role === 'admin' ? 'default' : 'secondary'
                            }
                          >
                            {ROLE_LABELS[u.role] || u.role}
                          </Badge>
                        </TableCell>
                        <TableCell>
                          {u.enabled === false ? (
                            <Badge variant='outline'>已停用</Badge>
                          ) : (
                            <Badge variant='secondary'>启用</Badge>
                          )}
                        </TableCell>
                        <TableCell>
                          {u.two_factor ? (
                            <Badge variant='secondary'>已开启</Badge>
                          ) : (
                            <span className='text-xs text-muted-foreground'>
                              未开启
                            </span>
                          )}
                        </TableCell>
                        <TableCell className='tabular-nums'>
                          {u.vm_create_quota ?? 0}
                        </TableCell>
                        <TableCell className='tabular-nums'>
                          {concurrencyLabel(u)}
                        </TableCell>
                        <TableCell
                          className='text-muted-foreground'
                          title={u.last_login_at || ''}
                        >
                          {fmtAgo(u.last_login_at) || '从未'}
                        </TableCell>
                        <TableCell className='text-end whitespace-nowrap'>
                          <div className='inline-flex items-center justify-end gap-1'>
                            <Button
                              size='sm'
                              variant='ghost'
                              aria-label={`编辑用户 ${u.username}`}
                              onClick={() => setEdit(u)}
                            >
                              <Pencil aria-hidden='true' />
                              编辑
                            </Button>
                            <Button
                              size='sm'
                              variant='ghost'
                              aria-label={`修改 ${u.username} 密码`}
                              onClick={() => setPwTarget(u)}
                            >
                              <KeyRound aria-hidden='true' />
                              改密码
                            </Button>
                            <DropdownMenu>
                              <Tooltip>
                                <TooltipTrigger asChild>
                                  <DropdownMenuTrigger asChild>
                                    <Button
                                      ref={(el) => {
                                        moreTriggerRefs.current[u.id] = el
                                      }}
                                      size='icon'
                                      variant='ghost'
                                      className='size-8'
                                      aria-label={`更多操作 ${u.username}`}
                                    >
                                      <svg
                                        viewBox='0 0 24 24'
                                        fill='none'
                                        stroke='currentColor'
                                        strokeWidth={2}
                                        strokeLinecap='round'
                                        strokeLinejoin='round'
                                        className='size-4'
                                        aria-hidden='true'
                                      >
                                        <path d='M5 12h.01M12 12h.01M19 12h.01' />
                                      </svg>
                                    </Button>
                                  </DropdownMenuTrigger>
                                </TooltipTrigger>
                                <TooltipContent>更多操作</TooltipContent>
                              </Tooltip>
                              <DropdownMenuContent align='end'>
                                <DropdownMenuItem
                                  variant='destructive'
                                  aria-label={`重置 ${u.username} 两步验证`}
                                  disabled={!u.two_factor}
                                  onSelect={() => {
                                    confirmReturnFocusRef.current =
                                      moreTriggerRefs.current[u.id] ?? null
                                    setTwoFaReset(u)
                                  }}
                                >
                                  <ShieldOff aria-hidden='true' />
                                  {u.two_factor
                                    ? '重置 2FA'
                                    : '重置 2FA（未开启）'}
                                </DropdownMenuItem>
                                <DropdownMenuItem
                                  variant='destructive'
                                  aria-label={`删除用户 ${u.username}`}
                                  disabled={isSelf}
                                  onSelect={() => {
                                    confirmReturnFocusRef.current =
                                      moreTriggerRefs.current[u.id] ?? null
                                    setDel(u)
                                    setDelInput('')
                                  }}
                                >
                                  <Trash2 aria-hidden='true' />
                                  {isSelf ? '删除用户（当前账号）' : '删除用户'}
                                </DropdownMenuItem>
                              </DropdownMenuContent>
                            </DropdownMenu>
                          </div>
                        </TableCell>
                      </TableRow>
                    )
                  })}
                </TableBody>
              </Table>
            </div>
          </QueryGate>
        </TabsContent>
      </Tabs>

      <CreateUserDialog
        open={createOpen}
        onOpenChange={setCreateOpen}
        onDone={refresh}
      />
      <EditUserDialog
        user={edit}
        isSelf={!!edit && edit.username === me?.user}
        onClose={() => setEdit(null)}
        onDone={refresh}
      />
      <PasswordDialog
        user={pwTarget}
        isSelf={!!pwTarget && pwTarget.username === me?.user}
        onClose={() => setPwTarget(null)}
        onDone={refresh}
      />
      <ConfirmDialog
        open={!!twoFaReset}
        onOpenChange={(open) => {
          if (!open && !resetTwoFa.isPending) setTwoFaReset(null)
        }}
        returnFocusRef={confirmReturnFocusRef}
        title={twoFaReset ? `重置 ${twoFaReset.username} 的两步验证` : ''}
        desc={
          twoFaReset
            ? '清掉该账号的验证器密钥和全部恢复码，下次登录只要密码；该账号的现有会话会被登出。用于用户同时丢失手机和恢复码的情况。'
            : ''
        }
        confirmText='重置 2FA'
        cancelBtnText='取消'
        destructive
        isLoading={resetTwoFa.isPending}
        handleConfirm={() => {
          if (twoFaReset && !resetTwoFa.isPending) {
            resetTwoFa.mutate(twoFaReset.id)
          }
        }}
      />
      <ConfirmDialog
        open={!!del}
        onOpenChange={(open) => {
          if (!open && !deleteUser.isPending) {
            setDel(null)
            setDelInput('')
          }
        }}
        returnFocusRef={confirmReturnFocusRef}
        title={del ? `删除用户 ${del.username}` : ''}
        desc={
          del
            ? `将删除用户「${del.username}」(${del.id})，删除后其所有会话立即失效。不能删除最后一个管理员或自己。`
            : ''
        }
        confirmText='删除用户'
        cancelBtnText='取消'
        destructive
        disabled={!del || delInput.trim() !== del.id}
        isLoading={deleteUser.isPending}
        handleConfirm={() => {
          if (del && !deleteUser.isPending && delInput.trim() === del.id) {
            deleteUser.mutate(del.id)
          }
        }}
      >
        {del ? (
          <div className='space-y-1.5'>
            <Label
              htmlFor={delInputId}
              className='text-xs text-muted-foreground'
            >
              输入用户 ID{' '}
              <code className='font-mono text-foreground'>{del.id}</code>{' '}
              确认删除
            </Label>
            <Input
              id={delInputId}
              autoComplete='off'
              spellCheck={false}
              placeholder={del.id}
              aria-label='确认 ID'
              value={delInput}
              onChange={(e) => setDelInput(e.target.value)}
              onKeyDown={(event) => {
                if (
                  delInput.trim() === del.id &&
                  !deleteUser.isPending &&
                  consumeSubmitEnter(event)
                ) {
                  deleteUser.mutate(del.id)
                }
              }}
            />
          </div>
        ) : null}
      </ConfirmDialog>
    </PageHeader>
  )
}

function CreateUserDialog({
  open,
  onOpenChange,
  onDone,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  onDone: () => Promise<unknown>
}) {
  const openIdRef = useRef(0)
  const openRef = useRef(open)
  const wasOpenRef = useRef(false)
  if (open && !wasOpenRef.current) {
    openIdRef.current += 1
  }
  wasOpenRef.current = open
  openRef.current = open

  const create = useMutation({
    mutationFn: ({ body }: { body: Record<string, unknown>; openId: number }) =>
      api('/api/panel/users', {
        method: 'POST',
        body: JSON.stringify(body),
      }),
    onSuccess: async (_data, vars) => {
      toast.success('已创建')
      if (openRef.current && openIdRef.current === vars.openId) {
        onOpenChange(false)
      }
      await onDone()
    },
    onError: (error: Error) => toast.error(error.message),
  })

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent>
        {open ? (
          <CreateUserForm
            pending={create.isPending}
            onSubmit={(body) =>
              create.mutate({ body, openId: openIdRef.current })
            }
            onClose={() => onOpenChange(false)}
          />
        ) : null}
      </DialogContent>
    </Dialog>
  )
}

function CreateUserForm({
  pending,
  onSubmit,
  onClose,
}: {
  pending: boolean
  onSubmit: (body: Record<string, unknown>) => void
  onClose: () => void
}) {
  const uid = useId()
  const descId = `${uid}-d`
  const usernameId = `${uid}-u`
  const userErrId = `${uid}-ue`
  const [username, setUsername] = useState('')
  const [password, setPassword] = useState('')
  const [confirm, setConfirm] = useState('')
  const [uBlurred, setUBlurred] = useState(false)
  const [qBlurred, setQBlurred] = useState(false)
  const [submitted, setSubmitted] = useState(false)
  const [role, setRole] = useState<PanelRole>('user')
  const [quota, setQuota] = useState('0')
  const [concurrency, setConcurrency] = useState(String(CONCURRENCY_DEFAULT))
  const [enabled, setEnabled] = useState(true)

  const userErr = uBlurred || submitted ? userErrText(username) : ''
  const quotaValue = parseQuota(quota)
  const quotaInvalid = (qBlurred || submitted) && quotaValue == null
  const concurrencyValue = parseConcurrency(concurrency)

  const handleSubmit = (e: React.FormEvent) => {
    e.preventDefault()
    if (pending) return
    setSubmitted(true)
    const badId = userErrText(username)
      ? usernameId
      : firstPwBadId(uid, password, confirm) ||
        (quotaValue == null
          ? 'user-quota'
          : concurrencyValue == null
            ? 'user-concurrency'
            : '')
    if (badId) {
      document.getElementById(badId)?.focus()
      return
    }
    onSubmit({
      username: username.trim(),
      password,
      role,
      enabled,
      vm_create_quota: quotaValue,
      concurrency: concurrencyValue,
    })
  }

  return (
    <form
      autoComplete='off'
      noValidate
      className='space-y-4'
      onSubmit={handleSubmit}
    >
      <DialogHeader>
        <DialogTitle>新建用户</DialogTitle>
        <DialogDescription id={descId}>
          用户名 2–32 位，字母开头，仅字母数字 . _ -
        </DialogDescription>
      </DialogHeader>
      <Field id={usernameId} label='用户名' error={userErr} errorId={userErrId}>
        <Input
          id={usernameId}
          value={username}
          onChange={(e) => setUsername(e.target.value)}
          onBlur={() => {
            if (username) setUBlurred(true)
          }}
          required
          minLength={2}
          maxLength={32}
          pattern={USERNAME_PATTERN_SRC}
          autoComplete='off'
          autoCorrect='off'
          autoCapitalize='none'
          spellCheck={false}
          aria-invalid={Boolean(userErr)}
          aria-describedby={userErr ? `${descId} ${userErrId}` : descId}
        />
      </Field>
      <PasswordFields
        idPrefix={uid}
        password={password}
        setPassword={setPassword}
        confirm={confirm}
        setConfirm={setConfirm}
        submitted={submitted}
      />
      <RoleFields
        role={role}
        setRole={setRole}
        enabled={enabled}
        setEnabled={setEnabled}
        quota={quota}
        setQuota={setQuota}
        quotaInvalid={quotaInvalid}
        onBlurQuota={() => setQBlurred(true)}
        concurrency={concurrency}
        setConcurrency={setConcurrency}
        concurrencyInvalid={concurrencyValue == null}
      />
      <DialogFooter>
        <Button
          type='button'
          variant='outline'
          disabled={pending}
          onClick={onClose}
        >
          取消
        </Button>
        <Button type='submit' loading={pending}>
          创建用户
        </Button>
      </DialogFooter>
    </form>
  )
}

function EditUserDialog({
  user,
  isSelf,
  onClose,
  onDone,
}: {
  user: PanelUser | null
  isSelf: boolean
  onClose: () => void
  onDone: () => Promise<unknown>
}) {
  // Keyed by user id so the draft resets whenever a different row opens.
  return (
    <Dialog open={!!user} onOpenChange={(next) => !next && onClose()}>
      <DialogContent>
        {user ? (
          <EditUserForm
            key={user.id}
            user={user}
            isSelf={isSelf}
            onClose={onClose}
            onDone={onDone}
          />
        ) : null}
      </DialogContent>
    </Dialog>
  )
}

function EditUserForm({
  user,
  isSelf,
  onClose,
  onDone,
}: {
  user: PanelUser
  isSelf: boolean
  onClose: () => void
  onDone: () => Promise<unknown>
}) {
  const [role, setRole] = useState<PanelRole>(user.role)
  const [enabled, setEnabled] = useState(user.enabled !== false)
  const [quota, setQuota] = useState(String(user.vm_create_quota ?? 0))
  const [submitted, setSubmitted] = useState(false)
  const quotaValue = parseQuota(quota)
  const quotaInvalid = quotaValue == null
  // Only an edited value is sent, so saving other fields never rewrites the limit.
  const initialConcurrency = String(user.concurrency ?? 0)
  const [concurrency, setConcurrency] = useState(initialConcurrency)
  const concurrencyDirty = concurrency !== initialConcurrency
  const concurrencyValue = parseConcurrency(concurrency)
  const concurrencyInvalid = concurrencyDirty && concurrencyValue == null

  const patch = useMutation({
    mutationFn: () =>
      api(`/api/panel/users/${encodeURIComponent(user.id)}`, {
        method: 'PATCH',
        body: JSON.stringify({
          role,
          enabled,
          vm_create_quota: quotaValue,
          ...(concurrencyDirty ? { concurrency: concurrencyValue } : {}),
        }),
      }),
    onSuccess: async () => {
      toast.success('已更新')
      onClose()
      await onDone()
    },
    onError: (error: Error) => toast.error(error.message),
  })

  return (
    <form
      autoComplete='off'
      noValidate
      className='space-y-4'
      onSubmit={(e) => {
        e.preventDefault()
        if (patch.isPending) return
        setSubmitted(true)
        const badId = quotaInvalid
          ? 'user-quota'
          : concurrencyInvalid
            ? 'user-concurrency'
            : ''
        if (badId) {
          document.getElementById(badId)?.focus()
          return
        }
        patch.mutate()
      }}
    >
      <DialogHeader>
        <DialogTitle>编辑 {user.username}</DialogTitle>
      </DialogHeader>
      <RoleFields
        role={role}
        setRole={setRole}
        enabled={enabled}
        setEnabled={setEnabled}
        quota={quota}
        setQuota={setQuota}
        quotaInvalid={submitted && quotaInvalid}
        concurrency={concurrency}
        setConcurrency={setConcurrency}
        concurrencyInvalid={concurrencyInvalid}
        lockSelf={isSelf}
      />
      <DialogFooter>
        <Button
          type='submit'
          disabled={concurrencyInvalid}
          loading={patch.isPending}
        >
          保存
        </Button>
      </DialogFooter>
    </form>
  )
}

function PasswordDialog({
  user,
  isSelf,
  onClose,
  onDone,
}: {
  user: PanelUser | null
  isSelf: boolean
  onClose: () => void
  onDone: () => Promise<unknown>
}) {
  return (
    <Dialog open={!!user} onOpenChange={(next) => !next && onClose()}>
      <DialogContent>
        {user ? (
          <PasswordForm
            key={user.id}
            user={user}
            isSelf={isSelf}
            onClose={onClose}
            onDone={onDone}
          />
        ) : null}
      </DialogContent>
    </Dialog>
  )
}

function PasswordForm({
  user,
  isSelf,
  onClose,
  onDone,
}: {
  user: PanelUser
  isSelf: boolean
  onClose: () => void
  onDone: () => Promise<unknown>
}) {
  const uid = useId()
  const descId = `${uid}-d`
  const [password, setPassword] = useState('')
  const [confirm, setConfirm] = useState('')
  const [submitted, setSubmitted] = useState(false)

  const save = useMutation({
    mutationFn: () =>
      api(`/api/panel/users/${encodeURIComponent(user.id)}`, {
        method: 'PATCH',
        body: JSON.stringify({ password }),
      }),
    onSuccess: async () => {
      toast.success(
        isSelf
          ? '密码已修改，其它设备的会话已退出'
          : '密码已修改，该用户需重新登录'
      )
      onClose()
      await onDone()
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const handleSubmit = (e: React.FormEvent) => {
    e.preventDefault()
    if (save.isPending) return
    setSubmitted(true)
    const badId = firstPwBadId(uid, password, confirm)
    if (badId) {
      document.getElementById(badId)?.focus()
      return
    }
    save.mutate()
  }

  return (
    <form
      autoComplete='off'
      noValidate
      className='space-y-4'
      onSubmit={handleSubmit}
    >
      <DialogHeader>
        <DialogTitle>修改密码 · {user.username}</DialogTitle>
        <DialogDescription id={descId}>
          {isSelf
            ? '保存后当前会话保留，其它设备上的登录会失效。'
            : '保存后该用户所有已登录会话立即失效。'}
        </DialogDescription>
      </DialogHeader>
      <PasswordFields
        idPrefix={uid}
        password={password}
        setPassword={setPassword}
        confirm={confirm}
        setConfirm={setConfirm}
        submitted={submitted}
        descId={descId}
        newLabel='新密码'
      />
      <DialogFooter>
        <Button
          type='button'
          variant='outline'
          disabled={save.isPending}
          onClick={onClose}
        >
          取消
        </Button>
        <Button type='submit' loading={save.isPending}>
          保存密码
        </Button>
      </DialogFooter>
    </form>
  )
}

function Field({
  id,
  label,
  hint,
  hintId,
  error,
  errorId,
  children,
}: {
  id?: string
  label: string
  hint?: string
  hintId?: string
  error?: string
  errorId?: string
  children: React.ReactNode
}) {
  return (
    <div className='space-y-1.5'>
      <Label htmlFor={id}>{label}</Label>
      {children}
      {hint ? (
        <p id={hintId} className='text-xs text-muted-foreground'>
          {hint}
        </p>
      ) : null}
      {error ? (
        <p id={errorId} className='text-xs text-destructive'>
          {error}
        </p>
      ) : null}
    </div>
  )
}

function PasswordFields({
  idPrefix,
  password,
  setPassword,
  confirm,
  setConfirm,
  submitted,
  descId,
  newLabel = '密码',
}: {
  idPrefix: string
  password: string
  setPassword: (v: string) => void
  confirm: string
  setConfirm: (v: string) => void
  submitted: boolean
  descId?: string
  newLabel?: string
}) {
  const [blurred, setBlurred] = useState(0)
  const newId = `${idPrefix}-pn`
  const confirmId = `${idPrefix}-pc`
  const hintId = `${idPrefix}-ph`
  const pwErrId = `${idPrefix}-pe`
  const confirmErrId = `${idPrefix}-ce`
  const pwErr = submitted || blurred & 1 ? pwErrText(password) : ''
  const confirmErr =
    submitted || blurred & 2 ? confirmErrText(password, confirm) : ''
  const describedBy = [descId, hintId, pwErr ? pwErrId : '']
    .filter(Boolean)
    .join(' ')
  return (
    <>
      <Field
        id={newId}
        label={newLabel}
        hint={`需 ${PASSWORD_MIN}–${PASSWORD_MAX} 位字符`}
        hintId={hintId}
        error={pwErr}
        errorId={pwErrId}
      >
        <PasswordInput
          id={newId}
          value={password}
          onChange={(e) => setPassword(e.target.value)}
          onBlur={() => {
            if (password) setBlurred((b) => b | 1)
          }}
          required
          minLength={PASSWORD_MIN}
          maxLength={PASSWORD_MAX}
          autoComplete='new-password'
          placeholder={`${PASSWORD_MIN}–${PASSWORD_MAX} 位`}
          aria-invalid={Boolean(pwErr)}
          aria-describedby={describedBy}
        />
      </Field>
      <Field
        id={confirmId}
        label='确认密码'
        error={confirmErr}
        errorId={confirmErrId}
      >
        <PasswordInput
          id={confirmId}
          value={confirm}
          onChange={(e) => setConfirm(e.target.value)}
          onBlur={() => {
            if (confirm) setBlurred((b) => b | 2)
          }}
          required
          minLength={PASSWORD_MIN}
          maxLength={PASSWORD_MAX}
          autoComplete='new-password'
          aria-invalid={Boolean(confirmErr)}
          aria-describedby={confirmErr ? confirmErrId : undefined}
        />
      </Field>
    </>
  )
}

export function RoleFields({
  role,
  setRole,
  enabled,
  setEnabled,
  quota,
  setQuota,
  quotaInvalid = false,
  onBlurQuota,
  concurrency,
  setConcurrency,
  concurrencyInvalid,
  lockSelf,
}: {
  role: PanelRole
  setRole: (role: PanelRole) => void
  enabled: boolean
  setEnabled: (on: boolean) => void
  quota: string | number
  setQuota: (raw: string) => void
  quotaInvalid?: boolean
  onBlurQuota?: () => void
  concurrency: string
  setConcurrency: (raw: string) => void
  concurrencyInvalid: boolean
  lockSelf?: boolean
}) {
  const views = useAuthStore((s) => s.me?.views)
  const roles = selectableRoles(views, role)
  return (
    <>
      <Field id='user-role' label='角色'>
        <Select
          value={role}
          onValueChange={(v) => setRole(v as PanelRole)}
          disabled={lockSelf}
        >
          <SelectTrigger id='user-role' className='w-full'>
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            {roles.map((r) => (
              <SelectItem key={r} value={r}>
                {ROLE_LABELS[r]} ({r})
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
      </Field>
      <Field
        id='user-quota'
        label='自建 VM 配额 (0–100)'
        hint='仅租户受此配额限制；0 表示禁止自建 VM'
        hintId='user-quota-help'
        error={quotaInvalid ? '请输入 0–100 的整数' : ''}
        errorId='user-quota-error'
      >
        <Input
          id='user-quota'
          type='number'
          inputMode='numeric'
          min={0}
          max={100}
          step={1}
          value={quota}
          onChange={(e) => setQuota(e.target.value)}
          onBlur={onBlurQuota}
          aria-invalid={quotaInvalid}
          aria-describedby={
            quotaInvalid
              ? 'user-quota-error user-quota-help'
              : 'user-quota-help'
          }
        />
      </Field>
      <Field
        id='user-concurrency'
        label={`并发上限 (${CONCURRENCY_MIN}–${CONCURRENCY_MAX}，0 为不限)`}
      >
        <Input
          id='user-concurrency'
          type='number'
          inputMode='numeric'
          min={CONCURRENCY_MIN}
          max={CONCURRENCY_MAX}
          step={1}
          value={concurrency}
          onChange={(e) => setConcurrency(e.target.value)}
          aria-invalid={concurrencyInvalid}
          aria-describedby='user-concurrency-hint'
        />
        <p
          id='user-concurrency-hint'
          className={cn(
            'text-xs',
            concurrencyInvalid ? 'text-destructive' : 'text-muted-foreground'
          )}
        >
          {concurrencyInvalid
            ? `请输入 ${CONCURRENCY_MIN}–${CONCURRENCY_MAX} 的整数`
            : '该用户所有 Key 同时在途的请求合计上限，0 为不限；管理员不受限。'}
        </p>
      </Field>
      <div className='flex items-center justify-between'>
        <Label htmlFor='user-enabled'>启用</Label>
        <Switch
          id='user-enabled'
          checked={enabled}
          onCheckedChange={setEnabled}
          disabled={lockSelf}
        />
      </div>
      {lockSelf ? (
        <p className='text-xs text-muted-foreground'>
          不能修改自己的角色或停用自己 ——
          保存后会立刻失去访问权限，且无法自助恢复。
        </p>
      ) : null}
    </>
  )
}
