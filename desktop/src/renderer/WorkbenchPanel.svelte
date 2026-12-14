<script lang="ts">
  /**
   * A pane of workbench panels, tiled with the chat on the canvas or in a
   * window of its own. Its header is a tab strip: a tab shows its panel, is
   * dragged to another place on the canvas, and closes; `+` adds another.
   * The header's end says where the pane sits, fills the canvas with it, and,
   * on the pane in the canvas's top corner, shows or puts away the side panel.
   */
  import { Maximize2, Minimize2, X } from '@lucide/svelte'
  import { normalizeUiLanguage } from '$lib/i18n'
  import type { ChatAttachment } from '$lib/anda/client/types'
  import type { PanelHost } from './panel-host'
  import type { FileRequest, PanelEdge, PanelTab } from '../shared/panels'
  import { shortcutLabel } from '../shared/shortcuts'
  import type { Label } from './labels'
  import { tip } from './tooltip'
  import { panelInfo, type ChangeStats } from './panel-tabs'
  import TerminalPanel from './TerminalPanel.svelte'
  import GitPanel from './GitPanel.svelte'
  import BrowserPanel from './BrowserPanel.svelte'
  import FilesPanel from './FilesPanel.svelte'
  import PanelAddMenu from './PanelAddMenu.svelte'
  import PanelLayoutMenu from './PanelLayoutMenu.svelte'
  import SidePanelToggle from './SidePanelToggle.svelte'

  let {
    client,
    t,
    tab,
    tabs = [tab],
    dark,
    resources,
    sessionFiles,
    fileRequest,
    changeFocus,
    edge,
    detached = false,
    filled = false,
    stats = null,
    sidePanel = null,
    onSelect,
    onMove,
    onReturn,
    onFill,
    onDetach,
    onDragStart,
    onCloseTab,
    onAdd,
    onOpenAddMenu
  }: {
    client: PanelHost
    t: (key: Label) => string
    /** The panel shown. */
    tab: PanelTab
    /** The tab strip, `tab` among them. */
    tabs?: PanelTab[]
    dark: boolean
    resources: ChatAttachment[]
    sessionFiles: string[]
    fileRequest: FileRequest | null
    changeFocus: { id: number; path: string } | null
    /** The canvas edge the pane runs along, if any. */
    edge: PanelEdge | null
    /** In a window of its own, which closes it. */
    detached?: boolean
    filled?: boolean
    /** The repository's line counts, for the `+` menu's Changes. */
    stats?: ChangeStats | null
    /** The side panel's toggle, on the pane in the canvas's top corner at the end. */
    sidePanel?: { open: boolean; onToggle: () => void } | null
    onSelect?: (tab: PanelTab) => void
    onMove: (edge: PanelEdge) => void
    onReturn?: () => void
    onFill?: (filled: boolean) => void
    onDetach?: () => void
    /** A tab, or the grab bar for the one shown, starts dragging it to another place. */
    onDragStart?: (event: PointerEvent, tab: PanelTab) => void
    onCloseTab?: (tab: PanelTab) => void
    onAdd?: (tab: PanelTab) => void
    onOpenAddMenu?: () => void
  } = $props()

  const rtl = $derived(normalizeUiLanguage(client.preferences.language) === 'ar')

  let terminal = $state<TerminalPanel | null>(null)
  let browser = $state<BrowserPanel | null>(null)

  /** ⌘F: the open panel's find bar. */
  export function find() {
    if (tab === 'terminal') terminal?.toggleFind()
    else if (tab === 'browser') browser?.toggleFind()
  }
</script>

<header class="panel-header">
  <!-- The grab bar and the tabs move panels; the layout menu does it from the keyboard. -->
  {#if onDragStart}<!-- svelte-ignore a11y_no_static_element_interactions -->
    <span
      class="panel-grip"
      aria-hidden="true"
      onpointerdown={(event) => onDragStart(event, tab)}
      use:tip={t('dragPanel')}
    ></span>{/if}
  <div class="panel-tabs" role="tablist">
    {#each tabs as item (item)}
      {@const info = panelInfo[item]}
      <div class="panel-tab" class:active={item === tab} class:draggable={Boolean(onDragStart)}>
        <button
          role="tab"
          aria-selected={item === tab}
          onclick={() => item !== tab && onSelect?.(item)}
          onpointerdown={(event) => onDragStart?.(event, item)}
          ><info.icon size={14} /><span>{t(info.label)}</span></button
        >{#if onCloseTab}<button
            class="panel-tab-close"
            aria-label="{t('close')} {t(info.label)}"
            use:tip={t('close')}
            onclick={() => onCloseTab(item)}><X size={13} /></button
          >{/if}
      </div>
    {/each}
    {#if onAdd}<PanelAddMenu
        {t}
        platform={client.platform}
        {stats}
        onOpenMenu={onOpenAddMenu}
        {onAdd}
      />{/if}
  </div>
  <div class="panel-actions">
    {#if onFill}<button
        class="icon-button"
        aria-label={t(filled ? 'restorePanel' : 'maximizePanel')}
        aria-pressed={filled}
        use:tip={t(filled ? 'restorePanel' : 'maximizePanel')}
        onclick={() => onFill(!filled)}
        >{#if filled}<Minimize2 size={15} />{:else}<Maximize2 size={15} />{/if}</button
      >{/if}
    <PanelLayoutMenu {t} {edge} {rtl} {detached} {onMove} {onReturn} {onDetach} />
    {#if sidePanel}<SidePanelToggle
        {t}
        {rtl}
        open={sidePanel.open}
        shortcut={shortcutLabel('toggle-panels', client.platform)}
        onToggle={sidePanel.onToggle}
      />{/if}
  </div>
</header>
{#if tab === 'browser'}
  {#key client.activeSource}<BrowserPanel
      bind:this={browser}
      source={client.activeSource}
      language={client.preferences.language}
    />{/key}
{:else if tab === 'terminal' || tab === 'changes'}
  {#if client.workspace}{#key client.workspace}
      {#if tab === 'terminal'}<TerminalPanel
          bind:this={terminal}
          workspace={client.workspace}
          language={client.preferences.language}
          {dark}
        />{:else}<GitPanel {client} workspace={client.workspace} {sessionFiles} focus={changeFocus} />{/if}
    {/key}{:else}<p class="workbench-empty">
      {t('chooseProject')}
    </p>{/if}
{:else}<FilesPanel {client} {t} {resources} {fileRequest} />{/if}
