<script lang="ts">
  /** A panel as the side panel offers it: icon, name, the repository's line counts for Changes, and its keys. */
  import type { PanelTab } from '../shared/panels'
  import { shortcutLabel } from '../shared/shortcuts'
  import type { Label } from './labels'
  import { panelInfo, type ChangeStats } from './panel-tabs'

  let {
    t,
    tab,
    platform,
    stats = null
  }: {
    t: (key: Label) => string
    tab: PanelTab
    platform: string
    stats?: ChangeStats | null
  } = $props()
  const info = $derived(panelInfo[tab])
  const keys = $derived(shortcutLabel(info.action, platform))
  const count = (value: number) => value.toLocaleString()
</script>

<info.icon size={16} /><span class="panel-entry-name">
  {t(info.label)}
</span>{#if tab === 'changes' && stats && (stats.additions || stats.deletions)}<span
    class="line-stats"
  >
    <ins>+{count(stats.additions)}</ins><del>−{count(stats.deletions)}</del>
  </span>{/if}{#if keys}<kbd class="panel-entry-keys">{keys}</kbd>{/if}
