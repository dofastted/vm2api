import { createFileRoute } from '@tanstack/react-router'
import { ImportPage } from '@/features/import'

const VALID_TABS = new Set(['onboard', 'package', 'codex', 'siwc', 'gemini'])

export const Route = createFileRoute('/_authenticated/import')({
  validateSearch: (search: Record<string, unknown>) => ({
    tab:
      typeof search.tab === 'string' && VALID_TABS.has(search.tab)
        ? (search.tab as 'onboard' | 'package' | 'codex' | 'siwc' | 'gemini')
        : undefined,
  }),
  component: ImportPage,
})
