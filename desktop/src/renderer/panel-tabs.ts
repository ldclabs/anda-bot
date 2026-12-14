import { Folder, GitCompare, Globe, SquareTerminal } from '@lucide/svelte'
import type { PanelTab } from '../shared/panels'
import type { MenuAction } from '../shared/shortcuts'
import type { GitSnapshot } from '../shared/workbench'
import type { Label } from './labels'

/** Each workbench panel's name, icon and menu command. */
export const panelInfo: Record<
  PanelTab,
  { label: Label; icon: typeof Folder; action: MenuAction }
> = {
  resources: { label: 'files', icon: Folder, action: 'panel:resources' },
  changes: { label: 'changes', icon: GitCompare, action: 'panel:changes' },
  terminal: { label: 'terminal', icon: SquareTerminal, action: 'panel:terminal' },
  browser: { label: 'browser', icon: Globe, action: 'panel:browser' }
}
/** The order the side panel offers them in. */
export const OFFERED_PANELS: readonly PanelTab[] = ['changes', 'browser', 'resources', 'terminal']

/** Lines added and removed in the chat's repository, shown beside Changes. */
export interface ChangeStats {
  additions: number
  deletions: number
}
export function changeStats(snapshot: Pick<GitSnapshot, 'stats'>): ChangeStats {
  let additions = 0
  let deletions = 0
  for (const stat of Object.values(snapshot.stats)) {
    additions += stat.additions ?? 0
    deletions += stat.deletions ?? 0
  }
  return { additions, deletions }
}
