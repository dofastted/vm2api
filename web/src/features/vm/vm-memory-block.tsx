import type { Vm } from '@/types/panel-vm'
import { VmDialog } from './vm-dialog'
import { VmMemoryBlockInner } from './vm-memory-editor'

export function VmMemoryBlock({ vm }: { vm: Vm }) {
  return <VmMemoryBlockInner vm={vm} VmDialog={VmDialog} />
}
