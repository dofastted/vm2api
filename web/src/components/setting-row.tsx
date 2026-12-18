import {
  Children,
  Fragment,
  cloneElement,
  isValidElement,
  useId,
  type ReactElement,
  type ReactNode,
} from 'react'
import { Label } from '@/components/ui/label'

const NATIVE_CONTROL_TAGS = new Set(['input', 'select', 'textarea', 'button'])

function isLabelableControl(element: ReactElement) {
  if (element.type === Fragment) return false
  if (typeof element.type === 'string') {
    return NATIVE_CONTROL_TAGS.has(element.type)
  }
  return (
    (element.type as { settingRowControl?: boolean }).settingRowControl !==
    false
  )
}

/** 通用的「标签 + 说明 / 右侧控件」表单行，适用于 `divide-y` 容器。 */
export function SettingRow({
  label,
  desc,
  htmlFor,
  id,
  children,
}: {
  label: string
  desc?: ReactNode
  htmlFor?: string
  id?: string
  children: ReactNode
}) {
  const generatedId = useId()
  const onlyChild =
    Children.count(children) === 1 && isValidElement<{ id?: string }>(children)
      ? children
      : null
  const childId = onlyChild?.props.id
  const canInjectId = onlyChild !== null && isLabelableControl(onlyChild)

  let resolvedFor: string | undefined
  let renderedChildren = children
  if (htmlFor) {
    resolvedFor = htmlFor
  } else if (childId) {
    resolvedFor = childId
  } else if (canInjectId && onlyChild) {
    resolvedFor = id ?? generatedId
    renderedChildren = cloneElement(onlyChild, { id: resolvedFor })
  }

  return (
    <div className='flex flex-wrap items-center justify-between gap-x-6 gap-y-2 py-3 first:pt-0 last:pb-0'>
      <div className='min-w-32 flex-1 space-y-0.5'>
        <Label htmlFor={resolvedFor}>{label}</Label>
        {desc ? <p className='text-xs text-muted-foreground'>{desc}</p> : null}
      </div>
      <div className='ms-auto shrink-0'>{renderedChildren}</div>
    </div>
  )
}
