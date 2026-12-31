import type {
  ComputerPillBridge,
  ComputerPillDock,
  ComputerPillView,
  IslandPendingAction,
  IslandSessionItem,
  IslandSessionPhase
} from '../shared/computer'
import { computerPillCopy } from '../shared/computer-pill-i18n'

declare global {
  interface Window {
    andaPill?: ComputerPillBridge
  }
}

// Matches `main` vertical padding in computer-pill.html (`floating`: 10 + 14 = 24, `notch`: 0 + 2 = 2).
const FLOATING_PAD_Y = 24
const NOTCH_PAD_Y = 2
const HOVER_OPEN_DELAY_MS = 260
const HOVER_CLOSE_DELAY_MS = 420

/** Electron's `CommandOrControl+Shift+Escape`, as the keyboard spells it. */
function hotkeyLabel(accelerator: string): string {
  return accelerator
    .replace(/CommandOrControl|CmdOrCtrl/, navigator.platform.startsWith('Mac') ? 'Cmd' : 'Ctrl')
    .replace('Escape', 'Esc')
}

function formatModelName(raw?: string): string {
  if (!raw) return ''
  const trimmed = raw.trim()
  if (trimmed.startsWith('chatgpt:')) {
    const parts = trimmed.split(':')
    return parts.slice(2).join(':') || trimmed
  }
  const slash = trimmed.lastIndexOf('/')
  return slash >= 0 ? trimmed.slice(slash + 1) : trimmed
}

function formatElapsed(startedAtMs: number, nowMs: number): string {
  if (!startedAtMs || startedAtMs <= 0) return '<1m'
  const sec = Math.max(0, Math.floor((nowMs - startedAtMs) / 1000))
  if (sec < 60) return '<1m'
  const min = Math.floor(sec / 60)
  if (min < 60) return `${min}m`
  const hr = Math.floor(min / 60)
  return `${hr}h`
}

function formatTokens(tokens: number): string {
  if (!tokens || tokens <= 0) return ''
  if (tokens >= 1_000_000) return `${(tokens / 1_000_000).toFixed(1)}M tok`
  if (tokens >= 1_000) return `${(tokens / 1_000).toFixed(1)}K tok`
  return `${tokens} tok`
}

const pill = document.getElementById('pill') as HTMLElement
const dragHandle = document.getElementById('drag-handle') as HTMLButtonElement
const headerOrb = document.getElementById('header-orb') as HTMLElement
const titleEl = document.getElementById('pill-title') as HTMLElement
const subtitleEl = document.getElementById('pill-subtitle') as HTMLElement
const actionsEl = document.getElementById('pill-actions') as HTMLElement
const bodyEl = document.getElementById('pill-body') as HTMLElement
const liveEl = document.getElementById('live-status') as HTMLElement

const bridge = window.andaPill
let currentState: ComputerPillView | null = null
let currentCopy = computerPillCopy('en')
let liveClearTimer: number | undefined
let elapsedTimer: number | undefined
let hoverOpenTimer: number | undefined
let hoverCloseTimer: number | undefined
let openedByHover = false
let resizeFrame: number | undefined
let lastReportedResizeKey = ''
let mousePassthrough: boolean | null = null
const pendingActionIds = new Set<string>()
const dockOrder: ComputerPillDock[] = ['top-center', 'top-right', 'top-left', 'bottom-center']
let dockIndex = 0

function announce(message: string): void {
  liveEl.textContent = message
  window.clearTimeout(liveClearTimer)
  liveClearTimer = window.setTimeout(() => {
    liveEl.textContent = ''
  }, 1000)
}

function makeSvg(pathData: string, size = 14): SVGSVGElement {
  const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg')
  svg.setAttribute('width', String(size))
  svg.setAttribute('height', String(size))
  svg.setAttribute('viewBox', '0 0 24 24')
  svg.setAttribute('fill', 'none')
  svg.setAttribute('aria-hidden', 'true')
  const path = document.createElementNS('http://www.w3.org/2000/svg', 'path')
  path.setAttribute('d', pathData)
  path.setAttribute('fill', 'currentColor')
  svg.appendChild(path)
  return svg
}

function makeContextRing(percent: number): SVGSVGElement {
  const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg')
  svg.setAttribute('viewBox', '0 0 16 16')
  svg.setAttribute('class', 'context-ring')
  svg.setAttribute('aria-hidden', 'true')

  const track = document.createElementNS('http://www.w3.org/2000/svg', 'circle')
  track.setAttribute('cx', '8')
  track.setAttribute('cy', '8')
  track.setAttribute('r', '5.5')
  track.setAttribute('fill', 'none')
  track.setAttribute('stroke', 'rgba(255,255,255,0.2)')
  track.setAttribute('stroke-width', '2')

  const fill = document.createElementNS('http://www.w3.org/2000/svg', 'circle')
  const circ = 2 * Math.PI * 5.5
  const clamped = Math.max(0, Math.min(100, percent))
  fill.setAttribute('cx', '8')
  fill.setAttribute('cy', '8')
  fill.setAttribute('r', '5.5')
  fill.setAttribute('fill', 'none')
  fill.setAttribute('stroke', clamped >= 85 ? '#f59e0b' : '#38bdf8')
  fill.setAttribute('stroke-width', '2')
  fill.setAttribute('stroke-linecap', 'round')
  fill.setAttribute('stroke-dasharray', `${((clamped / 100) * circ).toFixed(2)} ${circ.toFixed(2)}`)

  svg.append(track, fill)
  return svg
}

function iconButton(
  label: string,
  svgPath: string,
  className: string,
  onClick: (event: MouseEvent) => void,
  tooltip?: string,
  size = 14
): HTMLButtonElement {
  const btn = document.createElement('button')
  btn.type = 'button'
  btn.className = className
  btn.setAttribute('aria-label', label)
  if (tooltip) btn.title = tooltip
  btn.appendChild(makeSvg(svgPath, size))
  btn.addEventListener('click', onClick)
  return btn
}

const EXPAND_SVG =
  'M14 4h6v6h-2V7.41l-5.29 5.3-1.42-1.42L16.59 6H14V4ZM5 7h5v2H7v8h8v-3h2v5H5V7Z'
const STOP_SVG = 'M7 7h10v10H7V7Z'
const PIN_SVG =
  'M16 12V4h1V2H7v2h1v8l-2 2v2h5.2v6h1.6v-6H18v-2l-2-2Z'
const CHEVRON_UP_SVG = 'M7.41 15.41 12 10.83l4.59 4.58L18 14l-6-6-6 6 1.41 1.41Z'
const REFRESH_SVG =
  'M17.65 6.35A7.958 7.958 0 0 0 12 4a8 8 0 1 0 7.75 10h-2.1A6 6 0 1 1 12 6c1.66 0 3.14.69 4.22 1.78L13 11h7V4l-2.35 2.35Z'
const SETTINGS_SVG =
  'M19.14 12.94c.04-.31.06-.63.06-.94s-.02-.63-.06-.94l2.03-1.58a.5.5 0 0 0 .12-.64l-1.92-3.32a.5.5 0 0 0-.6-.22l-2.39.96a7.1 7.1 0 0 0-1.62-.94l-.36-2.54a.49.49 0 0 0-.49-.42h-3.84a.49.49 0 0 0-.49.42l-.36 2.54c-.58.23-1.12.54-1.62.94l-2.39-.96a.5.5 0 0 0-.6.22L2.71 8.84a.5.5 0 0 0 .12.64l2.03 1.58c-.04.31-.06.63-.06.94s.02.63.06.94l-2.03 1.58a.5.5 0 0 0-.12.64l1.92 3.32a.5.5 0 0 0 .6.22l2.39-.96c.5.4 1.04.71 1.62.94l.36 2.54c.05.24.25.42.49.42h3.84c.24 0 .44-.18.49-.42l.36-2.54c.58-.23 1.12-.54 1.62-.94l2.39.96a.5.5 0 0 0 .6-.22l1.92-3.32a.5.5 0 0 0-.12-.64l-2.03-1.58ZM12 15.6A3.6 3.6 0 1 1 12 8.4a3.6 3.6 0 0 1 0 7.2Z'
const DOCK_TOP_SVG = 'M4 4h16v3H4V4Zm3 6h10a3 3 0 0 1 3 3v3a3 3 0 0 1-3 3H7a3 3 0 0 1-3-3v-3a3 3 0 0 1 3-3Z'
const DETACH_SVG = 'M5 9h14a3 3 0 0 1 3 3v2a3 3 0 0 1-3 3H5a3 3 0 0 1-3-3v-2a3 3 0 0 1 3-3Z'

let shownActions = ''

function phaseTone(phase: IslandSessionPhase): 'working' | 'thinking' | 'warning' {
  if (phase === 'thinking') return 'thinking'
  if (phase === 'waiting_approval') return 'warning'
  return 'working'
}

function phaseLabel(phase: IslandSessionPhase): string {
  if (phase === 'thinking') return currentCopy.thinking
  if (phase === 'waiting_approval') return currentCopy.waitingApproval
  return currentCopy.working
}

function totalPendingApprovals(state: ComputerPillView | null): number {
  if (!state?.sessions) return 0
  return state.sessions.reduce((sum, s) => sum + (s.pendingActions?.length ?? 0), 0)
}

function clearHoverTimers(): void {
  window.clearTimeout(hoverOpenTimer)
  window.clearTimeout(hoverCloseTimer)
  hoverOpenTimer = undefined
  hoverCloseTimer = undefined
}

/**
 * Header right-side controls. Kept stable across step updates so clicking Stop
 * never drops between pointerdown and pointerup.
 */
function renderActions(state: ComputerPillView, hotkey: string): void {
  const presentation = state.presentation ?? 'floating'
  const sessions = state.sessions ?? []
  const pendingTotal = totalPendingApprovals(state)
  const drawer = Boolean(state.drawerExpanded)
  const ended = state.mode === 'handoff' || state.mode === 'completed'
  const key = [
    state.mode,
    presentation,
    drawer,
    Boolean(state.pinned),
    sessions.length,
    pendingTotal,
    currentCopy.locale,
    hotkey
  ].join('|')
  if (key === shownActions) return
  shownActions = key

  actionsEl.replaceChildren()

  if (drawer && (state.mode === 'sessions' || state.mode === 'executing')) {
    const nextPres = presentation === 'notch' ? 'floating' : 'notch'
    const presLabel = presentation === 'notch' ? currentCopy.detachToPill : currentCopy.snapToNotch
    actionsEl.appendChild(
      iconButton(
        presLabel,
        presentation === 'notch' ? DETACH_SVG : DOCK_TOP_SVG,
        'icon-btn',
        () => {
          void bridge?.invoke({ action: 'set_presentation', presentation: nextPres })
          announce(nextPres === 'notch' ? currentCopy.snappedToNotch : currentCopy.detachedToPill)
        },
        presLabel,
        13
      )
    )
    const pinLabel = state.pinned ? currentCopy.unpinDrawer : currentCopy.pinDrawer
    actionsEl.appendChild(
      iconButton(
        pinLabel,
        PIN_SVG,
        state.pinned ? 'icon-btn active' : 'icon-btn',
        () => {
          openedByHover = false
          void bridge?.invoke({ action: 'toggle_pin' })
        },
        pinLabel,
        13
      )
    )
    actionsEl.appendChild(
      iconButton(
        currentCopy.collapseDrawer,
        CHEVRON_UP_SVG,
        'icon-btn',
        () => {
          openedByHover = false
          clearHoverTimers()
          void bridge?.invoke({ action: 'toggle_drawer', expanded: false, source: 'click' })
        },
        currentCopy.collapseDrawer,
        15
      )
    )
    return
  }

  if (state.mode === 'sessions') {
    const countSpan = document.createElement('span')
    countSpan.className = pendingTotal > 0 ? 'wing-count pending' : 'wing-count'
    countSpan.textContent =
      pendingTotal > 0 ? currentCopy.pendingCount(pendingTotal) : currentCopy.sessionsCount(sessions.length)
    actionsEl.appendChild(countSpan)
    return
  }

  if (ended) {
    const expandBtn = document.createElement('button')
    expandBtn.type = 'button'
    expandBtn.className = 'text-pill-btn'
    expandBtn.textContent = currentCopy.openAnda
    expandBtn.addEventListener('click', () => void bridge?.invoke({ action: 'expand_main' }))
    actionsEl.appendChild(expandBtn)
    return
  }

  if (presentation === 'floating') {
    actionsEl.appendChild(
      iconButton(
        currentCopy.expand,
        EXPAND_SVG,
        'icon-btn',
        () => void bridge?.invoke({ action: 'expand_main' }),
        currentCopy.expand
      )
    )
  }
  actionsEl.appendChild(
    iconButton(
      `${currentCopy.stop} (${hotkey})`,
      STOP_SVG,
      'icon-btn stop',
      () => void bridge?.invoke({ action: 'stop' }),
      `${currentCopy.stop} · ${hotkey}`
    )
  )
}

function renderSessionDrawer(state: ComputerPillView): void {
  const sessions = state.sessions ?? []
  const nowMs = Date.now()
  const list = document.createElement('div')
  list.className = 'session-list'

  if (sessions.length === 0) {
    const empty = document.createElement('div')
    empty.className = 'empty-sessions'
    empty.textContent = currentCopy.noActiveSessions
    list.appendChild(empty)
  } else {
    for (const item of sessions) {
      const entry = document.createElement('div')
      entry.className = 'session-entry'
      entry.appendChild(buildSessionCard(item, nowMs))
      for (const action of item.pendingActions ?? []) {
        entry.appendChild(buildPendingActionCard(item, action))
      }
      list.appendChild(entry)
    }
  }
  bodyEl.appendChild(list)

  const footer = document.createElement('div')
  footer.className = 'drawer-footer'

  const left = document.createElement('span')
  left.textContent = currentCopy.sessionsCount(sessions.length)

  const right = document.createElement('div')
  right.className = 'drawer-footer-right'

  const thinkingCount = sessions.filter((s) => s.phase === 'thinking').length
  const workingCount = sessions.filter(
    (s) => s.phase === 'working' || s.phase === 'computer_use'
  ).length
  const approvalCount = sessions.filter((s) => s.phase === 'waiting_approval').length
  const parts: string[] = []
  if (thinkingCount > 0) parts.push(`${thinkingCount} ${currentCopy.thinking}`)
  if (workingCount > 0) parts.push(`${workingCount} ${currentCopy.working}`)
  if (approvalCount > 0) parts.push(`${approvalCount} ${currentCopy.waitingApproval}`)
  if (parts.length > 0) {
    const summary = document.createElement('span')
    summary.className = 'phase-summary'
    summary.textContent = parts.join(' · ')
    right.appendChild(summary)
  }

  right.appendChild(
    iconButton(
      currentCopy.refresh,
      REFRESH_SVG,
      'icon-btn',
      () => void bridge?.invoke({ action: 'refresh_sessions' }),
      currentCopy.refresh,
      13
    )
  )
  right.appendChild(
    iconButton(
      currentCopy.expand,
      EXPAND_SVG,
      'icon-btn',
      () => void bridge?.invoke({ action: 'expand_main' }),
      currentCopy.expand,
      13
    )
  )
  right.appendChild(
    iconButton(
      currentCopy.settings,
      SETTINGS_SVG,
      'icon-btn',
      () => void bridge?.invoke({ action: 'open_settings' }),
      currentCopy.settings,
      13
    )
  )

  footer.append(left, right)
  bodyEl.appendChild(footer)
}

function buildSessionCard(item: IslandSessionItem, nowMs: number): HTMLElement {
  const card = document.createElement('div')
  card.className = 'session-card'
  card.dataset.phase = item.phase
  card.setAttribute('role', 'button')
  card.setAttribute('tabindex', '0')
  card.setAttribute('aria-label', `${item.title} — ${currentCopy.openSession}`)

  const openSession = () => {
    void bridge?.invoke({
      action: 'focus_session',
      source: item.source,
      conversationId: item.conversationId
    })
  }
  card.addEventListener('click', openSession)
  card.addEventListener('keydown', (event) => {
    if (event.key === 'Enter' || event.key === ' ') {
      event.preventDefault()
      openSession()
    }
  })

  const orb = document.createElement('span')
  orb.className = 'orb'
  orb.dataset.tone = phaseTone(item.phase)
  orb.setAttribute('aria-hidden', 'true')

  const mainCol = document.createElement('div')
  mainCol.className = 'session-main'
  const title = document.createElement('div')
  title.className = 'session-title'
  title.textContent = item.title
  const sub = document.createElement('div')
  sub.className = 'session-sub'
  const phase = phaseLabel(item.phase)
  sub.textContent = item.detail ? `${phase} · ${item.detail}` : phase
  mainCol.append(title, sub)

  const metaCol = document.createElement('div')
  metaCol.className = 'session-meta'

  const topRow = document.createElement('div')
  topRow.className = 'meta-row'
  const modelText = formatModelName(item.model)
  if (modelText) {
    const modelSpan = document.createElement('span')
    modelSpan.textContent = modelText
    topRow.appendChild(modelSpan)
    const sep = document.createElement('span')
    sep.className = 'meta-sep'
    sep.textContent = '|'
    topRow.appendChild(sep)
  }
  const elapsed = document.createElement('span')
  elapsed.dataset.startedAt = String(item.startedAtMs)
  elapsed.textContent = formatElapsed(item.startedAtMs, nowMs)
  topRow.appendChild(elapsed)
  metaCol.appendChild(topRow)

  const bottomRow = document.createElement('div')
  bottomRow.className = 'meta-row'
  if (item.contextWindow > 0 && item.contextTokens > 0) {
    const pct = Math.min(100, Math.round((item.contextTokens / item.contextWindow) * 100))
    const ctxSpan = document.createElement('span')
    ctxSpan.append(makeContextRing(pct), document.createTextNode(` ${pct}%`))
    bottomRow.appendChild(ctxSpan)
  }
  const tokStr = formatTokens(item.totalTokens)
  if (tokStr) {
    if (bottomRow.childElementCount > 0) {
      const sep = document.createElement('span')
      sep.className = 'meta-sep'
      sep.textContent = '|'
      bottomRow.appendChild(sep)
    }
    const tokSpan = document.createElement('span')
    tokSpan.textContent = tokStr
    bottomRow.appendChild(tokSpan)
  }
  const stopBtn = iconButton(
    currentCopy.stopSession,
    STOP_SVG,
    'session-stop-btn',
    (event) => {
      event.stopPropagation()
      void bridge?.invoke({ action: 'stop_session', sessionId: item.sessionId })
    },
    currentCopy.stopSession,
    11
  )
  bottomRow.appendChild(stopBtn)
  metaCol.appendChild(bottomRow)

  card.append(orb, mainCol, metaCol)
  return card
}

function buildPendingActionCard(
  session: IslandSessionItem,
  action: IslandPendingAction
): HTMLElement {
  const box = document.createElement('div')
  box.className = 'action-card'
  if (pendingActionIds.has(action.actionId)) {
    box.setAttribute('aria-busy', 'true')
  }

  const title = document.createElement('div')
  title.className = 'action-title'
  title.textContent = action.title || currentCopy.waitingApproval
  box.appendChild(title)

  if (action.summary) {
    const summary = document.createElement('p')
    summary.className = 'action-summary'
    summary.textContent = action.summary
    box.appendChild(summary)
  }

  if (action.command) {
    const cmd = document.createElement('pre')
    cmd.className = 'action-cmd'
    cmd.textContent = action.command
    box.appendChild(cmd)
  }

  const submitAction = (payload: {
    approve?: boolean
    remember?: boolean
    choiceId?: string
  }) => {
    if (pendingActionIds.has(action.actionId)) return
    pendingActionIds.add(action.actionId)
    box.setAttribute('aria-busy', 'true')
    void bridge?.invoke({
      action: 'respond_action',
      actionId: action.actionId,
      conversationId: action.conversationId,
      ...payload
    })
  }

  if (action.kind === 'choice' && action.choices && action.choices.length > 0) {
    const choicesWrap = document.createElement('div')
    choicesWrap.className = 'action-choice-list'
    for (const opt of action.choices) {
      const btn = document.createElement('button')
      btn.type = 'button'
      btn.className = opt.requiresInput ? 'action-btn' : 'action-btn primary'
      btn.textContent = opt.requiresInput ? `${opt.label} · ${currentCopy.answerInChat}` : opt.label
      if (opt.description) btn.title = opt.description
      btn.addEventListener('click', (event) => {
        event.stopPropagation()
        if (opt.requiresInput) {
          void bridge?.invoke({
            action: 'focus_session',
            source: session.source,
            conversationId: session.conversationId
          })
          return
        }
        submitAction({ choiceId: opt.id })
      })
      choicesWrap.appendChild(btn)
    }
    box.appendChild(choicesWrap)
    return box
  }

  const btns = document.createElement('div')
  btns.className = 'action-buttons'

  const denyBtn = document.createElement('button')
  denyBtn.type = 'button'
  denyBtn.className = 'action-btn danger'
  denyBtn.textContent = action.denyLabel || currentCopy.deny
  denyBtn.addEventListener('click', (event) => {
    event.stopPropagation()
    submitAction({ approve: false })
  })
  btns.appendChild(denyBtn)

  if (action.rememberLabel) {
    const remBtn = document.createElement('button')
    remBtn.type = 'button'
    remBtn.className = 'action-btn'
    remBtn.textContent = action.rememberLabel || currentCopy.alwaysAllow
    remBtn.addEventListener('click', (event) => {
      event.stopPropagation()
      submitAction({ approve: true, remember: true })
    })
    btns.appendChild(remBtn)
  }

  const approveBtn = document.createElement('button')
  approveBtn.type = 'button'
  approveBtn.className = 'action-btn primary'
  approveBtn.textContent = action.approveLabel || currentCopy.approve
  approveBtn.addEventListener('click', (event) => {
    event.stopPropagation()
    submitAction({ approve: true })
  })
  btns.appendChild(approveBtn)

  box.appendChild(btns)
  return box
}

function scheduleCardResize(): void {
  if (resizeFrame !== undefined) window.cancelAnimationFrame(resizeFrame)
  resizeFrame = window.requestAnimationFrame(() => {
    resizeFrame = undefined
    if (dragging || !currentState) return
    const isPrompt =
      (currentState.mode === 'lease_prompt' || currentState.mode === 'confirming') &&
      Boolean(currentState.promptId)
    const isDrawer =
      Boolean(currentState.drawerExpanded) &&
      (currentState.mode === 'sessions' || currentState.mode === 'executing')
    if (!isPrompt && !isDrawer) return

    const detailEl = bodyEl.querySelector<HTMLElement>('.detail')
    const listEl = bodyEl.querySelector<HTMLElement>('.session-list')
    const pillOverflow = Math.max(0, pill.scrollHeight - pill.clientHeight)
    const detailOverflow = detailEl
      ? Math.max(0, detailEl.scrollHeight - detailEl.clientHeight)
      : 0
    const listOverflow = listEl ? Math.max(0, listEl.scrollHeight - listEl.clientHeight) : 0
    const padY = currentState.presentation === 'notch' ? NOTCH_PAD_Y : FLOATING_PAD_Y
    const naturalHeight =
      pill.getBoundingClientRect().height + pillOverflow + detailOverflow + listOverflow
    const height = Math.ceil(naturalHeight) + padY
    const key = isPrompt
      ? `prompt:${currentState.promptId}:${height}`
      : `drawer:${currentState.presentation}:${(currentState.sessions ?? []).length}:${totalPendingApprovals(currentState)}:${height}`
    if (height <= 0 || key === lastReportedResizeKey) return
    lastReportedResizeKey = key
    if (isPrompt && currentState.promptId) {
      void bridge?.invoke({ action: 'resize', promptId: currentState.promptId, height })
    } else if (isDrawer) {
      void bridge?.invoke({ action: 'resize', drawer: true, height })
    }
  })
}

function syncElapsedTicker(active: boolean): void {
  if (active && elapsedTimer === undefined) {
    elapsedTimer = window.setInterval(() => {
      const now = Date.now()
      for (const el of bodyEl.querySelectorAll<HTMLElement>('[data-started-at]')) {
        const started = Number(el.dataset.startedAt)
        if (started > 0) el.textContent = formatElapsed(started, now)
      }
    }, 5_000)
  } else if (!active && elapsedTimer !== undefined) {
    window.clearInterval(elapsedTimer)
    elapsedTimer = undefined
  }
}

function render(state: ComputerPillView): void {
  currentState = state
  currentCopy = computerPillCopy(state.language)
  // Prune resolved action IDs so future approvals are never left busy.
  const liveIds = new Set<string>()
  for (const s of state.sessions ?? []) {
    for (const a of s.pendingActions ?? []) liveIds.add(a.actionId)
  }
  for (const id of [...pendingActionIds]) {
    if (!liveIds.has(id)) pendingActionIds.delete(id)
  }
  if (!state.drawerExpanded) {
    openedByHover = false
  }
  const hotkey = hotkeyLabel(state.hotkey)
  const presentation = state.presentation ?? 'floating'
  const notchWidth = presentation === 'notch' ? Math.max(0, state.notchWidth ?? 0) : 0
  const notchHeight = presentation === 'notch' ? Math.max(36, state.notchHeight ?? 36) : 36
  const drawer = Boolean(state.drawerExpanded) && (state.mode === 'sessions' || state.mode === 'executing')
  const isPrompt = state.mode === 'lease_prompt' || state.mode === 'confirming'
  const expanded = isPrompt || drawer

  document.documentElement.lang = currentCopy.langTag
  document.documentElement.dir = currentCopy.dir
  document.documentElement.dataset.theme = state.theme
  document.documentElement.dataset.presentation = presentation
  document.documentElement.dataset.mode = state.mode
  document.documentElement.dataset.hasNotch = notchWidth > 0 ? 'true' : 'false'
  document.documentElement.style.setProperty('--notch-width', `${notchWidth}px`)
  document.documentElement.style.setProperty('--notch-height', `${notchHeight}px`)

  dragHandle.setAttribute('aria-label', currentCopy.dragHandle)
  dragHandle.setAttribute('aria-expanded', expanded ? 'true' : 'false')

  pill.classList.toggle('expanded', expanded)
  pill.dataset.mode = state.mode
  pill.dataset.accent = state.accent
  pill.dataset.presentation = presentation
  pill.dataset.snapping = state.snappingPreview ? 'true' : 'false'

  const primarySession = state.sessions?.[0]
  headerOrb.dataset.tone =
    state.mode === 'sessions' && primarySession
      ? phaseTone(primarySession.phase)
      : state.accent === 'warning'
        ? 'warning'
        : state.accent === 'foreground'
          ? 'working'
          : 'thinking'

  if (drawer && state.mode === 'sessions') {
    const sessions = state.sessions ?? []
    const pendingTotal = totalPendingApprovals(state)
    const workingCount = sessions.filter(
      (s) => s.phase === 'working' || s.phase === 'computer_use'
    ).length
    titleEl.textContent =
      pendingTotal > 0
        ? currentCopy.pendingCount(pendingTotal)
        : workingCount > 0
          ? `${workingCount} ${currentCopy.working}`
          : currentCopy.sessionsCount(sessions.length)
    subtitleEl.textContent = ''
  } else {
    titleEl.textContent = state.title
    subtitleEl.textContent = state.subtitle
  }

  renderActions(state, hotkey)

  bodyEl.replaceChildren()
  syncElapsedTicker(drawer && (state.sessions?.length ?? 0) > 0)

  if (!expanded) {
    bodyEl.hidden = true
    lastReportedResizeKey = ''
    return
  }

  bodyEl.hidden = false

  if (drawer) {
    renderSessionDrawer(state)
    scheduleCardResize()
    return
  }

  if (state.detail) {
    const detail = document.createElement('p')
    detail.className = 'detail'
    detail.textContent = state.detail
    bodyEl.appendChild(detail)
  }

  if (state.preview) {
    const preview = document.createElement('pre')
    preview.className = 'preview'
    preview.textContent = state.preview
    bodyEl.appendChild(preview)
  }

  const promptId = state.promptId
  if (state.mode === 'lease_prompt' && promptId && state.leaseOptions) {
    const list = document.createElement('div')
    list.className = 'window-list'
    for (const option of state.leaseOptions) {
      const btn = document.createElement('button')
      btn.type = 'button'
      btn.className = option.index === 1 ? 'window-btn recommended' : 'window-btn'
      const label = document.createElement('span')
      label.className = 'window-btn-label'
      label.textContent = option.title
        ? `${option.appName} — ${option.title}`
        : option.appName
      const badge = document.createElement('span')
      badge.className = 'window-btn-badge'
      badge.textContent = currentCopy.allow
      btn.append(label, badge)
      btn.addEventListener('click', () => {
        void bridge?.invoke({ action: 'resolve_prompt', promptId, response: option.index })
      })
      list.appendChild(btn)
    }
    bodyEl.appendChild(list)

    const footer = document.createElement('div')
    footer.className = 'card-footer'
    const hint = document.createElement('span')
    hint.className = 'hotkey-hint'
    hint.textContent = `${hotkey} · ${currentCopy.stop}`
    const denyBtn = document.createElement('button')
    denyBtn.type = 'button'
    denyBtn.className = 'btn danger'
    denyBtn.textContent = currentCopy.deny
    denyBtn.addEventListener('click', () => {
      void bridge?.invoke({ action: 'resolve_prompt', promptId, response: 0 })
    })
    footer.append(hint, denyBtn)
    bodyEl.appendChild(footer)
    scheduleCardResize()
    return
  }

  if (state.mode === 'confirming' && promptId) {
    const footer = document.createElement('div')
    footer.className = 'card-footer'
    const hint = document.createElement('span')
    hint.className = 'hotkey-hint'
    hint.textContent = hotkey
    const btns = document.createElement('div')
    btns.className = 'footer-buttons'

    const denyBtn = document.createElement('button')
    denyBtn.type = 'button'
    denyBtn.className = 'btn danger'
    denyBtn.textContent = currentCopy.denyAndStop
    denyBtn.addEventListener('click', () => {
      void bridge?.invoke({ action: 'resolve_prompt', promptId, response: 0 })
    })

    const approveBtn = document.createElement('button')
    approveBtn.type = 'button'
    approveBtn.className = 'btn primary'
    approveBtn.textContent = currentCopy.approveOnce
    approveBtn.addEventListener('click', () => {
      void bridge?.invoke({ action: 'resolve_prompt', promptId, response: 1 })
    })

    btns.append(denyBtn, approveBtn)
    footer.append(hint, btns)
    bodyEl.appendChild(footer)
    scheduleCardResize()
  }
}

// Dragging with Pointer Capture (>= 4px threshold so clicks toggle drawer or dock without jumping).
let dragging = false
let suppressClick = false
let suppressClickTimer: number | undefined
let pointerDown = false
let startScreenX = 0
let startScreenY = 0
let lastScreenX = 0
let lastScreenY = 0

dragHandle.addEventListener('pointerdown', (event) => {
  if (event.button !== 0) return
  pointerDown = true
  dragging = false
  suppressClick = false
  window.clearTimeout(suppressClickTimer)
  startScreenX = event.screenX
  startScreenY = event.screenY
  lastScreenX = event.screenX
  lastScreenY = event.screenY
  dragHandle.setPointerCapture(event.pointerId)
})

dragHandle.addEventListener('pointermove', (event) => {
  if (!pointerDown || !dragHandle.hasPointerCapture(event.pointerId)) return
  const totalDx = event.screenX - startScreenX
  const totalDy = event.screenY - startScreenY
  if (!dragging && Math.hypot(totalDx, totalDy) < 4) return
  if (!dragging) {
    dragging = true
    dragHandle.classList.add('dragging')
    void bridge?.invoke({ action: 'drag_start' })
  }
  const dx = event.screenX - lastScreenX
  const dy = event.screenY - lastScreenY
  lastScreenX = event.screenX
  lastScreenY = event.screenY
  if (dx !== 0 || dy !== 0) {
    void bridge?.invoke({ action: 'move_by', dx, dy })
  }
})

dragHandle.addEventListener('lostpointercapture', () => {
  pointerDown = false
  dragHandle.classList.remove('dragging')
  if (dragging) {
    dragging = false
    void bridge?.invoke({ action: 'drag_end' })
    // Releasing a drag over the handle also dispatches `click` in the same task; drop that one,
    // then clear the guard on the next tick when a cancelled/out-of-bounds drag emits no click.
    suppressClick = true
    window.clearTimeout(suppressClickTimer)
    suppressClickTimer = window.setTimeout(() => {
      suppressClick = false
    }, 0)
  }
})

dragHandle.addEventListener('click', () => {
  if (suppressClick) {
    suppressClick = false
    window.clearTimeout(suppressClickTimer)
    return
  }
  if (currentState?.mode === 'sessions') {
    openedByHover = false
    clearHoverTimers()
    void bridge?.invoke({ action: 'toggle_drawer', source: 'click' })
    return
  }
  if (currentState?.mode === 'executing' && (currentState.sessions?.length ?? 0) > 0) {
    openedByHover = false
    clearHoverTimers()
    void bridge?.invoke({ action: 'toggle_drawer', source: 'click' })
    return
  }
  dockIndex = (dockIndex + 1) % dockOrder.length
  const next = dockOrder[dockIndex]!
  void bridge?.invoke({ action: 'dock', position: next })
  announce(currentCopy.docked[next])
})

dragHandle.addEventListener('keydown', (event) => {
  const step = 20
  let dx = 0
  let dy = 0
  let note = ''
  switch (event.key) {
    case 'ArrowLeft':
      dx = -step
      note = currentCopy.movedLeft
      break
    case 'ArrowRight':
      dx = step
      note = currentCopy.movedRight
      break
    case 'ArrowUp':
      dy = -step
      note = currentCopy.movedUp
      break
    case 'ArrowDown':
      dy = step
      note = currentCopy.movedDown
      break
    default:
      return
  }
  event.preventDefault()
  void bridge?.invoke({ action: 'move_by', dx, dy })
  announce(note)
})

// Hover-expand intent: gently open after pausing on the bar, and auto-collapse when leaving
// unless pinned, manually toggled, dragging, or holding unanswered approval cards.
pill.addEventListener('pointerenter', () => {
  window.clearTimeout(hoverCloseTimer)
  hoverCloseTimer = undefined
  if (
    dragging ||
    !currentState ||
    currentState.mode !== 'sessions' ||
    currentState.drawerExpanded ||
    currentState.hoverExpand === false
  ) {
    return
  }
  window.clearTimeout(hoverOpenTimer)
  hoverOpenTimer = window.setTimeout(() => {
    hoverOpenTimer = undefined
    if (
      dragging ||
      !currentState ||
      currentState.mode !== 'sessions' ||
      currentState.drawerExpanded ||
      currentState.hoverExpand === false
    ) {
      return
    }
    openedByHover = true
    void bridge?.invoke({ action: 'toggle_drawer', expanded: true, source: 'hover' })
  }, HOVER_OPEN_DELAY_MS)
})

pill.addEventListener('pointerleave', () => {
  window.clearTimeout(hoverOpenTimer)
  hoverOpenTimer = undefined
  if (
    dragging ||
    !openedByHover ||
    !currentState ||
    currentState.mode !== 'sessions' ||
    !currentState.drawerExpanded ||
    currentState.pinned ||
    totalPendingApprovals(currentState) > 0
  ) {
    return
  }
  window.clearTimeout(hoverCloseTimer)
  hoverCloseTimer = window.setTimeout(() => {
    hoverCloseTimer = undefined
    if (
      dragging ||
      !openedByHover ||
      !currentState ||
      !currentState.drawerExpanded ||
      currentState.pinned ||
      totalPendingApprovals(currentState) > 0
    ) {
      return
    }
    openedByHover = false
    void bridge?.invoke({ action: 'toggle_drawer', expanded: false, source: 'hover' })
  }, HOVER_CLOSE_DELAY_MS)
})

// On Windows/Linux, forward pointer hits in transparent exterior margins so underlying windows stay clickable.
if (!navigator.platform.startsWith('Mac')) {
  document.addEventListener('pointermove', (event) => {
    if (dragging) return
    const target = event.target as Node | null
    const inside = Boolean(target && pill.contains(target))
    const ignore = !inside
    if (ignore !== mousePassthrough) {
      mousePassthrough = ignore
      void bridge?.invoke({ action: 'set_mouse_passthrough', ignore })
    }
  })
}

if (typeof ResizeObserver === 'function') {
  new ResizeObserver(() => scheduleCardResize()).observe(pill)
}

if (bridge) {
  bridge.onState(render)
  void bridge.invoke({ action: 'ready' })
}
if (!currentState) {
  const initialLang = navigator.language || 'en'
  render({
    mode: 'sessions',
    theme: 'system',
    language: initialLang,
    title: computerPillCopy(initialLang).working,
    subtitle: 'Anda',
    accent: 'background',
    hotkey: 'Cmd+Shift+Esc',
    presentation: 'floating',
    sessions: []
  })
}
