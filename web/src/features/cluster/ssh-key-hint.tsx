export const SSH_KEY_HINT_LINES = [
  '私钥只保存在控制面主机的 vm2api-ssh 用户下，由其 ssh-agent 提供，面板不接收也不保存私钥。',
  '在控制面主机执行 sudo /usr/local/sbin/vm2api-ssh-key add <ID> 登记密钥别名，然后在此填写同一个 ID。',
  '把对应公钥加入 VPS 上该 SSH 用户的 ~/.ssh/authorized_keys。',
  '切勿在任何地方粘贴私钥内容。',
] as const

export function SshKeyHint() {
  return (
    <ul className='list-disc space-y-0.5 pl-4 text-xs text-muted-foreground'>
      {SSH_KEY_HINT_LINES.map((line) => (
        <li key={line}>{line}</li>
      ))}
    </ul>
  )
}
