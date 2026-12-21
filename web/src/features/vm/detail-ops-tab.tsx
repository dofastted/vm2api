import { isCodexVm } from '@/lib/vm-kind'
import { TabsContent } from '@/components/ui/tabs'
import { isActiveVmPointer } from '@/features/vm/active-vm'
import { NodeChip } from '@/features/vm/node-chip'
import { VmOwnerAdminCard } from '@/features/vm/vm-owner-admin-card'
import { VmShellCard } from '@/features/vm/vm-shell-card'
import { VmOpsContent, type VmOpsProps } from './detail-maintenance'
import { VmDialog } from './vm-dialog'
import { shellBindings } from './vm-shell-bindings'

export { KernelRepairChoices } from './detail-maintenance'

type VmOpsTabProps = VmOpsProps & { onRefresh: () => void }

export function VmOpsTab(props: VmOpsTabProps) {
  return (
    <TabsContent value='ops' className='space-y-3 pt-4'>
      <VmOpsPanel {...props} />
    </TabsContent>
  )
}

export function VmOpsPanel(
  props: VmOpsTabProps & {
    showOwnerCard?: boolean
    showShellCard?: boolean
  }
) {
  const { vm, showOwnerCard = true, showShellCard = true } = props
  return (
    <VmOpsContent
      VmDialog={VmDialog}
      {...props}
      active={isActiveVmPointer(vm)}
      node={<NodeChip nodeId={vm.node_id} className='text-[11px]' />}
      owner={showOwnerCard ? <VmOwnerAdminCard vm={vm} /> : null}
      shell={
        showShellCard && !isCodexVm(vm) ? (
          <VmShellCard {...shellBindings} vm={vm} onChanged={props.onRefresh} />
        ) : null
      }
    />
  )
}
