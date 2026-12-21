import { useEffect, useRef, useState } from 'react'
import { Button } from '@/components/ui/button'
import { Label } from '@/components/ui/label'
import { Textarea } from '@/components/ui/textarea'
import type { SpecDraft } from './custom-spec-model'
import {
  MAC_SPEC_IMPORT_MAX_BYTES,
  parseMacSpecImport,
  utf8Bytes,
} from './mac-spec-import-model'

/**
 * 把用户自带的 macOS 特征值（JSON）填进当前草稿。只填表单，不直接保存：
 * 保存仍走同一套字段校验与 `/api/panel/computer-specs` 后端校验。
 * 规格页按需加载本组件（只有新建 / 编辑 macOS 规格时才用到），不进路由首屏。
 *
 * `beginApply` 在开始一次导入时调用，返回本次的回写函数；父组件在这之后有任何编辑
 * （切系统、改字段）都会让它返回 false，旧结果不再覆盖新草稿。
 */
export default function MacSpecImport({
  currentName,
  beginApply,
}: {
  currentName: string
  beginApply: () => (draft: SpecDraft) => boolean
}) {
  const fileRef = useRef<HTMLInputElement>(null)
  /** 每次选文件、改文本、卸载都 +1：只有最新一次读取的结果能回写。 */
  const readSeq = useRef(0)
  const [text, setText] = useState('')
  const [error, setError] = useState('')
  const [ignored, setIgnored] = useState<string[] | null>(null)
  const [reading, setReading] = useState(false)
  useEffect(
    () => () => {
      readSeq.current++
    },
    []
  )
  const fail = (message: string) => {
    setError(message)
    setIgnored(null)
  }
  const apply = (raw: string, commit: (draft: SpecDraft) => boolean) => {
    const res = parseMacSpecImport(raw, currentName)
    if (!res.ok) return fail(res.error)
    if (!commit(res.draft))
      return fail('读取期间表单已被修改，未覆盖当前草稿；如仍需导入请重新选择')
    setError('')
    setIgnored(res.ignored)
  }
  const readFile = (file: File) => {
    const seq = ++readSeq.current
    const commit = beginApply()
    setError('')
    setIgnored(null)
    if (file.size > MAC_SPEC_IMPORT_MAX_BYTES)
      return fail('内容超过 64 KiB 上限')
    setReading(true)
    file.text().then(
      (raw) => {
        if (seq !== readSeq.current) return
        setReading(false)
        setText(raw)
        apply(raw, commit)
      },
      () => {
        if (seq !== readSeq.current) return
        setReading(false)
        fail('文件读取失败，请重新选择')
      }
    )
  }
  return (
    <fieldset className='space-y-2 rounded-md border border-dashed p-3'>
      <legend className='px-1 text-xs font-medium text-muted-foreground'>
        导入 macOS 特征值（可选）
      </legend>
      <p className='text-xs text-muted-foreground'>
        粘贴一台 Mac 的公开规格 JSON（本页保存格式，或 kin-computer --spec-file
        格式），填入下方表单后照常校验、保存。序列号、UUID、MAC
        后三字节等个人设备标识不会导入，每槽独立随机派生。
      </p>
      <Label htmlFor='custom-spec-import' className='sr-only'>
        macOS 特征值 JSON
      </Label>
      <Textarea
        id='custom-spec-import'
        className='h-24 font-mono text-xs'
        spellCheck={false}
        placeholder='{"model_identifier": "Mac14,2", "chip_brand": "Apple M2", …}'
        value={text}
        onChange={(e) => {
          readSeq.current++
          setReading(false)
          setText(e.target.value)
          setError('')
          setIgnored(null)
        }}
        {...(error
          ? {
              'aria-invalid': true,
              'aria-describedby': 'custom-spec-import-error',
            }
          : {})}
      />
      <div className='flex flex-wrap items-center gap-2'>
        <input
          ref={fileRef}
          type='file'
          accept='application/json,.json'
          className='hidden'
          onChange={(e) => {
            const file = e.target.files?.[0]
            e.target.value = ''
            if (file) readFile(file)
          }}
        />
        <Button
          type='button'
          size='sm'
          variant='outline'
          onClick={() => fileRef.current?.click()}
        >
          选择文件
        </Button>
        <Button
          type='button'
          size='sm'
          variant='outline'
          disabled={!text.trim() || reading}
          onClick={() => {
            readSeq.current++
            setReading(false)
            if (utf8Bytes(text) > MAC_SPEC_IMPORT_MAX_BYTES)
              return fail('内容超过 64 KiB 上限')
            apply(text, beginApply())
          }}
        >
          填入表单
        </Button>
        {error ? (
          <span
            id='custom-spec-import-error'
            role='alert'
            className='text-xs text-[color:var(--status-bad)]'
          >
            {error}
          </span>
        ) : reading ? (
          <span role='status' className='text-xs text-muted-foreground'>
            正在读取文件…
          </span>
        ) : ignored ? (
          <span role='status' className='text-xs text-muted-foreground'>
            已填入表单，核对后保存
          </span>
        ) : null}
      </div>
      {ignored?.length ? (
        <p
          role='note'
          data-testid='custom-spec-import-ignored'
          className='text-xs break-words text-[color:var(--status-caution)]'
        >
          未导入 {ignored.length} 个字段（不在规格白名单或取值不支持，含序列号 /
          UUID 等个人设备标识）：{ignored.join('、')}
        </p>
      ) : null}
    </fieldset>
  )
}
