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
const CONTROL_ROLES = new Set([
  'button',
  'checkbox',
  'combobox',
  'listbox',
  'radio',
  'searchbox',
  'slider',
  'spinbutton',
  'switch',
  'textbox',
])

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

function canReuseChildId(
  element: ReactElement<{ id?: string; role?: string }>
) {
  if (isLabelableControl(element)) return true
  return (
    typeof element.type === 'string' &&
    typeof element.props.role === 'string' &&
    CONTROL_ROLES.has(element.props.role)
  )
}

function findSelectTriggerId(node: ReactNode): string | undefined {
  for (const child of Children.toArray(node)) {
    if (!isValidElement<{ id?: string; children?: ReactNode }>(child)) continue
    if ((child.type as { isSelectTrigger?: boolean }).isSelectTrigger) {
      return child.props.id
    }
    const nested = findSelectTriggerId(child.props.children)
    if (nested) return nested
  }
  return undefined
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
    Children.count(children) === 1 &&
    isValidElement<{ id?: string; role?: string; children?: ReactNode }>(
      children
    )
      ? children
      : null
  const childId = onlyChild?.props.id
  const canInjectId = onlyChild !== null && isLabelableControl(onlyChild)
  const selectTriggerId =
    onlyChild !== null &&
    (onlyChild.type as { isSelectRoot?: boolean }).isSelectRoot
      ? findSelectTriggerId(onlyChild.props.children)
      : undefined

  let resolvedFor: string | undefined
  let renderedChildren = children
  if (htmlFor) {
    resolvedFor = htmlFor
  } else if (selectTriggerId) {
    resolvedFor = selectTriggerId
  } else if (childId && onlyChild && canReuseChildId(onlyChild)) {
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
