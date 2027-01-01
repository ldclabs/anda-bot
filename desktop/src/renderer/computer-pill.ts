import {
  actionApproveLabel,
  actionDenyLabel,
  actionDetailIsBlock,
  actionDetailLabel,
  actionDetailText,
  actionMessage,
  actionRememberLabel,
  actionTitle,
  isShellApproval
} from '$lib/anda/chat/action-view'
import type { ChatAction } from '$lib/anda/client/types'
import type { PendingActionSnapshot } from '../shared/app-protocol'
import type {
  ComputerPillBridge,
  ComputerPillDock,
  ComputerPillView,
  IslandSessionItem,
  IslandSessionPhase
} from '../shared/computer'
import { MAX_LEASE_WINDOWS, PILL_LAYOUT, voicePanelOpen } from '../shared/computer'
import { computerPillCopy } from '../shared/computer-pill-i18n'
import { formatHotkey } from '../shared/hotkey'
import { loadMessages } from './messages'

declare global {
  interface Window {
    andaPill?: ComputerPillBridge
  }
}

const HOVER_OPEN_DELAY_MS = 260
const HOVER_CLOSE_DELAY_MS = 420

/** Formats an Electron accelerator (`Alt+Shift+Space`) for the current platform. */
function hotkeyLabel(accelerator: string): string {
  return formatHotkey(accelerator, navigator.platform)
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
const wrap = document.getElementById('island-wrap') as HTMLElement
const reducedMotion = window.matchMedia('(prefers-reduced-motion: reduce)')
const dragHandle = document.getElementById('drag-handle') as HTMLButtonElement
const headerEl = document.getElementById('pill-header') as HTMLElement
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
/** What the body shows; it is built anew only when this changes. */
let shownBody = ''
let drawer: Drawer | null = null
let voicePanel: VoicePanel | null = null
/** The language asked for and the one whose chat messages are loaded. */
let wantedMessages = ''
let loadedMessages = ''
const dockOrder: ComputerPillDock[] = ['top-center', 'top-right', 'top-left', 'bottom-center']
let dockIndex = 0

function announce(message: string): void {
  liveEl.textContent = message
  window.clearTimeout(liveClearTimer)
  liveClearTimer = window.setTimeout(() => {
    liveEl.textContent = ''
  }, 1000)
}

function element(tag: string, className: string, text = ''): HTMLElement {
  const el = document.createElement(tag)
  el.className = className
  if (text) el.textContent = text
  return el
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
const MIC_SVG =
  'M12 14a3 3 0 0 0 3-3V6a3 3 0 0 0-6 0v5a3 3 0 0 0 3 3Zm5-3a1 1 0 1 1 2 0 7 7 0 0 1-6 6.93V21h3v2H8v-2h3v-3.07A7 7 0 0 1 5 11a1 1 0 1 1 2 0 5 5 0 0 0 10 0Z'
const CLOSE_SVG =
  'M18.3 5.71 12 12l6.3 6.29-1.41 1.42L10.59 13.4 4.29 19.7 2.88 18.29 9.17 12 2.88 5.71 4.29 4.29 10.59 10.59l6.3-6.3 1.41 1.42Z'
const HANDS_FREE_SVG =
  'M12 3a9 9 0 0 0-9 9v7a2 2 0 0 0 2 2h4v-8H5v-1a7 7 0 1 1 14 0v1h-4v8h4a2 2 0 0 0 2-2v-7a9 9 0 0 0-9-9Z'
const CHECK_SVG = 'M9 16.2 4.8 12l-1.4 1.4L9 19 21 7l-1.4-1.4L9 16.2Z'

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

// Animate the visible contour within the transparent host. Grow the native window first,
// and only shrink it after a user-initiated close. Urgent prompts and stops never wait.
let drawerMotion: Animation | undefined
let closingOnHover = false

function cancelDrawerMotion(): void {
  drawerMotion?.cancel()
  drawerMotion = undefined
  closingOnHover = false
}

function animateDrawer(open: boolean, state: ComputerPillView): Animation | undefined {
  cancelDrawerMotion()
  if (reducedMotion.matches) return
  const notch = state.presentation === 'notch'
  const height = notch
    ? (state.notchHeight ?? PILL_LAYOUT.notchMinHeight)
    : PILL_LAYOUT.floatingHeader
  const radius = notch ? '0 0 22px 22px' : '27px'
  const scale = notch && state.notchWidth ? 1 : 5 / 6
  const compact = {
    clipPath: `inset(0 0 calc(100% - ${height}px) round ${radius})`,
    transform: `scaleX(${scale})`
  }
  const full = { clipPath: 'inset(-10px -12px -14px round 22px)', transform: 'scaleX(1)' }
  const motion = wrap.animate(open ? [compact, full] : [full, compact], {
    duration: open ? 230 : 160,
    easing: open ? 'cubic-bezier(.2,.8,.2,1)' : 'cubic-bezier(.4,0,.3,1)',
    fill: open ? 'none' : 'forwards'
  })
  drawerMotion = motion
  return motion
}

function closeDrawer(source: 'click' | 'hover'): void {
  const close = () => void bridge?.invoke({ action: 'toggle_drawer', expanded: false, source })
  const motion = currentState && animateDrawer(false, currentState)
  if (!motion) return close()
  closingOnHover = source === 'hover'
  motion.onfinish = () => {
    if (drawerMotion !== motion) return
    openedByHover = false
    close()
  }
}

function makeVoiceBars(phase: 'listening' | 'speaking'): HTMLElement {
  const wrap = element('div', 'voice-bars')
  wrap.dataset.phase = phase
  wrap.setAttribute('aria-hidden', 'true')
  for (let i = 0; i < 5; i++) wrap.appendChild(element('span', 'voice-bar'))
  return wrap
}

/**
 * Header right-side controls. Kept stable across step updates so clicking Stop
 * never drops between pointerdown and pointerup.
 */
function renderActions(state: ComputerPillView, hotkey: string): void {
  const presentation = state.presentation ?? 'floating'
  const sessions = state.sessions ?? []
  const pendingTotal = totalPendingApprovals(state)
  const expanded = Boolean(state.drawerExpanded)
  const ended = state.mode === 'handoff' || state.mode === 'completed'
  const voicePhase = state.voice?.phase ?? 'idle'
  const handsFree = Boolean(state.voice?.continuous)
  const panelOpen = voicePanelOpen(state)
  const key = [
    state.mode,
    presentation,
    expanded,
    Boolean(state.pinned),
    state.mode === 'sessions' && sessions.length,
    state.mode === 'sessions' && pendingTotal,
    voicePhase,
    handsFree,
    state.mode === 'voice' && panelOpen,
    currentCopy.locale,
    hotkey
  ].join('|')
  if (key === shownActions) return
  shownActions = key

  actionsEl.replaceChildren()

  if (state.mode === 'voice') {
    if (voicePhase === 'listening' || voicePhase === 'speaking') {
      actionsEl.appendChild(makeVoiceBars(voicePhase))
    }
    // Hands-free sends each sentence by itself: finishing there would drop the last one.
    if (voicePhase === 'listening' && !handsFree) {
      if (!panelOpen) {
        actionsEl.appendChild(
          iconButton(
            currentCopy.voiceHandsFree,
            HANDS_FREE_SVG,
            'icon-btn',
            () => void bridge?.invoke({ action: 'voice_toggle', continuous: true }),
            currentCopy.voiceHandsFree,
            13
          )
        )
      }
      actionsEl.appendChild(
        iconButton(
          currentCopy.voiceStop,
          CHECK_SVG,
          'icon-btn mic-live',
          () => void bridge?.invoke({ action: 'voice_toggle' }),
          hotkey ? `${currentCopy.voiceStop} · ${hotkey}` : currentCopy.voiceStop,
          13
        )
      )
    }
    actionsEl.appendChild(
      iconButton(
        currentCopy.voiceCancel,
        CLOSE_SVG,
        'icon-btn stop',
        () => void bridge?.invoke({ action: 'voice_cancel' }),
        currentCopy.voiceCancel,
        13
      )
    )
    return
  }

  // An open microphone shows on every bar, with the way to end it.
  if (voicePhase === 'listening') {
    const label = handsFree ? currentCopy.voiceCancel : currentCopy.voiceStop
    actionsEl.appendChild(
      iconButton(
        label,
        MIC_SVG,
        'icon-btn mic-live',
        () => void bridge?.invoke({ action: handsFree ? 'voice_cancel' : 'voice_toggle' }),
        label,
        13
      )
    )
  }

  if (expanded && (state.mode === 'sessions' || state.mode === 'executing')) {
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
          closeDrawer('click')
        },
        currentCopy.collapseDrawer,
        15
      )
    )
    if (state.mode === 'sessions') return
  }

  if (state.mode === 'sessions') {
    if (sessions.length === 0) {
      const voiceTip = hotkey ? `${currentCopy.voiceStart} · ${hotkey}` : currentCopy.voiceStart
      actionsEl.appendChild(
        iconButton(
          currentCopy.voiceStart,
          MIC_SVG,
          'icon-btn',
          () => void bridge?.invoke({ action: 'voice_toggle' }),
          voiceTip,
          13
        )
      )
      actionsEl.appendChild(
        iconButton(
          currentCopy.expand,
          EXPAND_SVG,
          'icon-btn',
          () => void bridge?.invoke({ action: 'expand_main' }),
          currentCopy.openAnda,
          13
        )
      )
      return
    }
    const countSpan = document.createElement('span')
    countSpan.className = pendingTotal > 0 ? 'wing-count pending' : 'wing-count'
    countSpan.textContent =
      pendingTotal > 0 ? currentCopy.pendingCount(pendingTotal) : currentCopy.sessionsCount(sessions.length)
    actionsEl.appendChild(countSpan)
    if (presentation === 'floating') {
      actionsEl.appendChild(
        iconButton(
          currentCopy.voiceStart,
          MIC_SVG,
          'icon-btn',
          () => void bridge?.invoke({ action: 'voice_toggle' }),
          currentCopy.voiceStart,
          13
        )
      )
    }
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

  if (presentation === 'floating' && !expanded) {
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

/**
 * The open drawer. Its nodes stay across updates, which arrive all the time while sessions run:
 * a button replaced between press and release loses its click, and the list its scroll position.
 */
interface Drawer {
  list: HTMLElement
  empty: HTMLElement
  count: HTMLElement
  phases: HTMLElement
  sessions: Map<string, SessionEntry>
}

interface SessionEntry {
  root: HTMLElement
  update: (item: IslandSessionItem) => void
}

interface VoicePanel {
  transcript: HTMLElement
  error: HTMLElement
  configureBtn: HTMLButtonElement
  handsFreeBtn: HTMLButtonElement
  doneBtn: HTMLButtonElement
  hint: HTMLElement
  /** The sessions waiting for an answer. */
  list: HTMLElement
  sessions: Map<string, SessionEntry>
}

function openVoicePanel(): VoicePanel {
  const root = element('div', 'voice-panel')
  const transcript = element('p', 'voice-transcript')
  const error = element('p', 'voice-error')
  error.hidden = true

  const footer = element('div', 'voice-footer')
  const hint = element('span', 'hotkey-hint')
  const btns = element('div', 'voice-footer-btns')

  const configureBtn = element('button', 'action-btn primary', currentCopy.voiceConfigure) as HTMLButtonElement
  configureBtn.type = 'button'
  configureBtn.hidden = true
  configureBtn.addEventListener('click', () => void bridge?.invoke({ action: 'voice_configure' }))

  const handsFreeBtn = element('button', 'action-btn', currentCopy.voiceHandsFree) as HTMLButtonElement
  handsFreeBtn.type = 'button'
  handsFreeBtn.addEventListener('click', () =>
    void bridge?.invoke({ action: 'voice_toggle', continuous: true })
  )

  const doneBtn = element('button', 'action-btn primary', currentCopy.voiceStop) as HTMLButtonElement
  doneBtn.type = 'button'
  doneBtn.addEventListener('click', () => void bridge?.invoke({ action: 'voice_toggle' }))

  btns.append(configureBtn, handsFreeBtn, doneBtn)
  footer.append(hint, btns)
  root.append(error, transcript, footer)
  const list = element('div', 'session-list')
  bodyEl.append(root, list)
  return { transcript, error, configureBtn, handsFreeBtn, doneBtn, hint, list, sessions: new Map() }
}

function updateVoicePanel(panel: VoicePanel, state: ComputerPillView, hotkey: string): void {
  const { phase = 'idle', transcript, error, continuous, available } = state.voice ?? {}
  const failed = phase === 'error'
  panel.error.hidden = !error
  panel.error.textContent = error ?? ''
  panel.configureBtn.hidden = !failed || Boolean(available)
  panel.transcript.hidden = failed
  const caption =
    transcript ||
    (phase === 'speaking'
      ? currentCopy.voiceSpeaking
      : phase === 'processing'
        ? currentCopy.voiceProcessing
        : currentCopy.voiceListening)
  panel.transcript.classList.toggle('placeholder', !transcript)
  if (panel.transcript.textContent !== caption) {
    panel.transcript.textContent = caption
    // Follow the words as they are spoken.
    panel.transcript.scrollTop = panel.transcript.scrollHeight
  }
  panel.handsFreeBtn.hidden = failed || phase === 'processing'
  panel.handsFreeBtn.classList.toggle('primary', Boolean(continuous))
  panel.doneBtn.hidden = phase !== 'listening' || Boolean(continuous)
  panel.hint.textContent = failed ? '' : hotkey

  const waiting = (state.sessions ?? []).filter((session) => session.pendingActions?.length)
  panel.list.hidden = waiting.length === 0
  updateSessions(panel.list, panel.sessions, waiting)
}

function openDrawer(): Drawer {
  const list = element('div', 'session-list')
  const empty = element('div', 'empty-sessions', currentCopy.noActiveSessions)
  list.append(empty)

  const count = element('span', '')
  const phases = element('span', 'phase-summary')
  const right = element('div', 'drawer-footer-right')
  right.append(
    phases,
    iconButton(
      currentCopy.voiceStart,
      MIC_SVG,
      'icon-btn',
      () => void bridge?.invoke({ action: 'voice_toggle' }),
      currentCopy.voiceStart,
      13
    ),
    iconButton(
      currentCopy.refresh,
      REFRESH_SVG,
      'icon-btn',
      () => void bridge?.invoke({ action: 'refresh_sessions' }),
      currentCopy.refresh,
      13
    ),
    iconButton(
      currentCopy.expand,
      EXPAND_SVG,
      'icon-btn',
      () => void bridge?.invoke({ action: 'expand_main' }),
      currentCopy.expand,
      13
    ),
    iconButton(
      currentCopy.settings,
      SETTINGS_SVG,
      'icon-btn',
      () => void bridge?.invoke({ action: 'open_settings' }),
      currentCopy.settings,
      13
    )
  )
  const footer = element('div', 'drawer-footer')
  footer.append(count, right)
  bodyEl.append(list, footer)
  return { list, empty, count, phases, sessions: new Map() }
}

function updateDrawer({ list, empty, count, phases, sessions }: Drawer, items: IslandSessionItem[]): void {
  empty.hidden = items.length > 0
  count.textContent = currentCopy.sessionsCount(items.length)
  const inPhase = (...names: IslandSessionPhase[]) =>
    items.filter((item) => names.includes(item.phase)).length
  phases.textContent = [
    [inPhase('thinking'), currentCopy.thinking],
    [inPhase('working', 'computer_use'), currentCopy.working],
    [inPhase('waiting_approval'), currentCopy.waitingApproval]
  ]
    .filter(([n]) => n)
    .map(([n, label]) => `${n} ${label}`)
    .join(' · ')

  updateSessions(list, sessions, items)
}

function updateSessions(
  list: HTMLElement,
  sessions: Map<string, SessionEntry>,
  items: IslandSessionItem[]
): void {
  const live = new Set(items.map((item) => item.sessionId))
  for (const [id, entry] of sessions) {
    if (live.has(id)) continue
    entry.root.remove()
    sessions.delete(id)
  }
  items.forEach((item, index) => {
    let entry = sessions.get(item.sessionId)
    if (!entry) {
      entry = sessionEntry(item)
      sessions.set(item.sessionId, entry)
    }
    entry.update(item)
    const at = list.children[index]
    if (at !== entry.root) list.insertBefore(entry.root, at ?? null)
  })
}

function sessionEntry(first: IslandSessionItem): SessionEntry {
  let item = first
  const root = element('div', 'session-entry')
  const card = element('div', 'session-card')
  card.setAttribute('role', 'button')
  card.setAttribute('tabindex', '0')
  const open = () => {
    void bridge?.invoke({
      action: 'focus_session',
      source: item.source,
      conversationId: item.conversationId
    })
  }
  card.addEventListener('click', open)
  card.addEventListener('keydown', (event) => {
    if (event.key === 'Enter' || event.key === ' ') {
      event.preventDefault()
      open()
    }
  })

  const orb = element('span', 'orb')
  orb.setAttribute('aria-hidden', 'true')
  const title = element('div', 'session-title')
  const sub = element('div', 'session-sub')
  const mainCol = element('div', 'session-main')
  mainCol.append(title, sub)

  const model = element('span', '')
  const elapsed = element('span', '')
  const topRow = element('div', 'meta-row')
  const context = element('span', '')
  const tokens = element('span', '')
  const bottomRow = element('div', 'meta-row')
  const stop = iconButton(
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
  topRow.append(model, elapsed)
  bottomRow.append(context, tokens, stop)
  const metaCol = element('div', 'session-meta')
  metaCol.append(topRow, bottomRow)
  card.append(orb, mainCol, metaCol)
  root.append(card)

  const actions = new Map<string, HTMLElement>()
  const update = (next: IslandSessionItem) => {
    item = next
    card.dataset.phase = item.phase
    card.setAttribute('aria-label', `${item.title} — ${currentCopy.openSession}`)
    orb.dataset.tone = phaseTone(item.phase)
    title.textContent = item.title
    const phase = phaseLabel(item.phase)
    sub.textContent = item.detail ? `${phase} · ${item.detail}` : phase
    model.textContent = formatModelName(item.model)
    elapsed.dataset.startedAt = String(item.startedAtMs)
    elapsed.textContent = formatElapsed(item.startedAtMs, Date.now())
    context.replaceChildren()
    if (item.contextWindow > 0 && item.contextTokens > 0) {
      const percent = Math.min(100, Math.round((item.contextTokens / item.contextWindow) * 100))
      context.append(makeContextRing(percent), ` ${percent}%`)
    }
    tokens.textContent = formatTokens(item.totalTokens)

    const pending = item.pendingActions ?? []
    for (const [id, box] of actions) {
      if (pending.some((action) => action.actionId === id)) continue
      box.remove()
      actions.delete(id)
    }
    for (const action of pending) {
      if (actions.has(action.actionId)) continue
      const box = actionCard(action, open)
      actions.set(action.actionId, box)
      root.append(box)
    }
  }
  return { root, update }
}

/** The action as the chat's own card reads it, so both word it the same. */
function chatAction(action: PendingActionSnapshot): ChatAction {
  return {
    id: action.actionId,
    name: '',
    kind: action.kind,
    status: 'pending',
    tool: { name: action.tool ?? '' },
    title: action.title,
    message: action.message,
    summary: action.summary,
    command: action.command,
    details: action.details as ChatAction['details'],
    approval: {
      approveLabel: action.approveLabel,
      denyLabel: action.denyLabel,
      rememberLabel: action.rememberLabel
    },
    payload: {}
  }
}

/** One question of a session. It shows all the chat's card does: this is what gets approved. */
function actionCard(action: PendingActionSnapshot, openChat: () => void): HTMLElement {
  const view = chatAction(action)
  const box = element('div', 'action-card')
  box.append(element('div', 'action-title', actionTitle(view) || currentCopy.waitingApproval))
  // A shell card says the same in its title, and its summary is the command.
  const message = isShellApproval(view) ? '' : actionMessage(view)
  const summary = action.summary === action.command ? '' : action.summary
  for (const text of [message, summary]) {
    if (text) box.append(element('p', 'action-summary', text))
  }
  if (action.command) box.append(element('pre', 'action-cmd', action.command))
  for (const detail of view.details ?? []) {
    const text = actionDetailText(detail)
    if (!text || text === action.command) continue
    const row = element('div', 'action-detail')
    row.append(
      element('span', 'action-detail-label', actionDetailLabel(detail)),
      actionDetailIsBlock(detail)
        ? element('pre', 'action-cmd', text)
        : element('span', 'action-detail-text', text)
    )
    box.append(row)
  }

  const answer = async (payload: { approve?: boolean; remember?: boolean; choiceId?: string }) => {
    if (box.getAttribute('aria-busy') === 'true') return
    box.setAttribute('aria-busy', 'true')
    const sent = await bridge
      ?.invoke({
        action: 'respond_action',
        actionId: action.actionId,
        conversationId: action.conversationId,
        ...payload
      })
      .catch(() => false)
    // An answered card goes away with the next update. One that is still open can be tried again.
    if (sent === false) box.removeAttribute('aria-busy')
  }
  const button = (label: string, kind: string, onClick: () => void, hint = '') => {
    const btn = element('button', `action-btn ${kind}`, label) as HTMLButtonElement
    btn.type = 'button'
    if (hint) btn.title = hint
    btn.addEventListener('click', onClick)
    return btn
  }

  if (action.kind === 'choice' && action.choices?.length) {
    const list = element('div', 'action-choice-list')
    for (const choice of action.choices) {
      list.append(
        choice.requiresInput
          ? button(`${choice.label} · ${currentCopy.answerInChat}`, '', openChat, choice.description)
          : button(
              choice.label,
              'primary',
              () => void answer({ choiceId: choice.id }),
              choice.description
            )
      )
    }
    box.append(list)
    return box
  }

  const buttons = element('div', 'action-buttons')
  buttons.append(
    button(
      actionDenyLabel(view) || currentCopy.deny,
      'danger',
      () => void answer({ approve: false })
    )
  )
  if (action.rememberLabel) {
    buttons.append(
      button(
        actionRememberLabel(view) || currentCopy.alwaysAllow,
        '',
        () => void answer({ approve: true, remember: true })
      )
    )
  }
  buttons.append(
    button(
      actionApproveLabel(view) || currentCopy.approve,
      'primary',
      () => void answer({ approve: true })
    )
  )
  box.append(buttons)
  return box
}

/** The height that shows everything, however much of it the window shows now. */
function naturalHeight(): number {
  const style = getComputedStyle(bodyEl)
  const children = [...bodyEl.children].filter(
    (child): child is HTMLElement => child instanceof HTMLElement && !child.hidden
  )
  // Only these two give way when the window is short, and scroll.
  const scrolled = children
    .filter((child) => child.matches('.detail, .session-list'))
    .reduce((sum, child) => sum + child.scrollHeight - child.clientHeight, 0)
  return (
    pill.offsetHeight -
    pill.clientHeight +
    headerEl.offsetHeight +
    parseFloat(style.paddingTop) +
    parseFloat(style.paddingBottom) +
    parseFloat(style.rowGap) * Math.max(0, children.length - 1) +
    children.reduce((sum, child) => sum + child.offsetHeight, 0) +
    scrolled
  )
}

function scheduleCardResize(): void {
  if (resizeFrame !== undefined || bodyEl.hidden) return
  resizeFrame = window.requestAnimationFrame(() => {
    resizeFrame = undefined
    if (dragging || !currentState) return
    const isPrompt =
      (currentState.mode === 'lease_prompt' || currentState.mode === 'confirming') &&
      Boolean(currentState.promptId)
    const isDrawer =
      (Boolean(currentState.drawerExpanded) &&
        (currentState.mode === 'sessions' || currentState.mode === 'executing')) ||
      (currentState.mode === 'voice' && voicePanelOpen(currentState))
    if (!isPrompt && !isDrawer) return

    const padY =
      currentState.presentation === 'notch' ? PILL_LAYOUT.notchPadY : PILL_LAYOUT.floatingPadY
    const height = Math.ceil(naturalHeight()) + padY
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
  const previous = currentState
  const wasExpanded = !bodyEl.hidden
  currentState = state
  currentCopy = computerPillCopy(state.language)
  if (state.language !== wantedMessages) {
    const language = (wantedMessages = state.language)
    void loadMessages(language)
      .then(() => {
        loadedMessages = language
        if (currentState) render(currentState)
      })
      .catch(() => {})
  }
  const hotkey = hotkeyLabel(state.hotkey)
  const presentation = state.presentation ?? 'floating'
  const notchWidth = presentation === 'notch' ? Math.max(0, state.notchWidth ?? 0) : 0
  const notchHeight = Math.max(PILL_LAYOUT.notchMinHeight, state.notchHeight ?? 0)
  const showsDrawer =
    Boolean(state.drawerExpanded) && (state.mode === 'sessions' || state.mode === 'executing')
  const showsVoiceBody = state.mode === 'voice' && voicePanelOpen(state)
  const isPrompt = state.mode === 'lease_prompt' || state.mode === 'confirming'
  const expanded = isPrompt || showsDrawer || showsVoiceBody
  const changedPresentation = previous && previous.presentation !== presentation
  if (
    !expanded ||
    changedPresentation ||
    previous?.mode !== state.mode ||
    previous?.pinned !== state.pinned ||
    totalPendingApprovals(state) > totalPendingApprovals(previous)
  ) {
    cancelDrawerMotion()
  }
  if (state.mode !== 'sessions' || state.pinned || totalPendingApprovals(state)) {
    clearHoverTimers()
    openedByHover = false
  }

  document.documentElement.lang = currentCopy.langTag
  document.documentElement.dir = currentCopy.dir
  document.documentElement.dataset.theme = state.theme
  document.documentElement.dataset.presentation = presentation
  document.documentElement.dataset.mode = state.mode
  document.documentElement.dataset.hasNotch = notchWidth > 0 ? 'true' : 'false'
  document.documentElement.style.setProperty('--notch-width', `${notchWidth}px`)
  document.documentElement.style.setProperty('--notch-height', `${notchHeight}px`)
  document.documentElement.style.setProperty('--floating-height', `${PILL_LAYOUT.floatingHeader}px`)
  document.documentElement.style.setProperty(
    '--window-pad',
    `${presentation === 'notch' ? PILL_LAYOUT.notchPadY : PILL_LAYOUT.floatingPadY}px`
  )
  document.documentElement.style.setProperty(
    '--voice-level',
    String(Math.max(0, Math.min(1, state.voice?.level ?? 0)))
  )

  dragHandle.setAttribute('aria-label', currentCopy.dragHandle)
  dragHandle.setAttribute('aria-expanded', expanded ? 'true' : 'false')

  pill.classList.toggle('expanded', expanded)
  pill.classList.toggle('prompt', isPrompt)
  pill.dataset.mode = state.mode
  pill.dataset.accent = state.accent
  pill.dataset.presentation = presentation
  pill.dataset.snapping = state.snappingPreview ? 'true' : 'false'

  headerOrb.dataset.tone =
    state.mode === 'voice'
      ? state.voice?.phase === 'listening'
        ? 'listening'
        : state.voice?.phase === 'speaking'
          ? 'speaking'
          : state.voice?.phase === 'error'
            ? 'warning'
            : 'thinking'
      : state.mode === 'sessions' && (state.sessions?.length ?? 0) === 0
        ? 'idle'
        : state.accent === 'warning'
          ? 'warning'
          : state.accent === 'foreground'
            ? 'working'
            : 'thinking'

  if (showsDrawer && state.mode === 'sessions') {
    const sessions = state.sessions ?? []
    const pendingTotal = totalPendingApprovals(state)
    const workingCount = sessions.filter(
      (s) => s.phase === 'working' || s.phase === 'computer_use'
    ).length
    if (sessions.length === 0) {
      titleEl.textContent = 'Anda'
      subtitleEl.textContent = currentCopy.idleReady
    } else {
      titleEl.textContent =
        pendingTotal > 0
          ? currentCopy.pendingCount(pendingTotal)
          : workingCount > 0
            ? `${workingCount} ${currentCopy.working}`
            : currentCopy.sessionsCount(sessions.length)
      subtitleEl.textContent = ''
    }
  } else {
    titleEl.textContent = state.title
    subtitleEl.textContent = state.subtitle
  }

  renderActions(state, hotkey)

  const body = showsDrawer
    ? 'drawer'
    : showsVoiceBody
      ? 'voice'
      : isPrompt
        ? `prompt ${state.promptId}`
        : ''
  // A late chat language import must not reset the picker while the user is selecting windows.
  const bodyKey = body && [body, currentCopy.locale, isPrompt ? '' : loadedMessages].join('|')
  if (bodyKey !== shownBody) {
    shownBody = bodyKey
    bodyEl.replaceChildren()
    drawer = showsDrawer ? openDrawer() : null
    voicePanel = showsVoiceBody ? openVoicePanel() : null
    if (isPrompt) renderPrompt(state, hotkey)
  }
  bodyEl.hidden = !expanded
  if (drawer) updateDrawer(drawer, state.sessions ?? [])
  if (voicePanel) updateVoicePanel(voicePanel, state, hotkey)
  syncElapsedTicker(showsDrawer && (state.sessions?.length ?? 0) > 0)
  if (!expanded || changedPresentation) lastReportedResizeKey = ''
  if (expanded) scheduleCardResize()
  if (!wasExpanded && expanded) {
    animateDrawer(true, state)
  } else if (changedPresentation && !reducedMotion.matches) {
    wrap.animate([{ transform: 'scale(.96, .9)' }, { transform: 'scale(1)' }], {
      duration: 200,
      easing: 'cubic-bezier(.2,.8,.2,1)'
    })
  }
}

function renderPrompt(state: ComputerPillView, hotkey: string): void {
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
    const list = element('div', 'window-list')
    const summary = element('div', 'window-selection')
    summary.setAttribute('aria-live', 'polite')
    const footer = element('div', 'card-footer')
    const buttons = element('div', 'footer-buttons')
    const multiple = element('button', 'btn', currentCopy.selectMultiple) as HTMLButtonElement
    const deny = element('button', 'btn danger', currentCopy.deny) as HTMLButtonElement
    const allow = element('button', 'btn primary') as HTMLButtonElement
    const selected: number[] = []
    let multi = false
    const answer = (response: number | number[]) =>
      void bridge?.invoke({ action: 'resolve_prompt', promptId, response })

    const rows = state.leaseOptions.map((option) => {
      const btn = document.createElement('button')
      btn.type = 'button'
      btn.className = 'window-btn'
      const name = option.title ? `${option.appName} · ${option.title}` : option.appName
      const label = element('span', 'window-btn-label', name)
      const badge = element('span', 'window-btn-badge')
      btn.title = name
      btn.append(label, badge)
      btn.addEventListener('click', () => {
        if (!multi) return answer(option.index)
        const at = selected.indexOf(option.index)
        if (at !== -1) selected.splice(at, 1)
        else if (selected.length < MAX_LEASE_WINDOWS) selected.push(option.index)
        updateSelection()
      })
      list.append(btn)
      return { btn, badge, name, index: option.index }
    })

    function updateSelection(): void {
      multiple.setAttribute('aria-pressed', String(multi))
      allow.hidden = !multi
      allow.disabled = !selected.length
      allow.textContent = `${currentCopy.allow} (${selected.length}/${MAX_LEASE_WINDOWS})`
      summary.hidden = !selected.length
      summary.replaceChildren(
        ...selected.map((index, rank) => {
          const name = rows[index - 1].name
          const item = element('span', 'window-btn-label', `${rank + 1}. ${name}`)
          item.title = name
          return item
        })
      )
      for (const { btn, badge, index } of rows) {
        const rank = selected.indexOf(index)
        btn.disabled = multi && rank < 0 && selected.length >= MAX_LEASE_WINDOWS
        btn.classList.toggle('recommended', !multi && index === 1)
        if (multi) btn.setAttribute('aria-pressed', String(rank >= 0))
        else btn.removeAttribute('aria-pressed')
        badge.textContent = multi ? (rank >= 0 ? String(rank + 1) : '') : currentCopy.allow
      }
      scheduleCardResize()
    }
    multiple.addEventListener('click', () => {
      multi = !multi
      selected.length = 0
      updateSelection()
    })
    deny.addEventListener('click', () => answer(0))
    allow.addEventListener('click', () => answer([...selected]))
    buttons.append(deny, allow)
    footer.append(rows.length > 1 ? multiple : element('span', 'hotkey-hint', hotkey), buttons)
    bodyEl.append(list, summary, footer)
    updateSelection()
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
let moveFrame: number | undefined
let pendingX = 0
let pendingY = 0

function flushDrag(): void {
  moveFrame = undefined
  if (pendingX || pendingY) {
    void bridge?.invoke({ action: 'move_by', dx: pendingX, dy: pendingY })
    pendingX = pendingY = 0
  }
}

dragHandle.addEventListener('pointerdown', (event) => {
  if (event.button !== 0) return
  pointerDown = true
  clearHoverTimers()
  cancelDrawerMotion()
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
  pendingX += event.screenX - lastScreenX
  pendingY += event.screenY - lastScreenY
  lastScreenX = event.screenX
  lastScreenY = event.screenY
  moveFrame ??= window.requestAnimationFrame(flushDrag)
})

dragHandle.addEventListener('lostpointercapture', () => {
  pointerDown = false
  dragHandle.classList.remove('dragging')
  if (dragging) {
    if (moveFrame !== undefined) window.cancelAnimationFrame(moveFrame)
    flushDrag()
    dragging = false
    void bridge?.invoke({ action: 'drag_end' })
    scheduleCardResize()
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
  if (currentState?.mode === 'voice') {
    if (currentState.voice?.phase === 'listening') {
      void bridge?.invoke({ action: 'voice_toggle' })
    } else if (currentState.voice?.phase === 'speaking') {
      void bridge?.invoke({ action: 'voice_cancel' })
    }
    return
  }
  if (currentState?.mode === 'sessions') {
    // Moving here to click may have opened the drawer already: then the click keeps it open.
    const expanded = openedByHover || !currentState.drawerExpanded
    openedByHover = false
    clearHoverTimers()
    if (expanded) void bridge?.invoke({ action: 'toggle_drawer', expanded, source: 'click' })
    else closeDrawer('click')
    return
  }
  if (currentState?.mode === 'executing' && (currentState.sessions?.length ?? 0) > 0) {
    openedByHover = false
    clearHoverTimers()
    if (currentState.drawerExpanded) closeDrawer('click')
    else void bridge?.invoke({ action: 'toggle_drawer', expanded: true, source: 'click' })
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
function canHoverOpen(): boolean {
  return (
    !dragging &&
    currentState?.mode === 'sessions' &&
    !currentState.drawerExpanded &&
    currentState.hoverExpand !== false
  )
}

/** Opens the drawer once the pointer rests on the bar, but not in place of a button under it. */
function openOnRest(): void {
  window.clearTimeout(hoverOpenTimer)
  hoverOpenTimer = window.setTimeout(() => {
    hoverOpenTimer = undefined
    if (!canHoverOpen() || actionsEl.querySelector('button:hover')) return
    openedByHover = true
    void bridge?.invoke({ action: 'toggle_drawer', expanded: true, source: 'hover' })
  }, HOVER_OPEN_DELAY_MS)
}

pill.addEventListener('pointerenter', () => {
  if (closingOnHover) cancelDrawerMotion()
  window.clearTimeout(hoverCloseTimer)
  hoverCloseTimer = undefined
  if (canHoverOpen()) openOnRest()
})

pill.addEventListener('pointermove', () => {
  if (hoverOpenTimer !== undefined) openOnRest()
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
    closeDrawer('hover')
  }, HOVER_CLOSE_DELAY_MS)
})

// On Windows, let clicks in the transparent margins reach the windows below. macOS does so itself.
if (navigator.platform.startsWith('Win')) {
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
if (!bridge) {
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
