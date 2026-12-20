import { lazy, Suspense, type ComponentProps } from 'react'
import { Keyboard, Upload } from 'lucide-react'
import {
  authSchemeLabel,
  defaultAuthScheme,
  defaultImportKind,
  defaultImportMethod,
  IMPORT_KINDS,
  importMethodsFor,
  importSurfaceFor,
  importTypeFor,
  oauthFlavorFor,
  resolveImportMethod,
  setupTokenAuthLinkHint,
} from '@/lib/cred-type'
import { importErrorMessage } from '@/lib/import-errors'
import { WsTerminal } from '@/components/ws-terminal-lazy'
import { ConvertOauthToSetupButton } from './convert-oauth-button'
import { supportsVmTerminal } from './vm-action-permissions'

export type { CommitResult } from './credential-form'

// 导入页与 VM 页共用凭证规则和终端入口，懒加载表单无需重新拆分这些依赖。
const bindings = {
  authSchemeLabel,
  defaultAuthScheme,
  defaultImportKind,
  defaultImportMethod,
  IMPORT_KINDS,
  importMethodsFor,
  importSurfaceFor,
  importTypeFor,
  oauthFlavorFor,
  resolveImportMethod,
  setupTokenAuthLinkHint,
  importErrorMessage,
  WsTerminal,
  Keyboard,
  Upload,
}
export type CredentialBindings = typeof bindings
const CredentialForm = lazy(() =>
  import('./vm-dialog-panels').then((m) => ({ default: m.CredentialForm }))
)

export function CredentialPanel({
  showConvert = true,
  ...props
}: Omit<
  ComponentProps<typeof CredentialForm>,
  'canUseTerminal' | 'conversion' | 'bindings'
> & { showConvert?: boolean }) {
  return (
    <Suspense fallback={<p role='status'>正在加载授权方式…</p>}>
      <CredentialForm
        bindings={bindings}
        {...props}
        canUseTerminal={supportsVmTerminal(props.vm)}
        conversion={
          showConvert && (
            <ConvertOauthToSetupButton
              vm={props.vm}
              onCommitted={props.onCommitted}
            />
          )
        }
      />
    </Suspense>
  )
}
