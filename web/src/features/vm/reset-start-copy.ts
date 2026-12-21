export const VM_RESET_CHOICES: {
  value: 'keep' | 'traits'
  title: string
  detail: string
}[] = [
  {
    value: 'keep',
    title: '保留原数据重建',
    detail: '留下凭证、指纹、主机名和统计，只换容器里的服务。',
  },
  {
    value: 'traits',
    title: '重建新特征',
    detail: '清掉凭证和家目录，重新生成主机名、machine-id 和设备特征。',
  },
]

export function resetNotice(
  mode: 'keep' | 'traits',
  id: string | undefined,
  data: unknown
) {
  const failed =
    !!data &&
    typeof data === 'object' &&
    (data as { runtime?: { ok?: boolean } }).runtime?.ok === false
  const rebuilt = mode === 'keep' ? '已保留原数据重建' : '已按新特征重建'
  return {
    level: failed ? 'warning' : 'success',
    message: failed
      ? '槽位已重建，但启动失败，当前已停止'
      : id
        ? `${rebuilt} ${id}`
        : rebuilt,
  } as const
}
