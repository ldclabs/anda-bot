<script lang="ts">
  import { getMessage } from '$lib/i18n'
  import { extractSelectionQuote, type SelectionQuoteMatch } from '$lib/anda/chat/quotes'
  import { isMacPlatform } from '$lib/anda/composer/voice'
  import { onDestroy, onMount, tick } from 'svelte'

  let {
    containers = [],
    disabled = false,
    onQuote,
    onSideQuestion
  }: {
    containers?: readonly (HTMLElement | null | undefined)[]
    disabled?: boolean
    onQuote: (text: string) => void
    onSideQuestion: (text: string) => void
  } = $props()

  const mac = isMacPlatform()
  const quoteShortcut = mac ? '⌘L' : 'Ctrl+L'
  const sideShortcut = mac ? '⌘E' : 'Ctrl+E'
  const focusgroupAttrs = { focusgroup: 'toolbar wrap' } as Record<string, string>

  let toolbarElement = $state<HTMLDivElement | null>(null)
  let quoteText = $state('')
  let top = $state(0)
  let left = $state(0)
  let placedAbove = $state(false)
  let visible = $state(false)
  let pointerSelecting = false
  let refreshFrame = 0

  function hide() {
    visible = false
    quoteText = ''
  }

  function clearDomSelection() {
    try {
      window.getSelection()?.removeAllRanges()
    } catch {
      // Ignore selection API errors in restricted contexts.
    }
  }

  function positionToolbar(match: SelectionQuoteMatch) {
    const containerRect = match.container.getBoundingClientRect()
    const { rect } = match
    // Hide when the selected text has scrolled outside its visible viewport.
    if (rect.bottom < containerRect.top || rect.top > containerRect.bottom) {
      hide()
      return
    }

    const width = toolbarElement?.offsetWidth || 236
    const height = toolbarElement?.offsetHeight || 34
    const margin = 8
    const gap = 8

    const viewportBottom = Math.min(window.innerHeight - margin, containerRect.bottom - 4)
    const canPlaceBelow = rect.bottom + gap + height <= viewportBottom
    const canPlaceAbove = rect.top - gap - height >= Math.max(margin, containerRect.top + 4)

    let nextTop: number
    if (canPlaceBelow || !canPlaceAbove) {
      placedAbove = false
      nextTop = Math.min(rect.bottom + gap, window.innerHeight - height - margin)
    } else {
      placedAbove = true
      nextTop = Math.max(margin, rect.top - height - gap)
    }

    const minLeft = Math.max(margin, containerRect.left + margin)
    const maxLeft = Math.max(
      minLeft,
      Math.min(window.innerWidth - width - margin, containerRect.right - width - margin)
    )
    const centered = rect.left + rect.width / 2 - width / 2

    top = Math.round(nextTop)
    left = Math.round(Math.min(maxLeft, Math.max(minLeft, centered)))
  }

  function refreshSelection() {
    if (disabled || pointerSelecting) {
      if (disabled) hide()
      return
    }
    const match = extractSelectionQuote(window.getSelection(), containers)
    if (!match) {
      hide()
      return
    }
    quoteText = match.text
    const wasVisible = visible
    visible = true
    positionToolbar(match)
    if (!wasVisible) {
      void tick().then(() => {
        if (!visible) return
        const latest = extractSelectionQuote(window.getSelection(), containers)
        if (latest) positionToolbar(latest)
      })
    }
  }

  function scheduleRefresh() {
    cancelAnimationFrame(refreshFrame)
    refreshFrame = requestAnimationFrame(refreshSelection)
  }

  function triggerQuote(text = quoteText) {
    const trimmed = text.trim()
    if (!trimmed || disabled) return
    hide()
    clearDomSelection()
    onQuote(trimmed)
  }

  function triggerSideQuestion(text = quoteText) {
    const trimmed = text.trim()
    if (!trimmed || disabled) return
    hide()
    clearDomSelection()
    onSideQuestion(trimmed)
  }

  function handlePointerDown(event: PointerEvent) {
    const target = event.target as Node | null
    if (target && toolbarElement?.contains(target)) {
      return
    }
    pointerSelecting = true
    if (visible) hide()
  }

  function handlePointerUp() {
    if (!pointerSelecting) return
    pointerSelecting = false
    scheduleRefresh()
  }

  function handleSelectionChange() {
    if (pointerSelecting) return
    const sel = window.getSelection()
    if (!sel || sel.isCollapsed) {
      if (visible) hide()
      return
    }
    scheduleRefresh()
  }

  function handleKeyUp(event: KeyboardEvent) {
    if (event.shiftKey || event.key.startsWith('Arrow') || event.key === 'Home' || event.key === 'End') {
      scheduleRefresh()
    }
  }

  function handleWindowKeyDown(event: KeyboardEvent) {
    if (disabled || event.isComposing) return
    if (event.key === 'Escape' && visible) {
      hide()
      return
    }
    if (document.activeElement?.closest('input, textarea, select, [contenteditable="true"]')) {
      return
    }
    if (event.altKey || event.shiftKey) return
    const mod = mac ? event.metaKey && !event.ctrlKey : event.ctrlKey && !event.metaKey
    if (!mod) return

    const key = event.key.toLowerCase()
    if (key !== 'l' && key !== 'e') return

    const match = extractSelectionQuote(window.getSelection(), containers)
    const activeText = match?.text || quoteText
    if (!activeText) return

    event.preventDefault()
    event.stopPropagation()
    if (key === 'l') triggerQuote(activeText)
    else triggerSideQuestion(activeText)
  }

  // Roving-tabindex fallback only where native `focusgroup` is unsupported.
  let activeButtonIndex = $state(0)
  const nativeFocusgroup =
    typeof HTMLElement !== 'undefined' && 'focusGroup' in HTMLElement.prototype

  function handleToolbarKeyDown(event: KeyboardEvent) {
    if (nativeFocusgroup || !toolbarElement) return
    const buttons = Array.from(
      toolbarElement.querySelectorAll<HTMLButtonElement>('button[type="button"]')
    )
    if (buttons.length < 2) return
    const current = buttons.indexOf(document.activeElement as HTMLButtonElement)
    if (current < 0) return

    const rtl = getComputedStyle(toolbarElement).direction === 'rtl'
    let next = -1
    if (event.key === 'ArrowRight') {
      next = (current + (rtl ? -1 : 1) + buttons.length) % buttons.length
    } else if (event.key === 'ArrowLeft') {
      next = (current + (rtl ? 1 : -1) + buttons.length) % buttons.length
    } else if (event.key === 'Home') {
      next = 0
    } else if (event.key === 'End') {
      next = buttons.length - 1
    } else {
      return
    }
    event.preventDefault()
    activeButtonIndex = next
    buttons[next]?.focus()
  }

  $effect(() => {
    if (disabled) hide()
  })

  $effect(() => {
    const activeContainers = containers.filter((el): el is HTMLElement => Boolean(el))
    if (!activeContainers.length) return
    const onScroll = () => {
      if (visible) scheduleRefresh()
    }
    for (const el of activeContainers) {
      el.addEventListener('scroll', onScroll, { passive: true })
    }
    return () => {
      for (const el of activeContainers) {
        el.removeEventListener('scroll', onScroll)
      }
    }
  })

  onMount(() => {
    document.addEventListener('pointerdown', handlePointerDown, true)
    document.addEventListener('pointerup', handlePointerUp, true)
    document.addEventListener('selectionchange', handleSelectionChange)
    document.addEventListener('keyup', handleKeyUp)
    window.addEventListener('keydown', handleWindowKeyDown, true)
    window.addEventListener('resize', scheduleRefresh)
    return () => {
      document.removeEventListener('pointerdown', handlePointerDown, true)
      document.removeEventListener('pointerup', handlePointerUp, true)
      document.removeEventListener('selectionchange', handleSelectionChange)
      document.removeEventListener('keyup', handleKeyUp)
      window.removeEventListener('keydown', handleWindowKeyDown, true)
      window.removeEventListener('resize', scheduleRefresh)
    }
  })

  onDestroy(() => {
    cancelAnimationFrame(refreshFrame)
  })
</script>

{#if visible && quoteText}
  <!-- svelte-ignore a11y_interactive_supports_focus -->
  <div
    bind:this={toolbarElement}
    role="toolbar"
    aria-label={getMessage('selectionActions')}
    {...focusgroupAttrs}
    class="chat-selection-toolbar"
    class:placed-above={placedAbove}
    style:top="{top}px"
    style:left="{left}px"
    onmousedown={(event) => event.preventDefault()}
    onkeydown={handleToolbarKeyDown}
  >
    <button
      type="button"
      class="selection-action-button"
      tabindex={nativeFocusgroup ? undefined : activeButtonIndex === 0 ? 0 : -1}
      onfocus={() => (activeButtonIndex = 0)}
      onclick={() => triggerQuote()}
    >
      <span class="selection-action-label">{getMessage('quoteMessage')}</span>
      <kbd class="selection-action-key">{quoteShortcut}</kbd>
    </button>
    <span class="selection-action-sep" role="separator" aria-orientation="vertical"></span>
    <button
      type="button"
      class="selection-action-button"
      tabindex={nativeFocusgroup ? undefined : activeButtonIndex === 1 ? 0 : -1}
      onfocus={() => (activeButtonIndex = 1)}
      onclick={() => triggerSideQuestion()}
    >
      <span class="selection-action-label">{getMessage('sideQuestion')}</span>
      <kbd class="selection-action-key">{sideShortcut}</kbd>
    </button>
  </div>
{/if}

<style>
  .chat-selection-toolbar {
    position: fixed;
    z-index: 60;
    display: inline-flex;
    align-items: center;
    gap: 2px;
    padding: 3px;
    border: 1px solid var(--message-border, #e2e2e2);
    border-radius: 0.625rem;
    background: var(--message-bg, #ffffff);
    color: var(--message-text, #171717);
    box-shadow:
      0 6px 20px rgba(0, 0, 0, 0.11),
      0 1px 3px rgba(0, 0, 0, 0.06);
    user-select: none;
    max-width: calc(100vw - 16px);
  }

  .selection-action-button {
    display: inline-flex;
    align-items: center;
    gap: 0.375rem;
    min-inline-size: 28px;
    min-block-size: 28px;
    padding: 0 0.55rem;
    border: 1px solid transparent;
    border-radius: 0.4375rem;
    background: transparent;
    color: var(--message-text, #171717);
    font-size: 0.75rem;
    font-weight: 500;
    line-height: 1;
    white-space: nowrap;
  }

  .selection-action-button:focus-visible {
    outline: 2px solid var(--chat-accent, #2563eb);
    outline-offset: 1px;
  }

  .selection-action-key {
    color: var(--message-muted, #737373);
    font-family: inherit;
    font-size: 0.6875rem;
    font-weight: 500;
    letter-spacing: 0.01em;
  }

  .selection-action-sep {
    display: block;
    width: 0;
    height: 1rem;
    border-inline-start: 1px solid var(--message-border, #e5e5e5);
    flex-shrink: 0;
  }

  @media (hover: hover) {
    .selection-action-button:hover {
      background: var(--message-surface-hover, #f0f0f0);
    }
  }

  @media (pointer: coarse) {
    .selection-action-button {
      min-block-size: 36px;
      padding: 0 0.75rem;
    }
  }

  @media (prefers-reduced-motion: no-preference) {
    .chat-selection-toolbar {
      animation: selection-toolbar-in 150ms var(--anda-ease-out, cubic-bezier(0.22, 1, 0.36, 1)) both;
    }
    .selection-action-button {
      transition: background-color 120ms ease-out;
    }
  }

  @keyframes selection-toolbar-in {
    from {
      opacity: 0;
      transform: translateY(-4px) scale(0.97);
    }
  }

  .chat-selection-toolbar.placed-above {
    animation-name: selection-toolbar-in-above;
  }

  @keyframes selection-toolbar-in-above {
    from {
      opacity: 0;
      transform: translateY(4px) scale(0.97);
    }
  }

  :global(.dark) .chat-selection-toolbar {
    border-color: var(--message-border, #3a3a3a);
    background: var(--message-bg, #262626);
    box-shadow:
      0 8px 24px rgba(0, 0, 0, 0.42),
      0 1px 3px rgba(0, 0, 0, 0.25);
  }

  @media (forced-colors: active) {
    .chat-selection-toolbar {
      border-color: CanvasText;
    }
    .selection-action-button:focus-visible {
      outline-color: Highlight;
    }
    .selection-action-sep {
      border-inline-start-color: ButtonText;
    }
  }
</style>
