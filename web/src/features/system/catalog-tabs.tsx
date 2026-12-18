import type { ReactNode } from 'react'
import { SlidingTabs } from './sliding-tabs'

export type CatalogTabItem = {
  id: string
  tabId: string
  label: string
}

export default function CatalogTrackTabs({
  ariaLabel,
  panelIdPrefix,
  value,
  onValueChange,
  tabs,
  renderContent,
}: {
  ariaLabel: string
  panelIdPrefix: string
  value: string
  onValueChange: (value: string) => void
  tabs: CatalogTabItem[]
  renderContent: () => ReactNode
}) {
  const active = tabs.find((tab) => tab.id === value) ?? tabs[0]
  return (
    <div className='space-y-4'>
      <SlidingTabs
        ariaLabel={ariaLabel}
        value={value}
        onChange={onValueChange}
        className='flex w-fit flex-wrap justify-start rounded-lg bg-muted/35 p-0.5 text-[11px]'
        items={tabs.map((tab) => ({
          value: tab.id,
          label: tab.label,
          tabId: tab.tabId,
          controlsId: `${panelIdPrefix}-${tab.id}`,
        }))}
      />
      <div
        role='tabpanel'
        id={`${panelIdPrefix}-${value}`}
        aria-labelledby={active?.tabId}
        className='divide-y divide-border/60 overflow-hidden rounded-xl border border-border/70 bg-card'
      >
        {renderContent()}
      </div>
    </div>
  )
}
