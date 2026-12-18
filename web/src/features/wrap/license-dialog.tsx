import { useQuery } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { CragLicenseEditor } from '@/features/vm/crag-license-editor'
import { vmCragLicenseQueryOptions } from '@/features/vm/queries'

export function KernelLicenseBody({
  vm,
  onClose,
}: {
  vm: Vm
  onClose: () => void
}) {
  const license = useQuery(vmCragLicenseQueryOptions(vm.id))

  return (
    <CragLicenseEditor
      vmId={vm.id}
      data={license.data}
      loading={license.isFetching}
      loadError={license.error}
      onRefresh={() => {
        void license.refetch()
      }}
      onClose={onClose}
    />
  )
}
