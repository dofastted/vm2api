import { useState } from 'react'
import { Tabs, TabsList, TabsTrigger } from '@/components/ui/tabs'
import { PageHeader } from '@/components/page-header'
import { ArchivedTab } from './archived-tab'
import { ReconcileTab } from './reconcile-tab'
import { SlotsTab } from './slots-tab'

export function SlotLifecyclePage() {
  const [tab, setTab] = useState<'slots' | 'archived' | 'reconcile'>('slots')
  return (
    <PageHeader
      title='槽位生命周期'
      description='隔离、早复核、自愈、退役归档与对账'
      fluid
    >
      <Tabs value={tab} onValueChange={(v) => setTab(v as never)}>
        <TabsList className='mb-4'>
          <TabsTrigger value='slots'>槽位</TabsTrigger>
          <TabsTrigger value='archived'>已归档</TabsTrigger>
          <TabsTrigger value='reconcile'>对账</TabsTrigger>
        </TabsList>
      </Tabs>
      {tab === 'slots' ? <SlotsTab /> : null}
      {tab === 'archived' ? <ArchivedTab /> : null}
      {tab === 'reconcile' ? <ReconcileTab /> : null}
    </PageHeader>
  )
}
