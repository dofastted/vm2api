import { ShieldCheck, ShieldHalf } from 'lucide-react'
import type { WebExtension } from '../types'
import { VIEWER_ROLES, viewerViews } from './roles'
import { ViewerSummary } from './viewer-summary'

/**
 * AFO 前端扩展：只读客户角色、只读客户管理页、槽位生命周期页。
 * 页面组件由路由壳直接引用，这里不导入，避免 registry → 页面 → 主干的循环初始化。
 * 只读客户没有提供 `capabilities`，按主干 fail-closed 取值（只读、不显示节点、不能导出）。
 */
const afo: WebExtension = {
  id: 'afo',
  roles: VIEWER_ROLES,
  normalizeViews: (_, views) => viewerViews(views),
  views: [
    { id: 'gemini-audit', route: '/gemini-audit' },
    { id: 'slots', route: '/slot-lifecycle' },
  ],
  nav: [
    {
      group: '监控',
      item: { title: '只读客户', url: '/gemini-audit', icon: ShieldCheck },
    },
    {
      group: '资源',
      item: { title: '槽位生命周期', url: '/slot-lifecycle', icon: ShieldHalf },
    },
  ],
  slots: { vmSummary: ViewerSummary },
}

export default afo
