import type { VmProxySnap } from '@/types/panel-vm'
import { Button } from '@/components/ui/button'
import {
  Popover,
  PopoverContent,
  PopoverTrigger,
} from '@/components/ui/popover'
import { proxyLabel } from '@/features/proxies/proxy-sort'

export default function ProxyPopover({
  id,
  label,
  proxyId,
  proxyTitle,
  directId,
  options,
  onOpenChange,
  onSelect,
}: {
  id: string
  label: string
  proxyId: string
  proxyTitle: string
  directId: string
  options: VmProxySnap[]
  onOpenChange: (open: boolean) => void
  onSelect: (proxyId: string) => void
}) {
  return (
    <Popover open onOpenChange={onOpenChange}>
      <PopoverTrigger asChild>
        <Button
          id={id}
          type='button'
          variant='outline'
          aria-label={label}
          className='w-full justify-start font-normal'
        >
          <span className='truncate'>{proxyTitle}</span>
        </Button>
      </PopoverTrigger>
      <PopoverContent
        align='end'
        className='grid max-h-72 gap-1 overflow-auto p-2'
      >
        <Button
          type='button'
          variant={proxyId === directId ? 'secondary' : 'ghost'}
          className='justify-start'
          onClick={() => onSelect(directId)}
        >
          直连
        </Button>
        {options.map((proxy) => (
          <Button
            key={proxy.id}
            type='button'
            variant={proxyId === proxy.id ? 'secondary' : 'ghost'}
            className='justify-start'
            onClick={() => onSelect(proxy.id || directId)}
          >
            <span className='truncate'>{proxyLabel(proxy)}</span>
          </Button>
        ))}
      </PopoverContent>
    </Popover>
  )
}
