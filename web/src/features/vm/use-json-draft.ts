import { useEffect, useState } from 'react'
import type { SlotAccount } from './queries'
import type { JsonDrafts } from './slot-drafts'

export type { JsonDrafts }

// 仅跳过后端每次生成的导出时间。其他同名业务字段、提交和下载原文都保留。
export function exportBaseline(
  data: Record<string, unknown> | undefined,
  kind: 'credential' | 'package'
) {
  if (!data) return undefined
  const credential =
    kind === 'package'
      ? (data.credential as Record<string, unknown> | undefined)
      : data
  return JSON.stringify(data, function (key, value) {
    if (
      key === 'exported_at' &&
      (this === credential?.export || (kind === 'package' && this === data))
    )
      return undefined
    return value
  })
}

// 换号会卸载整个编辑器与提交按钮，外层对话框仍在。让确认框关闭时选择还焦目标。
export function editorReturnFocus(button: HTMLButtonElement) {
  const dialog = button.closest<HTMLElement>('[role="dialog"]')
  return {
    get current() {
      return button.isConnected && !button.disabled ? button : dialog
    },
  }
}

export function useJsonDraft(
  drafts: JsonDrafts,
  id: string,
  account: SlotAccount,
  baseline: string | undefined,
  source: string
) {
  const [draft, setCurrent] = useState(() => drafts.get(id))
  const expired =
    draft === 'expired' ||
    Boolean(
      draft &&
      (draft.account.key !== account.key ||
        (baseline !== undefined && draft.baseline !== baseline))
    )
  useEffect(() => {
    if (expired) {
      drafts.set(id, 'expired')
      setCurrent('expired')
    }
  }, [expired, drafts, id])

  function setDraft(text: string | null) {
    if (text === null) {
      drafts.delete(id)
      setCurrent(undefined)
    } else if (baseline !== undefined) {
      const next = { account, baseline, text }
      drafts.set(id, next)
      setCurrent(next)
    }
  }
  return {
    text:
      draft && draft !== 'expired' && !expired && baseline !== undefined
        ? draft.text
        : source,
    expired,
    setDraft,
  }
}
