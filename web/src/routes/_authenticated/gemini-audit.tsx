import { createFileRoute } from '@tanstack/react-router'
import { GeminiAuditPage } from '@/extensions/afo/gemini-audit'

export const Route = createFileRoute('/_authenticated/gemini-audit')({
  component: GeminiAuditPage,
})
