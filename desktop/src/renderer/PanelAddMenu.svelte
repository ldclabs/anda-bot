<script lang="ts">
  /** The tab strip's `+`: another panel, as a tab of this pane, or brought forward where it is open. */
  import { DropdownMenu } from 'bits-ui'
  import { Plus } from '@lucide/svelte'
  import type { PanelTab } from '../shared/panels'
  import type { Label } from './labels'
  import PanelEntry from './PanelEntry.svelte'
  import { OFFERED_PANELS, panelInfo, type ChangeStats } from './panel-tabs'
  import { tip } from './tooltip'

  let {
    t,
    platform,
    stats,
    onOpenMenu,
    onAdd
  }: {
    t: (key: Label) => string
    platform: string
    stats: ChangeStats | null
    /** The menu opened: a chance to count the repository's changes. */
    onOpenMenu?: () => void
    onAdd: (tab: PanelTab) => void
  } = $props()
</script>

<DropdownMenu.Root onOpenChange={(open) => open && onOpenMenu?.()}>
  <DropdownMenu.Trigger>
    {#snippet child({ props })}
      <button
        {...props}
        class="icon-button panel-add"
        aria-label={t('addPanel')}
        use:tip={t('addPanel')}
      >
        <Plus size={16} />
      </button>
    {/snippet}
  </DropdownMenu.Trigger>
  <DropdownMenu.Portal>
    <DropdownMenu.Content
      class="panel-add-menu"
      data-slot="dropdown-menu-content"
      align="start"
      sideOffset={6}
    >
      {#each OFFERED_PANELS as tab (tab)}
        <DropdownMenu.Item class="panel-entry" onSelect={() => onAdd(tab)}>
          {#snippet child({ props })}
            <div {...props} aria-label={t(panelInfo[tab].label)}>
              <PanelEntry {t} {tab} {platform} {stats} />
            </div>
          {/snippet}
        </DropdownMenu.Item>
      {/each}
    </DropdownMenu.Content>
  </DropdownMenu.Portal>
</DropdownMenu.Root>
