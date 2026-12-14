<script lang="ts">
  /**
   * Shows and puts away the side panel. It sits in the canvas's top corner at
   * the end, on whichever pane is there, so it stays in one place on screen.
   */
  import { PanelLeft, PanelRight } from '@lucide/svelte'
  import type { Label } from './labels'
  import { tip } from './tooltip'

  let {
    t,
    open,
    rtl,
    shortcut,
    onToggle
  }: {
    t: (key: Label) => string
    open: boolean
    rtl: boolean
    shortcut: string
    onToggle: () => void
  } = $props()
  const Icon = $derived(rtl ? PanelLeft : PanelRight)
</script>

<button
  class="icon-button side-panel-toggle"
  class:pressed={open}
  aria-label={t('sidePanel')}
  aria-pressed={open}
  use:tip={{ text: t('sidePanel'), shortcut }}
  onclick={onToggle}
>
  <Icon size={17} />
</button>
