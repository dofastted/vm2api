import { useEffect, useState } from 'react'
import type { JsonDrafts } from './slot-drafts'

export type { JsonDrafts }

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
  account: string,
  baseline: string | undefined,
  source: string
) {
  const [draft, setCurrent] = useState(() => drafts.get(id))
  const expired =
    draft === 'expired' ||
    Boolean(
      draft &&
      (draft.account !== account ||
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
