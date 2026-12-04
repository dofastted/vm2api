import { useEffect, useState } from 'react'
import { useMutation } from '@tanstack/react-query'
import type {
  K8sApiCluster,
  K8sClusterInput,
  K8sClusterMode,
  K8sGateProbeResult,
} from '@/types/panel-cluster'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Tabs, TabsList, TabsTrigger } from '@/components/ui/tabs'
import { jsonBody } from '@/features/cluster/queries'

type Form = {
  id: string
  label: string
  mode: K8sClusterMode
  namespace: string
  serviceDomain: string
  gateAddress: string
  gatePort: string
  gateCertSha256: string
  gateAdminToken: string
  gateDispatchToken: string
  inClusterApiUrl: string
}

const EMPTY: Form = {
  id: '',
  label: '',
  mode: 'external_gate',
  namespace: 'vm2api',
  serviceDomain: 'cluster.local',
  gateAddress: '',
  gatePort: '7791',
  gateCertSha256: '',
  gateAdminToken: '',
  gateDispatchToken: '',
  inClusterApiUrl: '',
}

export function JoinK8sDialog({
  open,
  onOpenChange,
  onJoined,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  onJoined: (cluster: K8sApiCluster) => void
}) {
  const [form, setForm] = useState<Form>(EMPTY)
  const [probeInfo, setProbeInfo] = useState<K8sGateProbeResult | null>(null)

  useEffect(() => {
    if (!open) {
      setForm(EMPTY)
      setProbeInfo(null)
    }
  }, [open])

  const set = <K extends keyof Form>(key: K, value: Form[K]) => {
    setForm((prev) => ({ ...prev, [key]: value }))
  }

  const probe = useMutation({
    mutationFn: () =>
      api<K8sGateProbeResult>(
        '/api/panel/cluster/k8s/probe',
        jsonBody(
          form.mode === 'external_gate'
            ? {
                mode: 'external_gate',
                gate_address: form.gateAddress.trim(),
                gate_port: Number(form.gatePort) || 7791,
              }
            : {
                mode: 'in_cluster',
                namespace: form.namespace.trim() || 'vm2api',
                in_cluster_api_url: form.inClusterApiUrl.trim() || undefined,
              }
        )
      ),
    onSuccess: (data) => {
      setProbeInfo(data)
      if (data.cert_sha256) {
        set('gateCertSha256', data.cert_sha256)
        toast.success('已读取 Gate 证书指纹，请核对后保存')
      } else {
        toast.success('本集群 API 连通正常')
      }
    },
    onError: (err) => toast.error(err.message),
  })

  const create = useMutation({
    mutationFn: () => {
      const payload: K8sClusterInput = {
        ...(form.id.trim() ? { id: form.id.trim() } : {}),
        label: form.label.trim(),
        mode: form.mode,
        namespace: form.namespace.trim() || 'vm2api',
        service_domain: form.serviceDomain.trim() || 'cluster.local',
      }
      if (form.mode === 'external_gate') {
        payload.gate_address = form.gateAddress.trim()
        payload.gate_port = Number(form.gatePort) || 7791
        payload.gate_cert_sha256 = form.gateCertSha256.trim()
        payload.gate_admin_token = form.gateAdminToken.trim()
        payload.gate_dispatch_token = form.gateDispatchToken.trim()
      } else if (form.inClusterApiUrl.trim()) {
        payload.in_cluster_api_url = form.inClusterApiUrl.trim()
      }
      return api<K8sApiCluster>('/api/panel/cluster/k8s', jsonBody(payload))
    },
    onSuccess: (cluster) => {
      toast.success(`已接入 K8S 集群 ${cluster.label}`)
      onJoined(cluster)
      onOpenChange(false)
    },
    onError: (err) => toast.error(err.message),
  })

  const canSubmit =
    Boolean(form.label.trim()) &&
    (form.mode === 'in_cluster' ||
      (Boolean(form.gateAddress.trim()) &&
        Boolean(form.gateCertSha256.trim()) &&
        form.gateAdminToken.trim().length >= 32 &&
        form.gateDispatchToken.trim().length >= 32 &&
        form.gateAdminToken.trim() !== form.gateDispatchToken.trim()))

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className='max-w-lg'>
        <DialogHeader>
          <DialogTitle>接入 Kubernetes 集群</DialogTitle>
          <DialogDescription>
            本集群通过命名空间级 ServiceAccount 与 Headless TCP
            直连；外部集群通过钉选 TLS 1.3 证书的 kin-k8s-gate
            单入口接入，编排凭证与推理凭证严格分离。
          </DialogDescription>
        </DialogHeader>

        <div className='space-y-3 py-1'>
          <Tabs
            value={form.mode}
            onValueChange={(v) => {
              set('mode', v as K8sClusterMode)
              setProbeInfo(null)
            }}
          >
            <TabsList className='grid w-full grid-cols-2'>
              <TabsTrigger value='external_gate'>外部集群（Gate）</TabsTrigger>
              <TabsTrigger value='in_cluster'>本集群（In-Cluster）</TabsTrigger>
            </TabsList>
          </Tabs>

          <div className='grid grid-cols-2 gap-3'>
            <div className='space-y-1'>
              <Label htmlFor='k8s-label'>集群名称</Label>
              <Input
                id='k8s-label'
                placeholder='例如：美西 K8S-A'
                value={form.label}
                onChange={(e) => set('label', e.target.value)}
              />
            </div>
            <div className='space-y-1'>
              <Label htmlFor='k8s-id'>集群 ID（可选）</Label>
              <Input
                id='k8s-id'
                placeholder='例如：k8s-us-1'
                value={form.id}
                onChange={(e) => set('id', e.target.value)}
              />
            </div>
          </div>

          <div className='grid grid-cols-2 gap-3'>
            <div className='space-y-1'>
              <Label htmlFor='k8s-ns'>受管命名空间</Label>
              <Input
                id='k8s-ns'
                value={form.namespace}
                onChange={(e) => set('namespace', e.target.value)}
              />
            </div>
            <div className='space-y-1'>
              <Label htmlFor='k8s-domain'>Service 域名</Label>
              <Input
                id='k8s-domain'
                value={form.serviceDomain}
                onChange={(e) => set('serviceDomain', e.target.value)}
              />
            </div>
          </div>

          {form.mode === 'external_gate' ? (
            <>
              <div className='grid grid-cols-3 gap-3'>
                <div className='col-span-2 space-y-1'>
                  <Label htmlFor='k8s-gate-addr'>Gate 地址（IP 或域名）</Label>
                  <Input
                    id='k8s-gate-addr'
                    placeholder='203.0.113.10'
                    value={form.gateAddress}
                    onChange={(e) => set('gateAddress', e.target.value)}
                  />
                </div>
                <div className='space-y-1'>
                  <Label htmlFor='k8s-gate-port'>端口</Label>
                  <Input
                    id='k8s-gate-port'
                    value={form.gatePort}
                    onChange={(e) => set('gatePort', e.target.value)}
                  />
                </div>
              </div>

              <div className='space-y-1'>
                <div className='flex items-center justify-between'>
                  <Label htmlFor='k8s-cert-pin'>
                    Gate TLS 证书 SHA-256 指纹
                  </Label>
                  <Button
                    type='button'
                    variant='outline'
                    size='sm'
                    disabled={!form.gateAddress.trim() || probe.isPending}
                    onClick={() => probe.mutate()}
                  >
                    {probe.isPending ? '探测中…' : '探测证书指纹'}
                  </Button>
                </div>
                <Input
                  id='k8s-cert-pin'
                  className='font-mono text-xs'
                  placeholder='64 位十六进制 SHA-256 指纹'
                  value={form.gateCertSha256}
                  onChange={(e) => set('gateCertSha256', e.target.value)}
                />
                {probeInfo?.valid_to ? (
                  <p className='text-[11px] text-muted-foreground'>
                    证书有效期至 {probeInfo.valid_to}（探测未发送任何凭证）
                  </p>
                ) : null}
              </div>

              <div className='space-y-1'>
                <Label htmlFor='k8s-admin-tok'>
                  编排管理 Token（≥32 字符，仅用于 /v1/k8s/*）
                </Label>
                <Input
                  id='k8s-admin-tok'
                  type='password'
                  autoComplete='new-password'
                  value={form.gateAdminToken}
                  onChange={(e) => set('gateAdminToken', e.target.value)}
                />
              </div>

              <div className='space-y-1'>
                <Label htmlFor='k8s-dispatch-tok'>
                  推理派发 Token（≥32 字符，须与管理 Token 不同）
                </Label>
                <Input
                  id='k8s-dispatch-tok'
                  type='password'
                  autoComplete='new-password'
                  value={form.gateDispatchToken}
                  onChange={(e) => set('gateDispatchToken', e.target.value)}
                />
              </div>
            </>
          ) : (
            <div className='space-y-1'>
              <div className='flex items-center justify-between'>
                <Label htmlFor='k8s-api-url'>
                  API Server 地址（留空自动读集群环境）
                </Label>
                <Button
                  type='button'
                  variant='outline'
                  size='sm'
                  disabled={probe.isPending}
                  onClick={() => probe.mutate()}
                >
                  {probe.isPending ? '探测中…' : '测试连通'}
                </Button>
              </div>
              <Input
                id='k8s-api-url'
                placeholder='https://kubernetes.default.svc:443'
                value={form.inClusterApiUrl}
                onChange={(e) => set('inClusterApiUrl', e.target.value)}
              />
            </div>
          )}
        </div>

        <DialogFooter>
          <Button variant='outline' onClick={() => onOpenChange(false)}>
            取消
          </Button>
          <Button
            disabled={!canSubmit || create.isPending}
            onClick={() => create.mutate()}
          >
            {create.isPending ? '接入中…' : '确认接入'}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
