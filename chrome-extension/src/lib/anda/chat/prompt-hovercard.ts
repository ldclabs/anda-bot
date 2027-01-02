/**
 * Shared hovercard for rendered prompt command and `$skill` chips.
 *
 * Uses one top-layer `popover="hint"` element on `document.body` so cards are
 * never clipped by message containers (`overflow: hidden`) and long transcripts
 * keep O(1) overlay DOM nodes. Satisfies WCAG 1.4.13 (dismissible via Escape,
 * hoverable across the trigger-to-card gap, persistent while hovered or focused)
 * and never moves focus into the card on hover or focus (WCAG 3.2.1).
 */

export type PromptHoverCardKind = 'command' | 'skill' | 'quote'

export interface PromptHoverCardContent {
  kind: PromptHoverCardKind
  title?: string
  description: string
  detail?: string
  preserveWhitespace?: boolean
  openLabel?: string
  onOpen?: () => void
}

export type PromptHoverCardResolver = (
  kind: PromptHoverCardKind,
  name: string,
  trigger: HTMLElement
) => PromptHoverCardContent | null

const HOVERCARD_ID = 'anda-prompt-hovercard'
const SHOW_DELAY_MS = 160
const HIDE_DELAY_MS = 140
const SWAP_WINDOW_MS = 280
const VIEWPORT_MARGIN = 8
const OFFSET_Y = 6

const EXTERNAL_OPEN_ICON =
  '<svg viewBox="0 0 16 16" width="13" height="13" aria-hidden="true" focusable="false">' +
  '<path fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" ' +
  'd="M6.5 3H3.8A1.3 1.3 0 0 0 2.5 4.3v7.9a1.3 1.3 0 0 0 1.3 1.3h7.9a1.3 1.3 0 0 0 1.3-1.3V9.5M9.5 2.5h4v4M13.3 2.7 7.5 8.5"/>' +
  '</svg>'

let cardElement: HTMLDivElement | null = null
let activeTrigger: HTMLElement | null = null
let activeOpenHandler: (() => void) | null = null
let pointerInsideCard = false
let focusInsideCard = false
let showTimer: ReturnType<typeof setTimeout> | undefined
let hideTimer: ReturnType<typeof setTimeout> | undefined
let hiddenAt = 0
let globalListenersAttached = false

function supportsPopover(element: HTMLElement): boolean {
  return (
    typeof element.showPopover === 'function' &&
    typeof element.hidePopover === 'function'
  )
}

function isCardOpen(): boolean {
  if (!cardElement) return false
  if (cardElement.dataset.open === 'true') return true
  try {
    return cardElement.matches(':popover-open')
  } catch {
    return false
  }
}

function handleDocumentKeydown(event: KeyboardEvent) {
  if (event.key === 'Escape' && isCardOpen()) {
    hidePromptHoverCard()
  }
}

function handleWindowScroll(event: Event) {
  if (!isCardOpen()) return
  const target = event.target as Node | null
  if (target && cardElement?.contains(target)) {
    return
  }
  hidePromptHoverCard()
}

function handleWindowResize() {
  if (isCardOpen() && activeTrigger) {
    positionCard(activeTrigger)
  }
}

function attachGlobalListeners() {
  if (globalListenersAttached || typeof window === 'undefined') {
    return
  }
  globalListenersAttached = true
  document.addEventListener('keydown', handleDocumentKeydown, true)
  window.addEventListener('scroll', handleWindowScroll, { capture: true, passive: true })
  window.addEventListener('resize', handleWindowResize, { passive: true })
}

function ensureCardElement(): HTMLDivElement {
  if (cardElement && cardElement.isConnected) {
    return cardElement
  }
  attachGlobalListeners()
  const card = document.createElement('div')
  card.id = HOVERCARD_ID
  card.className = 'prompt-hovercard'
  card.setAttribute('role', 'tooltip')
  // Use setAttribute (never the IDL property directly) for Popover API compatibility.
  card.setAttribute('popover', 'hint')
  card.hidden = true

  card.addEventListener('pointerenter', () => {
    pointerInsideCard = true
    clearTimeout(hideTimer)
  })
  card.addEventListener('pointerleave', () => {
    pointerInsideCard = false
    scheduleHide()
  })
  card.addEventListener('focusin', () => {
    focusInsideCard = true
    clearTimeout(hideTimer)
  })
  card.addEventListener('focusout', (event) => {
    const next = event.relatedTarget as Node | null
    if (next && (card.contains(next) || (activeTrigger && activeTrigger.contains(next)))) {
      return
    }
    focusInsideCard = false
    scheduleHide()
  })

  document.body.append(card)
  cardElement = card
  return card
}

function renderCardContent(card: HTMLDivElement, content: PromptHoverCardContent) {
  card.dataset.kind = content.kind
  card.replaceChildren()

  activeOpenHandler = content.onOpen ?? null
  if (content.title || content.onOpen || content.detail) {
    const header = document.createElement('div')
    header.className = 'prompt-hovercard-header'

    if (content.title) {
      const title = document.createElement('span')
      title.className = 'prompt-hovercard-title'
      title.textContent = content.title
      header.append(title)
    }

    if (content.onOpen) {
      const openButton = document.createElement('button')
      openButton.type = 'button'
      openButton.className = 'prompt-hovercard-open'
      const label = content.openLabel || content.title || ''
      openButton.setAttribute('aria-label', label)
      openButton.title = label
      openButton.innerHTML = EXTERNAL_OPEN_ICON
      openButton.addEventListener('click', (event) => {
        event.preventDefault()
        event.stopPropagation()
        const handler = activeOpenHandler
        hidePromptHoverCard()
        handler?.()
      })
      header.append(openButton)
    }

    if (content.detail) {
      const detail = document.createElement('span')
      detail.className = 'prompt-hovercard-detail'
      detail.textContent = content.detail
      header.append(detail)
    }

    card.append(header)
  }

  if (content.description) {
    const body = document.createElement('p')
    body.className = content.preserveWhitespace
      ? 'prompt-hovercard-description prompt-hovercard-description-pre'
      : 'prompt-hovercard-description'
    body.textContent = content.description
    card.append(body)
  }
}

function positionCard(trigger: HTMLElement) {
  const card = cardElement
  if (!card) return
  const rect = trigger.getBoundingClientRect()
  const width = card.offsetWidth || 280
  const height = card.offsetHeight || 88
  const viewportWidth = window.innerWidth || document.documentElement.clientWidth || 800
  const viewportHeight = window.innerHeight || document.documentElement.clientHeight || 600

  let top = rect.bottom + OFFSET_Y
  let placement: 'bottom' | 'top' = 'bottom'
  if (top + height > viewportHeight - VIEWPORT_MARGIN) {
    const above = rect.top - height - OFFSET_Y
    if (above >= VIEWPORT_MARGIN || above > viewportHeight - top) {
      top = Math.max(VIEWPORT_MARGIN, above)
      placement = 'top'
    } else {
      top = Math.max(VIEWPORT_MARGIN, viewportHeight - height - VIEWPORT_MARGIN)
    }
  }

  const maxLeft = Math.max(VIEWPORT_MARGIN, viewportWidth - width - VIEWPORT_MARGIN)
  const left = Math.min(maxLeft, Math.max(VIEWPORT_MARGIN, rect.left))

  card.dataset.placement = placement
  card.style.left = `${Math.round(left)}px`
  card.style.top = `${Math.round(top)}px`
}

function showCard(trigger: HTMLElement, content: PromptHoverCardContent) {
  if (!trigger.isConnected) {
    return
  }
  const card = ensureCardElement()
  if (activeTrigger && activeTrigger !== trigger) {
    activeTrigger.removeAttribute('aria-describedby')
  }
  activeTrigger = trigger
  renderCardContent(card, content)
  card.hidden = false
  card.dataset.open = 'true'
  if (supportsPopover(card)) {
    try {
      if (!card.matches(':popover-open')) {
        card.showPopover()
      }
    } catch {
      // Fallback to positioned fixed block if top-layer promotion is unavailable.
    }
  }
  trigger.setAttribute('aria-describedby', card.id)
  positionCard(trigger)
}

export function hidePromptHoverCard(trigger?: HTMLElement) {
  clearTimeout(showTimer)
  clearTimeout(hideTimer)
  if (trigger && activeTrigger !== trigger) {
    return
  }
  if (activeTrigger) {
    activeTrigger.removeAttribute('aria-describedby')
    hiddenAt = Date.now()
  }
  activeTrigger = null
  activeOpenHandler = null
  pointerInsideCard = false
  focusInsideCard = false

  if (cardElement) {
    delete cardElement.dataset.open
    if (supportsPopover(cardElement)) {
      try {
        if (cardElement.matches(':popover-open')) {
          cardElement.hidePopover()
        }
      } catch {
        // Ignore if already hidden.
      }
    }
    cardElement.hidden = true
  }
}

function scheduleHide(trigger?: HTMLElement) {
  clearTimeout(showTimer)
  clearTimeout(hideTimer)
  hideTimer = setTimeout(() => {
    if (pointerInsideCard || focusInsideCard) {
      return
    }
    hidePromptHoverCard(trigger)
  }, HIDE_DELAY_MS)
}

function chipFromTarget(target: EventTarget | null, container: HTMLElement): HTMLElement | null {
  if (!(target instanceof Element)) return null
  const chip = target.closest<HTMLElement>('[data-prompt-kind]')
  if (!chip || !container.contains(chip)) return null
  return chip
}

function chipIdentity(chip: HTMLElement): { kind: PromptHoverCardKind; name: string } | null {
  const kind = chip.dataset.promptKind
  if (kind !== 'command' && kind !== 'skill' && kind !== 'quote') {
    return null
  }
  const name = kind === 'quote' ? chip.dataset.quoteText || '' : chip.dataset.promptName || ''
  if (!name) {
    return null
  }
  return { kind, name }
}

/**
 * Binds delegated hover and keyboard-focus hovercard triggers on `[data-prompt-kind]`
 * elements (command pills, skill pills, and quote pills) inside `container`.
 */
export function bindPromptChipHoverCard(
  container: HTMLElement,
  resolve: PromptHoverCardResolver
): () => void {
  let hoveredChip: HTMLElement | null = null

  const scheduleShow = (chip: HTMLElement, immediate = false) => {
    clearTimeout(hideTimer)
    clearTimeout(showTimer)
    const id = chipIdentity(chip)
    if (!id) return
    const content = resolve(id.kind, id.name, chip)
    if (!content) return
    const swap =
      immediate || isCardOpen() || (hiddenAt > 0 && Date.now() - hiddenAt < SWAP_WINDOW_MS)
    if (swap) {
      showCard(chip, content)
      return
    }
    showTimer = setTimeout(() => {
      const latest = resolve(id.kind, id.name, chip)
      if (latest) {
        showCard(chip, latest)
      }
    }, SHOW_DELAY_MS)
  }

  const onPointerOver = (event: PointerEvent) => {
    const chip = chipFromTarget(event.target, container)
    if (!chip || chip === hoveredChip) return
    hoveredChip = chip
    scheduleShow(chip)
  }

  const onPointerOut = (event: PointerEvent) => {
    const chip = chipFromTarget(event.target, container)
    if (!chip) return
    const next = event.relatedTarget as Node | null
    if (next && (chip.contains(next) || cardElement?.contains(next))) {
      return
    }
    if (hoveredChip === chip) {
      hoveredChip = null
    }
    scheduleHide(chip)
  }

  const onFocusIn = (event: FocusEvent) => {
    const chip = chipFromTarget(event.target, container)
    if (!chip) return
    scheduleShow(chip, true)
  }

  const onFocusOut = (event: FocusEvent) => {
    const chip = chipFromTarget(event.target, container)
    if (!chip) return
    const next = event.relatedTarget as Node | null
    if (next && (chip.contains(next) || cardElement?.contains(next))) {
      return
    }
    scheduleHide(chip)
  }

  container.addEventListener('pointerover', onPointerOver)
  container.addEventListener('pointerout', onPointerOut)
  container.addEventListener('focusin', onFocusIn)
  container.addEventListener('focusout', onFocusOut)

  return () => {
    container.removeEventListener('pointerover', onPointerOver)
    container.removeEventListener('pointerout', onPointerOut)
    container.removeEventListener('focusin', onFocusIn)
    container.removeEventListener('focusout', onFocusOut)
    if (activeTrigger && container.contains(activeTrigger)) {
      hidePromptHoverCard(activeTrigger)
    }
  }
}
