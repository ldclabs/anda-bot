<script lang="ts">
  /**
   * Where a workbench panel sits: along an edge of the canvas, or in a window
   * of its own. A panel in its own window goes back into the canvas from here.
   * Panels also move by dragging their tab onto another pane.
   */
  import { DropdownMenu } from 'bits-ui'
  import {
    AppWindow,
    PanelBottom,
    PanelLeft,
    PanelRight,
    PanelTop,
    PanelsTopLeft,
    PictureInPicture2
  } from '@lucide/svelte'
  import { isPanelEdge, type PanelEdge } from '../shared/panels'
  import type { Label } from './labels'
  import { tip } from './tooltip'

  let {
    t,
    edge,
    rtl,
    detached = false,
    onMove,
    onReturn,
    onDetach
  }: {
    t: (key: Label) => string
    /** The canvas edge the panel runs along, if any. */
    edge: PanelEdge | null
    /** Right to left: the canvas starts on the right. */
    rtl: boolean
    detached?: boolean
    /** Along that edge of the canvas; from its own window, back in the main window. */
    onMove: (edge: PanelEdge) => void
    /** From its own window: back into the canvas where panels open. */
    onReturn?: () => void
    onDetach?: () => void
  } = $props()

  // Edges are in reading order; icons and names say which side of the screen.
  const left = { label: 'dockLeft' as const, icon: PanelLeft }
  const right = { label: 'dockRight' as const, icon: PanelRight }
  const edges: { id: PanelEdge; label: Label; icon: typeof PanelLeft }[] = $derived([
    { id: 'start', ...(rtl ? right : left) },
    { id: 'end', ...(rtl ? left : right) },
    { id: 'top', label: 'dockTop', icon: PanelTop },
    { id: 'bottom', label: 'dockBottom', icon: PanelBottom }
  ])
  // Not the edge's own icon: the side panel's toggle beside it looks like the right one.
  const Trigger = $derived(detached ? AppWindow : PanelsTopLeft)
</script>

<DropdownMenu.Root>
  <DropdownMenu.Trigger>
    {#snippet child({ props })}
      <button
        {...props}
        class="icon-button"
        aria-label={t('panelLayout')}
        use:tip={t('panelLayout')}><Trigger size={15} /></button
      >
    {/snippet}
  </DropdownMenu.Trigger>
  <DropdownMenu.Portal>
    <DropdownMenu.Content
      class="panel-layout-menu"
      data-slot="dropdown-menu-content"
      align="end"
      sideOffset={6}
    >
      <DropdownMenu.Group>
        <DropdownMenu.GroupHeading class="panel-layout-heading"
          >{t(detached ? 'dockInMain' : 'movePanel')}</DropdownMenu.GroupHeading
        >
        <DropdownMenu.RadioGroup
          class="panel-layout-choices"
          value={detached ? '' : (edge ?? '')}
          onValueChange={(value) => {
            if (isPanelEdge(value)) onMove(value)
          }}
        >
          {#each edges as item (item.id)}
            <DropdownMenu.RadioItem value={item.id}>
              {#snippet child({ props })}
                <div {...props} aria-label={t(item.label)} use:tip={t(item.label)}>
                  <item.icon size={16} />
                </div>
              {/snippet}
            </DropdownMenu.RadioItem>
          {/each}
        </DropdownMenu.RadioGroup>
      </DropdownMenu.Group>
      <DropdownMenu.Separator />
      {#if detached && onReturn}
        <DropdownMenu.Item class="panel-layout-command" onSelect={onReturn}
          ><PictureInPicture2 size={15} />{t('returnToMain')}</DropdownMenu.Item
        >
      {:else if onDetach}
        <DropdownMenu.Item class="panel-layout-command" onSelect={onDetach}
          ><AppWindow size={15} />{t('openInWindow')}</DropdownMenu.Item
        >
      {/if}
    </DropdownMenu.Content>
  </DropdownMenu.Portal>
</DropdownMenu.Root>
