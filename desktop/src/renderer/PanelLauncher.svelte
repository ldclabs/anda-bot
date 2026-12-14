<script lang="ts">
  /** The side panel with nothing in it: the panels it can show, as in Claude Code. */
  import type { PanelTab } from '../shared/panels'
  import { shortcutLabel } from '../shared/shortcuts'
  import type { Label } from './labels'
  import PanelEntry from './PanelEntry.svelte'
  import { OFFERED_PANELS, panelInfo, type ChangeStats } from './panel-tabs'

  let {
    t,
    platform,
    stats,
    onOpen
  }: {
    t: (key: Label) => string
    platform: string
    stats: ChangeStats | null
    onOpen: (tab: PanelTab) => void
  } = $props()
</script>

<div class="panel-launcher">
  <div class="panel-launcher-list">
    {#each OFFERED_PANELS as tab (tab)}<button
        class="panel-entry"
        aria-label={t(panelInfo[tab].label)}
        aria-keyshortcuts={shortcutLabel(panelInfo[tab].action, platform) || undefined}
        onclick={() => onOpen(tab)}
      >
        <PanelEntry {t} {tab} {platform} {stats} />
      </button>{/each}
  </div>
</div>
