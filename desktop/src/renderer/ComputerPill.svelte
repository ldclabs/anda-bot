<script lang="ts">
  import { onMount, tick } from 'svelte'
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
  import type { ChatAction, ChatActionDetail } from '$lib/anda/client/types'
  import type { PendingActionSnapshot } from '../shared/app-protocol'
  import {
    MAX_LEASE_WINDOWS,
    PILL_LAYOUT,
    voicePanelOpen,
    type ComputerPillAction,
    type ComputerPillDock,
    type ComputerPillView,
    type IslandSessionItem,
    type IslandSessionPhase
  } from '../shared/computer'
  import { computerPillCopy } from '../shared/computer-pill-i18n'
  import { formatHotkey } from '../shared/hotkey'
  import { loadMessages } from './messages'
  import { contextPercent } from './presentation'

  const HOVER_OPEN_DELAY_MS = 260
  const HOVER_CLOSE_DELAY_MS = 420
  const RING_CIRC = 2 * Math.PI * 5.5
  const DOCK_ORDER: ComputerPillDock[] = ['top-center', 'top-right', 'top-left', 'bottom-center']

  const EXPAND_SVG = 'M14 4h6v6h-2V7.41l-5.29 5.3-1.42-1.42L16.59 6H14V4ZM5 7h5v2H7v8h8v-3h2v5H5V7Z'
  const STOP_SVG = 'M7 7h10v10H7V7Z'
  const PIN_SVG = 'M16 12V4h1V2H7v2h1v8l-2 2v2h5.2v6h1.6v-6H18v-2l-2-2Z'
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

  const bridge = window.andaPill
  const reducedMotion = window.matchMedia('(prefers-reduced-motion: reduce)')
  const initialLang = navigator.language || 'en'

  let view = $state<ComputerPillView>({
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
  let liveNote = $state('')
  let dragging = $state(false)
  let nowMs = $state(Date.now())
  let msgTick = $state(0)
  let multi = $state(false)
  let selected = $state<number[]>([])
  let busyActions = $state<Record<string, boolean>>({})

  let wrapEl = $state<HTMLElement>()
  let pillEl = $state<HTMLElement>()
  let headerEl = $state<HTMLElement>()
  let dragHandleEl = $state<HTMLButtonElement>()
  let actionsEl = $state<HTMLElement>()
  let bodyEl = $state<HTMLElement>()
  let transcriptEl = $state<HTMLElement>()

  let liveClearTimer: number | undefined
  let hoverOpenTimer: number | undefined
  let hoverCloseTimer: number | undefined
  let openedByHover = false
  let drawerMotion: Animation | undefined
  let closingOnHover = false
  let resizeFrame: number | undefined
  let lastReportedResizeKey = ''
  let mousePassthrough: boolean | null = null
  let wantedMessages = ''
  let lastPromptId = ''
  let lastCaption = ''
  let dockIndex = 0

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

  const copy = $derived(computerPillCopy(view.language))
  const hotkey = $derived(formatHotkey(view.hotkey, navigator.platform))
  const presentation = $derived(view.presentation ?? 'floating')
  const sessions = $derived(view.sessions ?? [])
  const pendingTotal = $derived(sessions.reduce((n, s) => n + (s.pendingActions?.length ?? 0), 0))
  const waitingSessions = $derived(sessions.filter((s) => s.pendingActions?.length))
  const showsDrawer = $derived(
    Boolean(view.drawerExpanded) && (view.mode === 'sessions' || view.mode === 'executing')
  )
  const showsVoiceBody = $derived(view.mode === 'voice' && voicePanelOpen(view))
  const isPrompt = $derived(view.mode === 'lease_prompt' || view.mode === 'confirming')
  const expanded = $derived(isPrompt || showsDrawer || showsVoiceBody)
  const ended = $derived(view.mode === 'handoff' || view.mode === 'completed')
  const voicePhase = $derived(view.voice?.phase ?? 'idle')
  const handsFree = $derived(Boolean(view.voice?.continuous))

  const orbTone = $derived(
    view.mode === 'voice'
      ? voicePhase === 'listening'
        ? 'listening'
        : voicePhase === 'speaking'
          ? 'speaking'
          : voicePhase === 'error'
            ? 'warning'
            : 'thinking'
      : view.mode === 'sessions' && sessions.length === 0
        ? 'idle'
        : view.accent === 'warning'
          ? 'warning'
          : view.accent === 'foreground'
            ? 'working'
            : 'thinking'
  )

  const headerText = $derived.by(() => {
    if (showsDrawer && view.mode === 'sessions') {
      if (sessions.length === 0) return { title: 'Anda', subtitle: copy.idleReady }
      const working = sessions.filter((s) => s.phase === 'working' || s.phase === 'computer_use').length
      const title =
        pendingTotal > 0
          ? copy.pendingCount(pendingTotal)
          : working > 0
            ? `${working} ${copy.working}`
            : copy.sessionsCount(sessions.length)
      return { title, subtitle: '' }
    }
    return { title: view.title, subtitle: view.subtitle }
  })

  const phaseSummary = $derived.by(() => {
    const count = (...names: IslandSessionPhase[]) =>
      sessions.filter((s) => names.includes(s.phase)).length
    return (
      [
        [count('thinking'), copy.thinking],
        [count('working', 'computer_use'), copy.working],
        [count('waiting_approval'), copy.waitingApproval]
      ] as const
    )
      .filter(([n]) => n > 0)
      .map(([n, label]) => `${n} ${label}`)
      .join(' · ')
  })

  const voiceCaption = $derived(
    view.voice?.transcript ||
      (voicePhase === 'speaking'
        ? copy.voiceSpeaking
        : voicePhase === 'processing'
          ? copy.voiceProcessing
          : copy.voiceListening)
  )

  function invoke(action: ComputerPillAction): void {
    void bridge?.invoke(action)
  }

  function announce(message: string): void {
    liveNote = message
    window.clearTimeout(liveClearTimer)
    liveClearTimer = window.setTimeout(() => {
      liveNote = ''
    }, 1000)
  }

  function formatModelName(raw?: string): string {
    if (!raw) return ''
    const trimmed = raw.trim()
    if (trimmed.startsWith('chatgpt:')) return trimmed.split(':').slice(2).join(':') || trimmed
    const slash = trimmed.lastIndexOf('/')
    return slash >= 0 ? trimmed.slice(slash + 1) : trimmed
  }

  function formatPillElapsed(startedAtMs: number, now: number): string {
    if (!startedAtMs || startedAtMs <= 0) return '<1m'
    const sec = Math.max(0, Math.floor((now - startedAtMs) / 1000))
    if (sec < 60) return '<1m'
    const min = Math.floor(sec / 60)
    return min < 60 ? `${min}m` : `${Math.floor(min / 60)}h`
  }

  function formatPillTokens(tokens: number): string {
    if (!tokens || tokens <= 0) return ''
    if (tokens >= 1_000_000) return `${(tokens / 1_000_000).toFixed(1)}M tok`
    if (tokens >= 1_000) return `${(tokens / 1_000).toFixed(1)}K tok`
    return `${tokens} tok`
  }

  function phaseTone(phase: IslandSessionPhase): 'working' | 'thinking' | 'warning' {
    return phase === 'thinking' ? 'thinking' : phase === 'waiting_approval' ? 'warning' : 'working'
  }

  function phaseLabel(phase: IslandSessionPhase): string {
    return phase === 'thinking'
      ? copy.thinking
      : phase === 'waiting_approval'
        ? copy.waitingApproval
        : copy.working
  }

  function chatAction(action: PendingActionSnapshot): ChatAction {
    void msgTick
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

  // `getMessage()` is not reactive, and a detail keeps its identity when the
  // language changes: `msgTick` is what renders its texts again.
  function detailTexts(detail: ChatActionDetail): { label: string; text: string } {
    void msgTick
    return { label: actionDetailLabel(detail), text: actionDetailText(detail) }
  }

  async function answerAction(
    action: PendingActionSnapshot,
    payload: { approve?: boolean; remember?: boolean; choiceId?: string }
  ): Promise<void> {
    if (busyActions[action.actionId]) return
    busyActions[action.actionId] = true
    const sent = await bridge
      ?.invoke({
        action: 'respond_action',
        actionId: action.actionId,
        conversationId: action.conversationId,
        ...payload
      })
      .catch(() => false)
    if (sent === false) delete busyActions[action.actionId]
  }

  function clearHoverTimers(): void {
    window.clearTimeout(hoverOpenTimer)
    window.clearTimeout(hoverCloseTimer)
    hoverOpenTimer = hoverCloseTimer = undefined
  }

  function cancelDrawerMotion(): void {
    drawerMotion?.cancel()
    drawerMotion = undefined
    closingOnHover = false
  }

  function animateDrawer(open: boolean, s: ComputerPillView): Animation | undefined {
    cancelDrawerMotion()
    if (reducedMotion.matches || !wrapEl) return
    const notch = s.presentation === 'notch'
    const height = notch ? (s.notchHeight ?? PILL_LAYOUT.notchMinHeight) : PILL_LAYOUT.floatingHeader
    const radius = notch ? '0 0 22px 22px' : '27px'
    const scale = notch && s.notchWidth ? 1 : 5 / 6
    const compact = {
      clipPath: `inset(0 0 calc(100% - ${height}px) round ${radius})`,
      transform: `scaleX(${scale})`
    }
    const full = { clipPath: 'inset(-10px -12px -14px round 22px)', transform: 'scaleX(1)' }
    const motion = wrapEl.animate(open ? [compact, full] : [full, compact], {
      duration: open ? 230 : 160,
      easing: open ? 'cubic-bezier(.2,.8,.2,1)' : 'cubic-bezier(.4,0,.3,1)',
      fill: open ? 'none' : 'forwards'
    })
    drawerMotion = motion
    return motion
  }

  function closeDrawer(source: 'click' | 'hover'): void {
    const close = () => invoke({ action: 'toggle_drawer', expanded: false, source })
    const motion = animateDrawer(false, view)
    if (!motion) return close()
    closingOnHover = source === 'hover'
    motion.onfinish = () => {
      if (drawerMotion !== motion) return
      openedByHover = false
      close()
    }
  }

  function naturalHeight(): number {
    if (!bodyEl || !pillEl || !headerEl) return 0
    const style = getComputedStyle(bodyEl)
    const children = [...bodyEl.children].filter(
      (c): c is HTMLElement => c instanceof HTMLElement && !c.hidden
    )
    const scrolled = children
      .filter((c) => c.matches('.detail, .session-list'))
      .reduce((sum, c) => sum + c.scrollHeight - c.clientHeight, 0)
    return (
      pillEl.offsetHeight -
      pillEl.clientHeight +
      headerEl.offsetHeight +
      parseFloat(style.paddingTop) +
      parseFloat(style.paddingBottom) +
      parseFloat(style.rowGap) * Math.max(0, children.length - 1) +
      children.reduce((sum, c) => sum + c.offsetHeight, 0) +
      scrolled
    )
  }

  function scheduleCardResize(): void {
    if (resizeFrame !== undefined || !bodyEl || bodyEl.hidden) return
    resizeFrame = window.requestAnimationFrame(() => {
      resizeFrame = undefined
      if (dragging) return
      const promptActive = isPrompt && Boolean(view.promptId)
      const drawerActive = showsDrawer || showsVoiceBody
      if (!promptActive && !drawerActive) return

      const padY = presentation === 'notch' ? PILL_LAYOUT.notchPadY : PILL_LAYOUT.floatingPadY
      const height = Math.ceil(naturalHeight()) + padY
      const key = promptActive
        ? `prompt:${view.promptId}:${height}`
        : `drawer:${presentation}:${sessions.length}:${pendingTotal}:${height}`
      if (height <= 0 || key === lastReportedResizeKey) return
      lastReportedResizeKey = key
      if (promptActive && view.promptId) {
        invoke({ action: 'resize', promptId: view.promptId, height })
      } else {
        invoke({ action: 'resize', drawer: true, height })
      }
    })
  }

  function syncDocumentRoot(s: ComputerPillView): void {
    const pres = s.presentation ?? 'floating'
    const nw = pres === 'notch' ? Math.max(0, s.notchWidth ?? 0) : 0
    const nh = Math.max(PILL_LAYOUT.notchMinHeight, s.notchHeight ?? 0)
    const c = computerPillCopy(s.language)
    const root = document.documentElement
    root.lang = c.langTag
    root.dir = c.dir
    root.dataset.theme = s.theme
    root.dataset.presentation = pres
    root.dataset.mode = s.mode
    root.dataset.hasNotch = nw > 0 ? 'true' : 'false'
    root.style.setProperty('--notch-width', `${nw}px`)
    root.style.setProperty('--notch-height', `${nh}px`)
    root.style.setProperty('--floating-height', `${PILL_LAYOUT.floatingHeader}px`)
    root.style.setProperty(
      '--window-pad',
      `${pres === 'notch' ? PILL_LAYOUT.notchPadY : PILL_LAYOUT.floatingPadY}px`
    )
    root.style.setProperty('--voice-level', String(Math.max(0, Math.min(1, s.voice?.level ?? 0))))
  }

  function applyState(next: ComputerPillView, initial = false): void {
    const prev = initial ? null : view
    const wasExpanded = !initial && expanded
    const prevPending = prev
      ? (prev.sessions ?? []).reduce((n, s) => n + (s.pendingActions?.length ?? 0), 0)
      : 0
    const nextPending = (next.sessions ?? []).reduce(
      (n, s) => n + (s.pendingActions?.length ?? 0),
      0
    )
    const nextPres = next.presentation ?? 'floating'
    const nextDrawer =
      Boolean(next.drawerExpanded) && (next.mode === 'sessions' || next.mode === 'executing')
    const nextVoice = next.mode === 'voice' && voicePanelOpen(next)
    const nextPrompt = next.mode === 'lease_prompt' || next.mode === 'confirming'
    const nextExpanded = nextPrompt || nextDrawer || nextVoice
    const changedPresentation = Boolean(prev && (prev.presentation ?? 'floating') !== nextPres)

    if ((next.promptId ?? '') !== lastPromptId) {
      lastPromptId = next.promptId ?? ''
      multi = false
      selected = []
    }
    if (next.language !== wantedMessages) {
      const lang = (wantedMessages = next.language)
      void loadMessages(lang)
        .then(() => {
          msgTick++
          scheduleCardResize()
        })
        .catch(() => {})
    }
    if (
      !nextExpanded ||
      changedPresentation ||
      prev?.mode !== next.mode ||
      prev?.pinned !== next.pinned ||
      nextPending > prevPending
    ) {
      cancelDrawerMotion()
    }
    if (next.mode !== 'sessions' || next.pinned || nextPending > 0) {
      clearHoverTimers()
      openedByHover = false
    }

    view = next
    syncDocumentRoot(next)

    void tick().then(() => {
      if (!showsVoiceBody) {
        lastCaption = ''
      } else if (transcriptEl && voiceCaption !== lastCaption) {
        lastCaption = voiceCaption
        transcriptEl.scrollTop = transcriptEl.scrollHeight
      }
      if (!nextExpanded || changedPresentation) lastReportedResizeKey = ''
      if (nextExpanded) scheduleCardResize()
      if (!wasExpanded && nextExpanded) {
        animateDrawer(true, next)
      } else if (changedPresentation && !reducedMotion.matches) {
        wrapEl?.animate([{ transform: 'scale(.96, .9)' }, { transform: 'scale(1)' }], {
          duration: 200,
          easing: 'cubic-bezier(.2,.8,.2,1)'
        })
      }
    })
  }

  function flushDrag(): void {
    moveFrame = undefined
    if (pendingX || pendingY) {
      invoke({ action: 'move_by', dx: pendingX, dy: pendingY })
      pendingX = pendingY = 0
    }
  }

  function onHandlePointerDown(event: PointerEvent): void {
    if (event.button !== 0 || !dragHandleEl) return
    pointerDown = true
    clearHoverTimers()
    cancelDrawerMotion()
    dragging = false
    suppressClick = false
    window.clearTimeout(suppressClickTimer)
    startScreenX = lastScreenX = event.screenX
    startScreenY = lastScreenY = event.screenY
    dragHandleEl.setPointerCapture(event.pointerId)
  }

  function onHandlePointerMove(event: PointerEvent): void {
    if (!pointerDown || !dragHandleEl?.hasPointerCapture(event.pointerId)) return
    if (!dragging && Math.hypot(event.screenX - startScreenX, event.screenY - startScreenY) < 4) {
      return
    }
    if (!dragging) {
      dragging = true
      invoke({ action: 'drag_start' })
    }
    pendingX += event.screenX - lastScreenX
    pendingY += event.screenY - lastScreenY
    lastScreenX = event.screenX
    lastScreenY = event.screenY
    moveFrame ??= window.requestAnimationFrame(flushDrag)
  }

  function onHandleLostCapture(): void {
    pointerDown = false
    if (!dragging) return
    if (moveFrame !== undefined) window.cancelAnimationFrame(moveFrame)
    flushDrag()
    dragging = false
    invoke({ action: 'drag_end' })
    scheduleCardResize()
    suppressClick = true
    window.clearTimeout(suppressClickTimer)
    suppressClickTimer = window.setTimeout(() => {
      suppressClick = false
    }, 0)
  }

  function onHandleClick(): void {
    if (suppressClick) {
      suppressClick = false
      window.clearTimeout(suppressClickTimer)
      return
    }
    if (view.mode === 'voice') {
      if (voicePhase === 'listening') invoke({ action: 'voice_toggle' })
      else if (voicePhase === 'speaking') invoke({ action: 'voice_cancel' })
      return
    }
    if (view.mode === 'sessions') {
      const open = openedByHover || !view.drawerExpanded
      openedByHover = false
      clearHoverTimers()
      if (open) invoke({ action: 'toggle_drawer', expanded: open, source: 'click' })
      else closeDrawer('click')
      return
    }
    if (view.mode === 'executing' && sessions.length > 0) {
      openedByHover = false
      clearHoverTimers()
      if (view.drawerExpanded) closeDrawer('click')
      else invoke({ action: 'toggle_drawer', expanded: true, source: 'click' })
      return
    }
    dockIndex = (dockIndex + 1) % DOCK_ORDER.length
    const next = DOCK_ORDER[dockIndex]!
    invoke({ action: 'dock', position: next })
    announce(copy.docked[next])
  }

  function onHandleKeyDown(event: KeyboardEvent): void {
    const moves: Record<string, [number, number, string]> = {
      ArrowLeft: [-20, 0, copy.movedLeft],
      ArrowRight: [20, 0, copy.movedRight],
      ArrowUp: [0, -20, copy.movedUp],
      ArrowDown: [0, 20, copy.movedDown]
    }
    const entry = moves[event.key]
    if (!entry) return
    event.preventDefault()
    invoke({ action: 'move_by', dx: entry[0], dy: entry[1] })
    announce(entry[2])
  }

  function canHoverOpen(): boolean {
    return (
      !dragging &&
      view.mode === 'sessions' &&
      !view.drawerExpanded &&
      view.hoverExpand !== false
    )
  }

  function openOnRest(): void {
    window.clearTimeout(hoverOpenTimer)
    hoverOpenTimer = window.setTimeout(() => {
      hoverOpenTimer = undefined
      if (!canHoverOpen() || actionsEl?.querySelector('button:hover')) return
      openedByHover = true
      invoke({ action: 'toggle_drawer', expanded: true, source: 'hover' })
    }, HOVER_OPEN_DELAY_MS)
  }

  function onPillPointerEnter(): void {
    if (closingOnHover) cancelDrawerMotion()
    window.clearTimeout(hoverCloseTimer)
    hoverCloseTimer = undefined
    if (canHoverOpen()) openOnRest()
  }

  function onPillPointerMove(): void {
    if (hoverOpenTimer !== undefined) openOnRest()
  }

  function onPillPointerLeave(): void {
    window.clearTimeout(hoverOpenTimer)
    hoverOpenTimer = undefined
    if (
      dragging ||
      !openedByHover ||
      view.mode !== 'sessions' ||
      !view.drawerExpanded ||
      view.pinned ||
      pendingTotal > 0
    ) {
      return
    }
    window.clearTimeout(hoverCloseTimer)
    hoverCloseTimer = window.setTimeout(() => {
      hoverCloseTimer = undefined
      if (dragging || !openedByHover || !view.drawerExpanded || view.pinned || pendingTotal > 0) {
        return
      }
      closeDrawer('hover')
    }, HOVER_CLOSE_DELAY_MS)
  }

  function toggleLeaseWindow(index: number): void {
    if (!view.promptId) return
    if (!multi) {
      invoke({ action: 'resolve_prompt', promptId: view.promptId, response: index })
      return
    }
    const at = selected.indexOf(index)
    if (at >= 0) selected = selected.filter((i) => i !== index)
    else if (selected.length < MAX_LEASE_WINDOWS) selected = [...selected, index]
    void tick().then(scheduleCardResize)
  }

  $effect(() => {
    if (!(showsDrawer || showsVoiceBody) || sessions.length === 0) return
    nowMs = Date.now()
    const id = window.setInterval(() => {
      nowMs = Date.now()
    }, 5_000)
    return () => window.clearInterval(id)
  })

  onMount(() => {
    const cleanups: Array<() => void> = []
    if (typeof ResizeObserver === 'function' && pillEl) {
      const ro = new ResizeObserver(() => scheduleCardResize())
      ro.observe(pillEl)
      cleanups.push(() => ro.disconnect())
    }
    if (navigator.platform.startsWith('Win')) {
      const onDocMove = (event: PointerEvent) => {
        if (dragging || !pillEl) return
        const target = event.target as Node | null
        const ignore = !Boolean(target && pillEl.contains(target))
        if (ignore !== mousePassthrough) {
          mousePassthrough = ignore
          invoke({ action: 'set_mouse_passthrough', ignore })
        }
      }
      document.addEventListener('pointermove', onDocMove)
      cleanups.push(() => document.removeEventListener('pointermove', onDocMove))
    }
    if (bridge) {
      cleanups.push(bridge.onState((s) => applyState(s)))
      invoke({ action: 'ready' })
    } else {
      applyState(view, true)
    }
    return () => cleanups.forEach((fn) => fn())
  })
</script>

{#snippet iconBtn(
  label: string,
  path: string,
  cls: string,
  onclick: (event: MouseEvent) => void,
  tooltip = label,
  size = 14
)}
  <button type="button" class={cls} aria-label={label} title={tooltip || undefined} {onclick}>
    <svg width={size} height={size} viewBox="0 0 24 24" fill="none" aria-hidden="true">
      <path d={path} fill="currentColor" />
    </svg>
  </button>
{/snippet}

{#snippet sessionItem(item: IslandSessionItem)}
  {@const openChat = () =>
    invoke({ action: 'focus_session', source: item.source, conversationId: item.conversationId })}
  {@const phase = phaseLabel(item.phase)}
  {@const pct = item.contextTokens > 0 ? contextPercent(item.contextTokens, item.contextWindow) : undefined}
  <div class="session-entry">
    <div
      class="session-card"
      role="button"
      tabindex="0"
      data-phase={item.phase}
      aria-label="{item.title} — {copy.openSession}"
      onclick={openChat}
      onkeydown={(e) => {
        // Keys pressed on the Stop button inside the card are not the card's.
        if (e.target !== e.currentTarget) return
        if (e.key === 'Enter' || e.key === ' ') {
          e.preventDefault()
          openChat()
        }
      }}
    >
      <span class="orb" data-tone={phaseTone(item.phase)} aria-hidden="true"></span>
      <div class="session-main">
        <div class="session-title">{item.title}</div>
        <div class="session-sub">{item.detail ? `${phase} · ${item.detail}` : phase}</div>
      </div>
      <div class="session-meta">
        <div class="meta-row">
          <span>{formatModelName(item.model)}</span>
          <span data-started-at={item.startedAtMs}>{formatPillElapsed(item.startedAtMs, nowMs)}</span>
        </div>
        <div class="meta-row">
          <span>
            {#if pct !== undefined}
              <svg viewBox="0 0 16 16" class="context-ring" aria-hidden="true">
                <circle cx="8" cy="8" r="5.5" fill="none" stroke="rgba(255,255,255,0.2)" stroke-width="2" />
                <circle
                  cx="8"
                  cy="8"
                  r="5.5"
                  fill="none"
                  stroke={pct >= 85 ? '#f59e0b' : '#38bdf8'}
                  stroke-width="2"
                  stroke-linecap="round"
                  stroke-dasharray="{((pct / 100) * RING_CIRC).toFixed(2)} {RING_CIRC.toFixed(2)}"
                />
              </svg>
              {' '}{pct}%
            {/if}
          </span>
          <span>{formatPillTokens(item.totalTokens)}</span>
          {@render iconBtn(
            copy.stopSession,
            STOP_SVG,
            'session-stop-btn',
            (e) => {
              e.stopPropagation()
              invoke({ action: 'stop_session', sessionId: item.sessionId })
            },
            copy.stopSession,
            11
          )}
        </div>
      </div>
    </div>

    {#each item.pendingActions ?? [] as action (action.actionId)}
      {@const cv = chatAction(action)}
      {@const message = isShellApproval(cv) ? '' : actionMessage(cv)}
      {@const summary = action.summary === action.command ? '' : action.summary}
      <div class="action-card" aria-busy={busyActions[action.actionId] ? 'true' : undefined}>
        <div class="action-title">{actionTitle(cv) || copy.waitingApproval}</div>
        {#if message}<p class="action-summary">{message}</p>{/if}
        {#if summary}<p class="action-summary">{summary}</p>{/if}
        {#if action.command}<pre class="action-cmd">{action.command}</pre>{/if}
        {#each cv.details ?? [] as detail}
          {@const { label, text } = detailTexts(detail)}
          {#if text && text !== action.command}
            <div class="action-detail">
              <span class="action-detail-label">{label}</span>
              {#if actionDetailIsBlock(detail)}
                <pre class="action-cmd">{text}</pre>
              {:else}
                <span class="action-detail-text">{text}</span>
              {/if}
            </div>
          {/if}
        {/each}
        {#if action.kind === 'choice' && action.choices?.length}
          <div class="action-choice-list">
            {#each action.choices as choice (choice.id)}
              {#if choice.requiresInput}
                <button
                  type="button"
                  class="action-btn"
                  title={choice.description || undefined}
                  onclick={openChat}
                >
                  {choice.label} · {copy.answerInChat}
                </button>
              {:else}
                <button
                  type="button"
                  class="action-btn primary"
                  title={choice.description || undefined}
                  onclick={() => void answerAction(action, { choiceId: choice.id })}
                >
                  {choice.label}
                </button>
              {/if}
            {/each}
          </div>
        {:else}
          <div class="action-buttons">
            <button
              type="button"
              class="action-btn danger"
              onclick={() => void answerAction(action, { approve: false })}
            >
              {actionDenyLabel(cv) || copy.deny}
            </button>
            {#if action.rememberLabel}
              <button
                type="button"
                class="action-btn"
                onclick={() => void answerAction(action, { approve: true, remember: true })}
              >
                {actionRememberLabel(cv) || copy.alwaysAllow}
              </button>
            {/if}
            <button
              type="button"
              class="action-btn primary"
              onclick={() => void answerAction(action, { approve: true })}
            >
              {actionApproveLabel(cv) || copy.approve}
            </button>
          </div>
        {/if}
      </div>
    {/each}
  </div>
{/snippet}

<div class="island-wrap" id="island-wrap" bind:this={wrapEl}>
  <section
    class="pill"
    id="pill"
    bind:this={pillEl}
    class:expanded
    class:prompt={isPrompt}
    data-mode={view.mode}
    data-accent={view.accent}
    data-presentation={presentation}
    data-snapping={view.snappingPreview ? 'true' : 'false'}
    aria-label="Anda Dynamic Island"
    onpointerenter={onPillPointerEnter}
    onpointermove={onPillPointerMove}
    onpointerleave={onPillPointerLeave}
  >
    <div class="header" id="pill-header" bind:this={headerEl}>
      <button
        type="button"
        class="drag-handle"
        id="drag-handle"
        bind:this={dragHandleEl}
        class:dragging
        aria-label={copy.dragHandle}
        aria-expanded={expanded}
        onpointerdown={onHandlePointerDown}
        onpointermove={onHandlePointerMove}
        onlostpointercapture={onHandleLostCapture}
        onclick={onHandleClick}
        onkeydown={onHandleKeyDown}
      >
        <span class="orb" id="header-orb" data-tone={orbTone} aria-hidden="true"></span>
        <span class="copy" id="header-copy">
          <span class="title" id="pill-title">{headerText.title}</span>
          <span class="subtitle" id="pill-subtitle">{headerText.subtitle}</span>
        </span>
      </button>
      <div class="notch-spacer" id="notch-spacer" aria-hidden="true"></div>
      <div class="actions" id="pill-actions" bind:this={actionsEl}>
        {#if view.mode === 'voice'}
          {#if voicePhase === 'listening' || voicePhase === 'speaking'}
            <div class="voice-bars" data-phase={voicePhase} aria-hidden="true">
              {#each { length: 5 } as _}<span class="voice-bar"></span>{/each}
            </div>
          {/if}
          {#if voicePhase === 'listening' && !handsFree}
            {#if !showsVoiceBody}
              {@render iconBtn(
                copy.voiceHandsFree,
                HANDS_FREE_SVG,
                'icon-btn',
                () => invoke({ action: 'voice_toggle', continuous: true }),
                copy.voiceHandsFree,
                13
              )}
            {/if}
            {@render iconBtn(
              copy.voiceStop,
              CHECK_SVG,
              'icon-btn mic-live',
              () => invoke({ action: 'voice_toggle' }),
              hotkey ? `${copy.voiceStop} · ${hotkey}` : copy.voiceStop,
              13
            )}
          {/if}
          {@render iconBtn(
            copy.voiceCancel,
            CLOSE_SVG,
            'icon-btn stop',
            () => invoke({ action: 'voice_cancel' }),
            copy.voiceCancel,
            13
          )}
        {:else}
          {#if voicePhase === 'listening'}
            {@const micLabel = handsFree ? copy.voiceCancel : copy.voiceStop}
            {@render iconBtn(
              micLabel,
              MIC_SVG,
              'icon-btn mic-live',
              () => invoke({ action: handsFree ? 'voice_cancel' : 'voice_toggle' }),
              micLabel,
              13
            )}
          {/if}
          {#if showsDrawer}
            {@const nextPres = presentation === 'notch' ? 'floating' : 'notch'}
            {@const presLabel = presentation === 'notch' ? copy.detachToPill : copy.snapToNotch}
            {@const pinLabel = view.pinned ? copy.unpinDrawer : copy.pinDrawer}
            {@render iconBtn(
              presLabel,
              presentation === 'notch' ? DETACH_SVG : DOCK_TOP_SVG,
              'icon-btn',
              () => {
                invoke({ action: 'set_presentation', presentation: nextPres })
                announce(nextPres === 'notch' ? copy.snappedToNotch : copy.detachedToPill)
              },
              presLabel,
              13
            )}
            {@render iconBtn(
              pinLabel,
              PIN_SVG,
              view.pinned ? 'icon-btn active' : 'icon-btn',
              () => {
                openedByHover = false
                invoke({ action: 'toggle_pin' })
              },
              pinLabel,
              13
            )}
            {@render iconBtn(
              copy.collapseDrawer,
              CHEVRON_UP_SVG,
              'icon-btn',
              () => {
                openedByHover = false
                clearHoverTimers()
                closeDrawer('click')
              },
              copy.collapseDrawer,
              15
            )}
          {/if}
          {#if view.mode === 'sessions'}
            {#if !showsDrawer}
              {#if sessions.length === 0}
                {@render iconBtn(
                  copy.voiceStart,
                  MIC_SVG,
                  'icon-btn',
                  () => invoke({ action: 'voice_toggle' }),
                  hotkey ? `${copy.voiceStart} · ${hotkey}` : copy.voiceStart,
                  13
                )}
                {@render iconBtn(
                  copy.expand,
                  EXPAND_SVG,
                  'icon-btn',
                  () => invoke({ action: 'expand_main' }),
                  copy.openAnda,
                  13
                )}
              {:else}
                <span class={pendingTotal > 0 ? 'wing-count pending' : 'wing-count'}>
                  {pendingTotal > 0 ? copy.pendingCount(pendingTotal) : copy.sessionsCount(sessions.length)}
                </span>
                {#if presentation === 'floating'}
                  {@render iconBtn(
                    copy.voiceStart,
                    MIC_SVG,
                    'icon-btn',
                    () => invoke({ action: 'voice_toggle' }),
                    copy.voiceStart,
                    13
                  )}
                {/if}
              {/if}
            {/if}
          {:else if ended}
            <button
              type="button"
              class="text-pill-btn"
              onclick={() => invoke({ action: 'expand_main' })}
            >
              {copy.openAnda}
            </button>
          {:else}
            {#if presentation === 'floating' && !showsDrawer}
              {@render iconBtn(
                copy.expand,
                EXPAND_SVG,
                'icon-btn',
                () => invoke({ action: 'expand_main' }),
                copy.expand
              )}
            {/if}
            {@render iconBtn(
              `${copy.stop} (${hotkey})`,
              STOP_SVG,
              'icon-btn stop',
              () => invoke({ action: 'stop' }),
              `${copy.stop} · ${hotkey}`
            )}
          {/if}
        {/if}
      </div>
    </div>

    <div class="body" id="pill-body" bind:this={bodyEl} hidden={!expanded}>
      {#if showsDrawer}
        <div class="session-list">
          {#if sessions.length === 0}
            <div class="empty-sessions">{copy.noActiveSessions}</div>
          {/if}
          {#each sessions as item (item.sessionId)}
            {@render sessionItem(item)}
          {/each}
        </div>
        <div class="drawer-footer">
          <span>{copy.sessionsCount(sessions.length)}</span>
          <div class="drawer-footer-right">
            <span class="phase-summary">{phaseSummary}</span>
            {@render iconBtn(copy.voiceStart, MIC_SVG, 'icon-btn', () => invoke({ action: 'voice_toggle' }), copy.voiceStart, 13)}
            {@render iconBtn(copy.refresh, REFRESH_SVG, 'icon-btn', () => invoke({ action: 'refresh_sessions' }), copy.refresh, 13)}
            {@render iconBtn(copy.expand, EXPAND_SVG, 'icon-btn', () => invoke({ action: 'expand_main' }), copy.expand, 13)}
            {@render iconBtn(copy.settings, SETTINGS_SVG, 'icon-btn', () => invoke({ action: 'open_settings' }), copy.settings, 13)}
          </div>
        </div>
      {:else if showsVoiceBody}
        {@const failed = voicePhase === 'error'}
        <div class="voice-panel">
          {#if view.voice?.error}
            <p class="voice-error">{view.voice.error}</p>
          {/if}
          {#if !failed}
            <p
              class="voice-transcript"
              class:placeholder={!view.voice?.transcript}
              bind:this={transcriptEl}
            >
              {voiceCaption}
            </p>
          {/if}
          <div class="voice-footer">
            <span class="hotkey-hint">{failed ? '' : hotkey}</span>
            <div class="voice-footer-btns">
              {#if failed && !view.voice?.available}
                <button
                  type="button"
                  class="action-btn primary"
                  onclick={() => invoke({ action: 'voice_configure' })}
                >
                  {copy.voiceConfigure}
                </button>
              {/if}
              {#if !failed && voicePhase !== 'processing'}
                <button
                  type="button"
                  class="action-btn"
                  class:primary={handsFree}
                  onclick={() => invoke({ action: 'voice_toggle', continuous: true })}
                >
                  {copy.voiceHandsFree}
                </button>
              {/if}
              {#if voicePhase === 'listening' && !handsFree}
                <button
                  type="button"
                  class="action-btn primary"
                  onclick={() => invoke({ action: 'voice_toggle' })}
                >
                  {copy.voiceStop}
                </button>
              {/if}
            </div>
          </div>
        </div>
        <div class="session-list" hidden={waitingSessions.length === 0}>
          {#each waitingSessions as item (item.sessionId)}
            {@render sessionItem(item)}
          {/each}
        </div>
      {:else if isPrompt}
        {#if view.detail}<p class="detail">{view.detail}</p>{/if}
        {#if view.preview}<pre class="preview">{view.preview}</pre>{/if}
        {#if view.mode === 'lease_prompt' && view.promptId && view.leaseOptions}
          {@const promptId = view.promptId}
          {@const options = view.leaseOptions}
          <div class="window-list">
            {#each options as option (option.index)}
              {@const name = option.title ? `${option.appName} · ${option.title}` : option.appName}
              {@const rank = selected.indexOf(option.index)}
              <button
                type="button"
                class="window-btn"
                class:recommended={!multi && option.index === 1}
                disabled={multi && rank < 0 && selected.length >= MAX_LEASE_WINDOWS}
                aria-pressed={multi ? (rank >= 0 ? 'true' : 'false') : undefined}
                title={name}
                onclick={() => toggleLeaseWindow(option.index)}
              >
                <span class="window-btn-label">{name}</span>
                <span class="window-btn-badge">{multi ? (rank >= 0 ? String(rank + 1) : '') : copy.allow}</span>
              </button>
            {/each}
          </div>
          <div class="window-selection" aria-live="polite" hidden={selected.length === 0}>
            {#each selected as index, rank (index)}
              {@const opt = options[index - 1]}
              {@const name = opt ? (opt.title ? `${opt.appName} · ${opt.title}` : opt.appName) : ''}
              <span class="window-btn-label" title={name}>{rank + 1}. {name}</span>
            {/each}
          </div>
          <div class="card-footer">
            {#if options.length > 1}
              <button
                type="button"
                class="btn"
                aria-pressed={multi ? 'true' : 'false'}
                onclick={() => {
                  multi = !multi
                  selected = []
                  void tick().then(scheduleCardResize)
                }}
              >
                {copy.selectMultiple}
              </button>
            {:else}
              <span class="hotkey-hint">{hotkey}</span>
            {/if}
            <div class="footer-buttons">
              <button
                type="button"
                class="btn danger"
                onclick={() => invoke({ action: 'resolve_prompt', promptId, response: 0 })}
              >
                {copy.deny}
              </button>
              <button
                type="button"
                class="btn primary"
                hidden={!multi}
                disabled={selected.length === 0}
                onclick={() => invoke({ action: 'resolve_prompt', promptId, response: [...selected] })}
              >
                {copy.allow} ({selected.length}/{MAX_LEASE_WINDOWS})
              </button>
            </div>
          </div>
        {:else if view.mode === 'confirming' && view.promptId}
          {@const promptId = view.promptId}
          <div class="card-footer">
            <span class="hotkey-hint">{hotkey}</span>
            <div class="footer-buttons">
              <button
                type="button"
                class="btn danger"
                onclick={() => invoke({ action: 'resolve_prompt', promptId, response: 0 })}
              >
                {copy.denyAndStop}
              </button>
              <button
                type="button"
                class="btn primary"
                onclick={() => invoke({ action: 'resolve_prompt', promptId, response: 1 })}
              >
                {copy.approveOnce}
              </button>
            </div>
          </div>
        {/if}
      {/if}
    </div>
  </section>
</div>
<div class="visually-hidden" id="live-status" aria-live="polite">{liveNote}</div>
