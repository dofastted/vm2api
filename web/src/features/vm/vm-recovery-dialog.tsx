import { lazy } from 'react'
import { VmDialog, type VmDialogProps } from './vm-dialog'
import { firstFailingCheck, firstRecoverFailure } from './vm-recovery-types'

const VmRecoveryPanel = lazy(() =>
  import('./vm-dialog-panels').then((m) => ({ default: m.VmRecoveryPanel }))
)

export function VmRecoveryDialog(props: VmDialogProps) {
  return (
    <VmDialog {...props} title='恢复服务'>
      <VmRecoveryPanel
        firstFailingCheck={firstFailingCheck}
        firstRecoverFailure={firstRecoverFailure}
        key={props.vm.id}
        vm={props.vm}
      />
    </VmDialog>
  )
}
