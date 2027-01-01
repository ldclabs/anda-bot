/**
 * Unified Dynamic Island & Floating Pill controller for Anda Desktop.
 *
 * Interaction & OS Contract:
 * - Two seamless presentations:
 *   1. `notch`: Docked flush at `y = display.bounds.y` (top edge / MacBook hardware
 *      camera notch) with SVG concave top-corner ears and automatic physical-notch
 *      clearance so left/right wings never collide with the camera cutout.
 *   2. `floating`: Detached rounded pill (`border-radius: 9999px`) freely draggable
 *      across the screen; dragging near top-center magnetically snaps it back into
 *      `notch` mode, and pulling down past the detach threshold pops it back out.
 * - Uses `focusable: false` (macOS `NSPanel` / Windows `WS_EX_NOACTIVATE`) so
 *   clicking Stop, Expand, Pin, Approve, or a session card never steals keyboard
 *   focus from the active app unless the user explicitly jumps to Anda.
 * - Keeps `closable` enabled so `autoUpdater.quitAndInstall()` never hangs, and
 *   uses `skipTransformProcessType: true` so macOS preserves Anda's Dock icon.
 * - Priority layering: Computer Use prompts & active leases take visual priority
 *   over the ambient Live Sessions island, while keeping running sessions inspectable
 *   in the expandable drawer and seamlessly returning to `sessions` mode afterward.
 */

import { BrowserWindow, screen } from 'electron'
import { randomUUID } from 'node:crypto'
import { join } from 'node:path'
import type {
  ComputerPillAccent,
  ComputerPillAction,
  ComputerPillDock,
  ComputerPillView,
  ComputerPillWindowOption,
  DisplayNotchInfo,
  IslandPresentation,
  IslandSessionItem,
  IslandVoiceState
} from '../shared/computer'
import { voicePanelOpen } from '../shared/computer'
import { computerPillCopy } from '../shared/computer-pill-i18n'
import type { HudBounds } from './computer-hud'

const SHADOW_PAD_X = 24
const SHADOW_PAD_Y = 24
const EAR_PAD_X = 16
const COMPACT_WIDTH = 360 + SHADOW_PAD_X
const COMPACT_HEIGHT = 56 + SHADOW_PAD_Y
const CARD_WIDTH = 416 + SHADOW_PAD_X
const DRAWER_FLOATING_WIDTH = 432 + SHADOW_PAD_X
const DRAWER_NOTCH_MIN_WIDTH = 448 + EAR_PAD_X * 2
const NOTCH_WING_WIDTH = 138
const NOTCH_MIN_HEIGHT = 36
const DRAWER_MAX_HEIGHT = 520
const DODGE_BUFFER_PX = 22
const TOP_MARGIN_PX = 10
const SIDE_MARGIN_PX = 16
const BOTTOM_MARGIN_PX = 16
const DETACH_THRESHOLD_PX = 28
const SNAP_CENTER_TOLERANCE_PX = 220
// Lets a prompt outlive its deadline by a moment, so the caller sees it as expired.
const PROMPT_EXPIRY_GRACE_MS = 50
const DODGE_DOCKS: ComputerPillDock[] = ['top-right', 'top-left', 'bottom-center', 'top-center']

export interface ComputerPillHost {
  mainWindow: () => BrowserWindow | null
  panelWindows?: () => BrowserWindow[]
  showMainWindow?: () => void
  shouldCollapseToPill?: () => boolean
  showLiveIsland?: () => boolean
  keepVisibleWhenIdle?: () => boolean
  islandMode?: () => IslandPresentation
  hoverExpand?: () => boolean
  islandPinned?: () => boolean
  voiceShortcut?: () => string | undefined
  onPresentationChange?: (presentation: IslandPresentation) => void
  onPinnedChange?: (pinned: boolean) => void
  onFocusSession?: (source: string, conversationId: number) => void
  onStopSession?: (sessionId: string) => void
  onRespondAction?: (payload: {
    actionId: string
    conversationId: number
    approve?: boolean
    remember?: boolean
    choiceId?: string
  }) => Promise<boolean>
  onRefreshSessions?: () => void
  onOpenSettings?: () => void
  onVoiceToggle?: (continuous: boolean) => void
  onVoiceCancel?: () => void
  onVoiceConfigure?: () => void
  theme?: () => 'system' | 'light' | 'dark'
  language?: () => string
  pillUrl?: () => string
  onStop: () => void
}

interface PendingPrompt {
  id: string
  resolve: (value: { response: number }) => void
  timer?: NodeJS.Timeout
}

interface DisplayRect {
  x: number
  y: number
  width: number
  height: number
}

interface DisplayGeometry {
  bounds: DisplayRect
  workArea: DisplayRect
  notchWidth: number
  notchHeight: number
}

function defaultDisplayRect(): DisplayRect {
  try {
    const primary = screen?.getPrimaryDisplay?.()
    if (primary?.workArea) return primary.workArea
  } catch {
    // headless test fallback
  }
  return { x: 0, y: 0, width: 1440, height: 900 }
}

function displayFor(bounds?: HudBounds): {
  bounds: DisplayRect
  workArea: DisplayRect
  internal: boolean
} {
  try {
    const matched =
      bounds && screen?.getDisplayMatching
        ? screen.getDisplayMatching({
            x: Math.round(bounds.x),
            y: Math.round(bounds.y),
            width: Math.max(1, Math.round(bounds.width)),
            height: Math.max(1, Math.round(bounds.height))
          })
        : screen?.getPrimaryDisplay?.()
    if (matched?.workArea) {
      return {
        bounds: matched.bounds ?? matched.workArea,
        workArea: matched.workArea,
        internal: matched.internal === true
      }
    }
  } catch {
    // fall back to default display
  }
  const fallback = defaultDisplayRect()
  return { bounds: fallback, workArea: fallback, internal: false }
}

function dockPosition(
  area: DisplayRect,
  width: number,
  height: number,
  dock: ComputerPillDock
): { x: number; y: number } {
  switch (dock) {
    case 'top-right':
      return {
        x: Math.round(area.x + area.width - width - SIDE_MARGIN_PX),
        y: Math.round(area.y + TOP_MARGIN_PX)
      }
    case 'top-left':
      return {
        x: Math.round(area.x + SIDE_MARGIN_PX),
        y: Math.round(area.y + TOP_MARGIN_PX)
      }
    case 'bottom-center':
      return {
        x: Math.round(area.x + (area.width - width) / 2),
        y: Math.round(area.y + area.height - height - BOTTOM_MARGIN_PX)
      }
    case 'top-center':
    default:
      return {
        x: Math.round(area.x + (area.width - width) / 2),
        y: Math.round(area.y + TOP_MARGIN_PX)
      }
  }
}

function pointNearRect(px: number, py: number, rect: DisplayRect, buffer: number): boolean {
  return (
    px >= rect.x - buffer &&
    px <= rect.x + rect.width + buffer &&
    py >= rect.y - buffer &&
    py <= rect.y + rect.height + buffer
  )
}

function clampRectToArea(
  x: number,
  y: number,
  width: number,
  height: number,
  area: DisplayRect
): { x: number; y: number } {
  const maxX = area.x + Math.max(0, area.width - width)
  const maxY = area.y + Math.max(0, area.height - height)
  return {
    x: Math.round(Math.max(area.x, Math.min(x, maxX))),
    y: Math.round(Math.max(area.y, Math.min(y, maxY)))
  }
}

export class ComputerPillController {
  private pillWindow: BrowserWindow | null = null
  private ready = false
  private currentView: ComputerPillView | null = null
  private currentBounds: DisplayRect | null = null
  private currentMaxHeight = COMPACT_HEIGHT
  private activeArea: DisplayRect = defaultDisplayRect()
  private activeDisplayBounds: DisplayRect = defaultDisplayRect()
  private activeNotchWidth = 0
  private activeNotchHeight = 0
  private displayNotches: DisplayNotchInfo[] = []
  private currentDock: ComputerPillDock = 'top-center'
  /** Active presentation: `'notch'` (docked to screen top edge) or `'floating'` (free pill). */
  private presentation: IslandPresentation
  /** Temporarily detached during Computer Use pointer dodging without overwriting user preference. */
  private dodgedFromNotch = false
  /** Where the user dragged the floating pill; stays there until snapped, docked, or dodged. */
  private moved: { x: number; y: number } | null = null
  private notchPullY = 0
  private snappingPreview = false
  private computerActive = false
  private drawerExpanded = false
  private autoExpandedForApproval = false
  private pinned = false
  private surfacedApprovalIds = new Set<string>()
  private liveSessions: IslandSessionItem[] = []
  private voiceState: IslandVoiceState = {
    available: false,
    phase: 'idle',
    continuous: false,
    level: 0
  }
  private pendingPrompt: PendingPrompt | null = null
  private stashedWindows = new Set<BrowserWindow>()
  private stashedMain = false
  private restoreTimer?: NodeJS.Timeout

  constructor(private readonly host: ComputerPillHost) {
    // Keep floating default when callers (such as unit tests) do not configure an island mode.
    this.presentation = host.islandMode?.() ?? 'floating'
    this.pinned = host.islandPinned?.() ?? false
    if (this.pinned) this.drawerExpanded = true
  }

  isCollapsedModeEnabled(): boolean {
    return this.host.shouldCollapseToPill?.() ?? true
  }

  isLiveIslandEnabled(): boolean {
    return this.host.showLiveIsland?.() ?? false
  }

  isKeepVisibleWhenIdle(): boolean {
    return this.isLiveIslandEnabled() && (this.host.keepVisibleWhenIdle?.() ?? false)
  }

  syncVisibility(): void {
    this.setLiveSessions(this.liveSessions)
  }

  currentPresentation(): IslandPresentation {
    return this.presentation
  }

  isDrawerExpanded(): boolean {
    return this.drawerExpanded
  }

  setDisplayNotches(notches: DisplayNotchInfo[]): void {
    this.displayNotches = Array.isArray(notches) ? notches : []
    if (this.currentView && this.presentation === 'notch') {
      this.refreshCurrentLayout()
    }
  }

  setPreferredPresentation(presentation: IslandPresentation, persist = false): void {
    if (presentation !== 'notch' && presentation !== 'floating') return
    this.presentation = presentation
    this.dodgedFromNotch = false
    this.snappingPreview = false
    this.notchPullY = 0
    if (presentation === 'notch') {
      this.moved = null
    }
    if (persist) {
      this.host.onPresentationChange?.(presentation)
    }
    if (this.currentView) {
      this.refreshCurrentLayout()
    }
  }

  setPreferredPinned(pinned: boolean, persist = false): void {
    this.pinned = Boolean(pinned)
    if (this.pinned) {
      this.drawerExpanded = true
      this.autoExpandedForApproval = false
    }
    if (persist) {
      this.host.onPinnedChange?.(this.pinned)
    }
    this.refreshOrHideEmpty()
  }

  setVoiceState(voice: IslandVoiceState): void {
    this.voiceState = {
      available: Boolean(voice.available),
      phase: voice.phase,
      continuous: Boolean(voice.continuous),
      level: Number.isFinite(voice.level) ? Math.max(0, Math.min(1, voice.level)) : 0,
      transcript: voice.transcript,
      error: voice.error,
      shortcut: voice.shortcut
    }
    if (this.computerActive && this.currentView) {
      this.currentView = this.decorateView(this.currentView)
      this.pushState()
      return
    }
    if (this.voiceState.phase !== 'idle') {
      const shown = this.currentView
      const next = this.buildVoiceView()
      // Fast-path live amplitude and caption ticks without calling setBounds on every audio frame.
      if (
        shown?.mode === 'voice' &&
        shown.voice?.phase === this.voiceState.phase &&
        voicePanelOpen(shown) === voicePanelOpen(next)
      ) {
        this.currentView = next
        this.pushState()
        return
      }
      this.updateView(next)
      return
    }
    if (this.currentView?.mode === 'voice') {
      this.drawerExpanded = this.pinned || this.autoExpandedForApproval
      if (
        this.isLiveIslandEnabled() &&
        (this.liveSessions.length > 0 || this.pinned || this.isKeepVisibleWhenIdle())
      ) {
        this.renderSessionsView()
      } else {
        this.hideWindowOnly()
      }
      return
    }
    if (this.currentView) {
      this.currentView = this.decorateView(this.currentView)
      this.pushState()
    }
  }

  setLiveSessions(sessions: IslandSessionItem[]): void {
    this.liveSessions = sessions
    const approvalIds = sessions.flatMap((s) => (s.pendingActions ?? []).map((a) => a.actionId))
    // The step bar shows new approvals too: Anda's own windows are hidden during a task. A card
    // that waits for an answer goes first, and the approvals open after it.
    const canSurface = !this.computerActive || this.currentView?.mode === 'executing'
    const hasNewApproval =
      canSurface && approvalIds.some((id) => !this.surfacedApprovalIds.has(id))
    this.surfacedApprovalIds = new Set(
      canSurface ? approvalIds : approvalIds.filter((id) => this.surfacedApprovalIds.has(id))
    )
    // Auto-surface new pending approvals once so the user can act without leaving their window.
    if (hasNewApproval && !this.drawerExpanded) {
      this.drawerExpanded = true
      this.autoExpandedForApproval = true
    } else if (approvalIds.length === 0 && this.autoExpandedForApproval) {
      this.drawerExpanded = this.pinned
      this.autoExpandedForApproval = false
    }

    if (this.computerActive && this.currentView) {
      this.refreshCurrentLayout()
      return
    }
    if (this.currentView?.mode === 'voice') {
      this.refreshCurrentLayout()
      return
    }
    if (!this.isLiveIslandEnabled()) {
      if (this.currentView?.mode === 'sessions') {
        this.drawerExpanded = false
        this.hideWindowOnly()
      }
      return
    }
    if (sessions.length === 0) {
      if (this.pinned && this.currentView?.mode === 'sessions') {
        this.renderSessionsView()
        return
      }
      if (this.isKeepVisibleWhenIdle()) {
        if (this.pinned) this.drawerExpanded = true
        this.renderSessionsView()
        return
      }
      this.drawerExpanded = false
      if (this.currentView?.mode === 'sessions') {
        this.hideWindowOnly()
      }
      return
    }
    if (this.pinned) this.drawerExpanded = true
    this.renderSessionsView()
  }

  /**
   * True when the host environment supports a real non-activating Electron BrowserWindow
   * for inline lease & confirmation cards (falls back cleanly to native dialogs in headless
   * Vitest mocks or when the user disables pill collapse).
   */
  supportsInlinePrompts(): boolean {
    if (!this.isCollapsedModeEnabled()) return false
    const win = this.ensureWindow()
    return Boolean(
      win &&
        typeof win.loadURL === 'function' &&
        typeof win.setBounds === 'function' &&
        win.webContents &&
        typeof win.webContents.send === 'function'
    )
  }

  webContentsId(): number | null {
    if (!this.pillWindow || this.pillWindow.isDestroyed?.()) return null
    return this.pillWindow.webContents?.id ?? null
  }

  bounds(): DisplayRect | null {
    return this.currentBounds ? { ...this.currentBounds } : null
  }

  hasStashedMainWindow(): boolean {
    return this.stashedMain
  }

  /**
   * Stashes visible non-fullscreen Anda windows so the desktop belongs to the leased app.
   * Never calls `.hide()` on a macOS native fullscreen window (which would leave a blank Space).
   */
  stashDesktopWindows(): void {
    clearTimeout(this.restoreTimer)
    if (!this.isCollapsedModeEnabled()) return

    const main = this.host.mainWindow()
    if (
      main &&
      !main.isDestroyed?.() &&
      main.isVisible?.() &&
      !main.isMinimized?.() &&
      !(process.platform === 'darwin' && main.isFullScreen?.())
    ) {
      this.stashedMain = true
      this.stashedWindows.add(main)
      main.hide?.()
    }

    for (const panel of this.host.panelWindows?.() ?? []) {
      if (
        panel &&
        !panel.isDestroyed?.() &&
        panel.isVisible?.() &&
        !panel.isMinimized?.() &&
        !(process.platform === 'darwin' && panel.isFullScreen?.())
      ) {
        this.stashedWindows.add(panel)
        panel.hide?.()
      }
    }
  }

  /**
   * Brings back every window stashed for this task without activating Anda: the user may be
   * typing in another app when the task ends.
   */
  restoreDesktopWindows(): void {
    clearTimeout(this.restoreTimer)
    const windows = [...this.stashedWindows]
    this.stashedWindows.clear()
    this.stashedMain = false
    for (const win of windows) {
      if (!win.isDestroyed?.()) win.showInactive?.()
    }
  }

  /** Opens Anda from the pill, also when its window was already hidden before the task. */
  private openMainWindow(): void {
    const main = this.host.mainWindow()
    if (main) this.stashedWindows.delete(main)
    this.restoreDesktopWindows()
    if (this.host.showMainWindow) {
      this.host.showMainWindow()
    } else if (main && !main.isDestroyed?.()) {
      main.show?.()
      main.focus?.()
    }
  }

  /** Called when the user explicitly opens Anda via Tray, Dock, or Expand button. */
  onMainWindowRevealed(): void {
    const main = this.host.mainWindow()
    if (main) this.stashedWindows.delete(main)
    this.stashedMain = false
    if (
      this.currentView &&
      (this.currentView.mode === 'handoff' || this.currentView.mode === 'completed')
    ) {
      this.hide()
    }
  }

  showExecuting(opts: {
    title: string
    subtitle: string
    accent: ComputerPillAccent
    hotkey: string
    targetBounds?: HudBounds
  }): void {
    clearTimeout(this.restoreTimer)
    this.settlePrompt(0)
    this.computerActive = true
    // A drawer opened during the task stays across its steps until a click lands under it.
    if (this.currentView?.mode !== 'executing') this.drawerExpanded = false
    this.updateView(
      {
        mode: 'executing',
        theme: this.theme(),
        language: this.language(),
        title: opts.title,
        subtitle: opts.subtitle,
        accent: opts.accent,
        hotkey: opts.hotkey
      },
      opts.targetBounds
    )
  }

  /**
   * Handoff mode (`stop_before_commit` / `NeedsUser`): keep main window stashed so it
   * does not cover the target app; let the user click Open Anda once they are done there.
   */
  showHandoff(opts: {
    title: string
    subtitle: string
    hotkey: string
    targetBounds?: HudBounds
  }): void {
    clearTimeout(this.restoreTimer)
    this.settlePrompt(0)
    this.computerActive = true
    this.drawerExpanded = false
    this.updateView(
      {
        mode: 'handoff',
        theme: this.theme(),
        language: this.language(),
        title: opts.title,
        subtitle: opts.subtitle,
        accent: 'warning',
        hotkey: opts.hotkey
      },
      opts.targetBounds
    )
  }

  /**
   * Shows on the pill that the task ended, then hides it and restores stashed windows. The
   * daemon does not say here whether the task succeeded, so the pill must not claim it.
   */
  showCompletedAndRestore(opts: {
    title: string
    subtitle: string
    hotkey: string
    delayMs?: number
    targetBounds?: HudBounds
  }): void {
    clearTimeout(this.restoreTimer)
    this.settlePrompt(0)
    this.computerActive = true
    this.drawerExpanded = false
    const delay = opts.delayMs ?? 900
    if (delay <= 0 || !this.pillWindow || this.pillWindow.isDestroyed?.()) {
      this.hide(true)
      return
    }
    this.updateView(
      {
        mode: 'completed',
        theme: this.theme(),
        language: this.language(),
        title: opts.title,
        subtitle: opts.subtitle,
        accent: 'background',
        hotkey: opts.hotkey
      },
      opts.targetBounds
    )
    this.restoreTimer = setTimeout(() => {
      this.hide(true)
    }, delay)
    this.restoreTimer.unref?.()
  }

  promptLease(opts: {
    title: string
    subtitle: string
    detail: string
    hotkey: string
    options: ComputerPillWindowOption[]
    expiresAtMs?: number
    targetBounds?: HudBounds
  }): Promise<{ response: number }> {
    this.computerActive = true
    this.drawerExpanded = false
    return this.openPrompt(
      {
        mode: 'lease_prompt',
        theme: this.theme(),
        language: this.language(),
        title: opts.title,
        subtitle: opts.subtitle,
        detail: opts.detail,
        accent: 'background',
        hotkey: opts.hotkey,
        leaseOptions: opts.options,
        expiresAtMs: opts.expiresAtMs
      },
      opts.targetBounds
    )
  }

  promptConfirm(opts: {
    title: string
    subtitle: string
    detail: string
    preview?: string
    hotkey: string
    expiresAtMs: number
    targetBounds?: HudBounds
  }): Promise<{ response: number }> {
    this.computerActive = true
    this.drawerExpanded = false
    return this.openPrompt(
      {
        mode: 'confirming',
        theme: this.theme(),
        language: this.language(),
        title: opts.title,
        subtitle: opts.subtitle,
        detail: opts.detail,
        preview: opts.preview,
        accent: 'warning',
        hotkey: opts.hotkey,
        expiresAtMs: opts.expiresAtMs
      },
      opts.targetBounds
    )
  }

  /**
   * Shows a card and waits for its answer. The daemon stops waiting at `expiresAtMs`, so the
   * card declines by itself then instead of keeping Anda's windows hidden. It opens at its
   * maximum window height (longer detail scrolls inside it); the renderer reports its fitted
   * height via `resize` so shorter cards do not leave a click-blocking region on Windows.
   */
  private openPrompt(
    view: Omit<ComputerPillView, 'promptId'>,
    targetBounds?: HudBounds
  ): Promise<{ response: number }> {
    this.settlePrompt(0)
    const id = randomUUID()
    this.updateView({ ...view, promptId: id }, targetBounds)
    return new Promise((resolve) => {
      const timer =
        view.expiresAtMs === undefined
          ? undefined
          : setTimeout(
              () => this.settlePrompt(0),
              Math.max(0, view.expiresAtMs - Date.now()) + PROMPT_EXPIRY_GRACE_MS
            )
      timer?.unref?.()
      this.pendingPrompt = { id, resolve, timer }
    })
  }

  /**
   * Moves the pill away when any of `points` (screen coordinates of the next foreground
   * steps) is inside or near it. The pill takes clicks, so covering one of them would fail
   * the step with `occluded_by_window`.
   */
  dodgePoints(points: Array<{ x: number; y: number }>): boolean {
    const covers = (rect: DisplayRect) =>
      points.some(({ x, y }) => pointNearRect(x, y, rect, DODGE_BUFFER_PX))
    if (!this.currentBounds || !covers(this.currentBounds)) return false
    if (this.drawerExpanded) {
      this.drawerExpanded = false
      this.refreshCurrentLayout()
      if (!covers(this.currentBounds)) return true
    }
    const width = this.presentation === 'notch' ? COMPACT_WIDTH : this.currentBounds.width
    const height = this.presentation === 'notch' ? COMPACT_HEIGHT : this.currentBounds.height
    for (const dock of DODGE_DOCKS) {
      const rect = { ...dockPosition(this.activeArea, width, height, dock), width, height }
      if (covers(rect)) continue
      if (this.presentation === 'notch') {
        this.presentation = 'floating'
        this.dodgedFromNotch = true
      }
      this.currentDock = dock
      this.moved = null
      this.refreshCurrentLayout()
      return true
    }
    return false
  }

  /** Runs what the page asks for. Resolves to `false` when an answer did not reach the daemon. */
  handleAction(action: ComputerPillAction): Promise<boolean> | void {
    if (!action || typeof action !== 'object') return
    switch (action.action) {
      case 'ready':
        this.ready = true
        this.pushState()
        break
      case 'stop':
        this.settlePrompt(0)
        this.host.onStop()
        break
      case 'expand_main':
        this.openMainWindow()
        if (this.currentView?.mode === 'handoff' || this.currentView?.mode === 'completed') {
          this.hide(false)
        }
        break
      case 'resolve_prompt':
        if (
          action.promptId === this.pendingPrompt?.id &&
          Number.isInteger(action.response) &&
          action.response >= 0
        ) {
          this.settlePrompt(action.response)
        }
        break
      case 'resize':
        this.handleResize(action)
        break
      case 'drag_start':
        this.notchPullY = 0
        this.snappingPreview = false
        break
      case 'drag_end':
        this.handleDragEnd()
        break
      case 'move_by':
        this.handleMoveBy(action.dx, action.dy)
        break
      case 'dock':
        if (
          this.currentBounds &&
          ['top-center', 'top-left', 'top-right', 'bottom-center'].includes(action.position)
        ) {
          if (this.presentation === 'notch') {
            // Only for this task: the bar goes back to the top edge afterwards.
            this.presentation = 'floating'
            this.dodgedFromNotch = true
          }
          this.currentDock = action.position
          this.moved = null
          this.snappingPreview = false
          this.refreshCurrentLayout()
        }
        break
      case 'toggle_drawer':
        if (
          this.currentView &&
          (this.currentView.mode === 'sessions' || this.currentView.mode === 'executing')
        ) {
          const next = typeof action.expanded === 'boolean' ? action.expanded : !this.drawerExpanded
          this.drawerExpanded = next
          this.autoExpandedForApproval = false
          if (!next && this.pinned) {
            this.pinned = false
            this.host.onPinnedChange?.(false)
          }
          this.refreshOrHideEmpty()
        }
        break
      case 'toggle_pin':
        this.setPreferredPinned(!this.pinned, true)
        break
      case 'set_presentation':
        this.setPreferredPresentation(action.presentation, true)
        break
      case 'focus_session':
        if (typeof action.source === 'string' && action.source.trim()) {
          if (!this.pinned && this.currentView?.mode === 'sessions') {
            this.drawerExpanded = false
            this.autoExpandedForApproval = false
            this.refreshCurrentLayout()
          }
          this.openMainWindow()
          this.host.onFocusSession?.(action.source, Number(action.conversationId) || 0)
        }
        break
      case 'stop_session':
        if (typeof action.sessionId === 'string' && action.sessionId.trim()) {
          this.host.onStopSession?.(action.sessionId)
        }
        break
      case 'respond_action':
        if (typeof action.actionId === 'string' && action.actionId.trim()) {
          return this.host.onRespondAction?.({
            actionId: action.actionId,
            conversationId: Number(action.conversationId) || 0,
            approve: typeof action.approve === 'boolean' ? action.approve : undefined,
            remember: typeof action.remember === 'boolean' ? action.remember : undefined,
            choiceId: typeof action.choiceId === 'string' ? action.choiceId : undefined
          })
        }
        break
      case 'refresh_sessions':
        this.host.onRefreshSessions?.()
        break
      case 'open_settings':
        this.openMainWindow()
        this.host.onOpenSettings?.()
        break
      case 'voice_toggle':
        this.host.onVoiceToggle?.(Boolean(action.continuous))
        break
      case 'voice_cancel':
        this.host.onVoiceCancel?.()
        break
      case 'voice_configure':
        this.openMainWindow()
        this.host.onVoiceConfigure?.()
        break
      case 'set_mouse_passthrough':
        // Only Windows needs it, and Linux never forwards the moves that would end it.
        if (
          process.platform === 'win32' &&
          this.pillWindow &&
          !this.pillWindow.isDestroyed?.() &&
          typeof this.pillWindow.setIgnoreMouseEvents === 'function'
        ) {
          this.pillWindow.setIgnoreMouseEvents(Boolean(action.ignore), { forward: true })
        }
        break
    }
  }

  hide(restoreWindows = true): void {
    clearTimeout(this.restoreTimer)
    this.settlePrompt(0)
    this.computerActive = false
    if (this.dodgedFromNotch) {
      this.presentation = 'notch'
      this.dodgedFromNotch = false
    }
    if (restoreWindows) {
      this.restoreDesktopWindows()
    }
    if (this.voiceState.phase !== 'idle') {
      this.renderVoiceView()
      return
    }
    this.drawerExpanded = this.pinned || this.autoExpandedForApproval
    if (
      this.isLiveIslandEnabled() &&
      (this.liveSessions.length > 0 || this.pinned || this.isKeepVisibleWhenIdle())
    ) {
      this.renderSessionsView()
      return
    }
    this.hideWindowOnly()
  }

  dispose(): void {
    clearTimeout(this.restoreTimer)
    this.settlePrompt(0)
    this.computerActive = false
    this.drawerExpanded = false
    this.pinned = false
    this.currentView = null
    this.currentBounds = null
    this.ready = false
    if (this.pillWindow && !this.pillWindow.isDestroyed?.()) {
      this.pillWindow.destroy?.()
    }
    this.pillWindow = null
    this.stashedWindows.clear()
    this.stashedMain = false
  }

  private hideWindowOnly(): void {
    clearTimeout(this.restoreTimer)
    this.settlePrompt(0)
    this.currentView = null
    this.currentBounds = null
    this.snappingPreview = false
    if (this.pillWindow && !this.pillWindow.isDestroyed?.()) {
      this.pillWindow.hide?.()
    }
  }

  private handleResize(action: Extract<ComputerPillAction, { action: 'resize' }>): void {
    if (!this.currentBounds || !Number.isFinite(action.height)) return
    const validPrompt =
      this.pendingPrompt !== null && action.promptId === this.pendingPrompt.id
    const validDrawer =
      Boolean(action.drawer) &&
      (this.drawerExpanded ||
        (this.currentView?.mode === 'voice' && voicePanelOpen(this.currentView)))
    if (!validPrompt && !validDrawer) return

    const minHeight = this.presentation === 'notch' ? Math.max(NOTCH_MIN_HEIGHT, this.activeNotchHeight) + 2 : COMPACT_HEIGHT
    const height = Math.max(minHeight, Math.min(Math.ceil(action.height), this.currentMaxHeight))
    if (height === this.currentBounds.height) return

    const { width } = this.currentBounds
    const pos = this.placeRect(width, height)
    this.applyBounds({ x: pos.x, y: pos.y, width, height })
  }

  private handleMoveBy(dx: number, dy: number): void {
    if (!this.currentBounds || !Number.isFinite(dx) || !Number.isFinite(dy)) return

    if (this.presentation === 'notch') {
      this.notchPullY = Math.max(0, this.notchPullY + dy)
      if (this.notchPullY < DETACH_THRESHOLD_PX) {
        // Magnetic hold at the top edge until the user deliberately pulls down past the threshold.
        return
      }
      // Pop out of the notch into a free-floating pill!
      const prevCenterX = this.currentBounds.x + this.currentBounds.width / 2
      this.presentation = 'floating'
      this.dodgedFromNotch = false
      this.notchPullY = 0
      this.snappingPreview = false
      this.host.onPresentationChange?.('floating')

      const { width, height } = this.targetSizeForCurrentView()
      const detachedY = Math.max(this.activeArea.y + 8, this.activeDisplayBounds.y + DETACH_THRESHOLD_PX)
      this.moved = clampRectToArea(
        prevCenterX - width / 2 + dx,
        detachedY,
        width,
        height,
        this.activeArea
      )
      this.refreshCurrentLayout()
      return
    }

    const { width, height } = this.currentBounds
    const rawX = this.currentBounds.x + dx
    const rawY = this.currentBounds.y + dy
    const minY = this.activeDisplayBounds.y
    const maxX = this.activeArea.x + Math.max(0, this.activeArea.width - width)
    const maxY = this.activeArea.y + Math.max(0, this.activeArea.height - height)
    const clampedX = Math.round(Math.max(this.activeArea.x, Math.min(rawX, maxX)))
    const clampedY = Math.round(Math.max(minY, Math.min(rawY, maxY)))

    const displayCenterX = this.activeDisplayBounds.x + this.activeDisplayBounds.width / 2
    const centerDist = Math.abs(clampedX + width / 2 - displayCenterX)
    const topBarInset = Math.max(0, this.activeArea.y - this.activeDisplayBounds.y)
    const snapZoneY = this.activeDisplayBounds.y + Math.max(20, topBarInset + 10)
    const nearNotch = clampedY <= snapZoneY && centerDist <= SNAP_CENTER_TOLERANCE_PX

    // Push all the way against the very top center -> snap immediately into Dynamic Island.
    if (clampedY <= this.activeDisplayBounds.y + 4 && centerDist <= 180) {
      this.snapToNotch(true)
      return
    }

    this.moved = { x: clampedX, y: clampedY }
    this.applyBounds({ x: clampedX, y: clampedY, width, height })
    if (this.snappingPreview !== nearNotch) {
      this.snappingPreview = nearNotch
      if (this.currentView) {
        this.currentView = this.decorateView(this.currentView)
        this.pushState()
      }
    }
  }

  private handleDragEnd(): void {
    this.notchPullY = 0
    if (this.presentation === 'floating' && this.snappingPreview) {
      this.snapToNotch(true)
      return
    }
    this.snappingPreview = false
    // Keep a released floating pill out of the macOS menu bar strip if the user dropped it high up.
    if (this.presentation === 'floating' && this.moved && this.currentBounds) {
      const safe = clampRectToArea(
        this.moved.x,
        this.moved.y,
        this.currentBounds.width,
        this.currentBounds.height,
        this.activeArea
      )
      if (safe.x !== this.moved.x || safe.y !== this.moved.y) {
        this.moved = safe
        this.applyBounds({ ...this.currentBounds, ...safe })
      }
    }
  }

  private snapToNotch(persist: boolean): void {
    this.presentation = 'notch'
    this.dodgedFromNotch = false
    this.moved = null
    this.notchPullY = 0
    this.snappingPreview = false
    if (persist) {
      this.host.onPresentationChange?.('notch')
    }
    if (this.currentView) {
      this.refreshCurrentLayout()
    }
  }

  private buildVoiceView(): ComputerPillView {
    const copy = computerPillCopy(this.language())
    const v = this.voiceState
    const title =
      v.phase === 'listening'
        ? v.continuous
          ? `${copy.voiceListening} · ${copy.voiceHandsFree}`
          : copy.voiceListening
        : v.phase === 'processing'
          ? copy.voiceProcessing
          : v.phase === 'speaking'
            ? copy.voiceSpeaking
            : copy.voiceFailed
    const accent: ComputerPillAccent =
      v.phase === 'error'
        ? 'warning'
        : v.phase === 'listening' || v.phase === 'speaking'
          ? 'foreground'
          : 'background'
    return this.decorateView({
      mode: 'voice',
      theme: this.theme(),
      language: this.language(),
      title,
      subtitle: '',
      accent,
      hotkey: v.shortcut ?? ''
    })
  }

  private renderVoiceView(): void {
    this.updateView(this.buildVoiceView())
  }

  private renderSessionsView(): void {
    const copy = computerPillCopy(this.language())
    const primary =
      this.liveSessions.find((s) => s.phase === 'waiting_approval') ?? this.liveSessions[0]
    let title = 'Anda'
    let subtitle = copy.idleReady
    let accent: ComputerPillAccent = 'background'
    if (primary) {
      const phaseLabel =
        primary.phase === 'waiting_approval'
          ? copy.waitingApproval
          : primary.phase === 'thinking'
            ? copy.thinking
            : copy.working
      title = primary.detail ? `${phaseLabel} · ${primary.detail}` : phaseLabel
      subtitle = primary.title
      accent =
        primary.phase === 'waiting_approval'
          ? 'warning'
          : primary.phase === 'working' || primary.phase === 'computer_use'
            ? 'foreground'
            : 'background'
    }
    const baseView: ComputerPillView = {
      mode: 'sessions',
      theme: this.theme(),
      language: this.language(),
      title,
      subtitle,
      accent,
      hotkey: this.host.voiceShortcut?.() ?? this.voiceState.shortcut ?? ''
    }
    this.updateView(baseView)
  }

  private refreshCurrentLayout(): void {
    if (this.currentView) this.updateView(this.currentView)
  }

  /** After the drawer closed or was unpinned: a bar without sessions has nothing left to show. */
  private refreshOrHideEmpty(): void {
    if (
      this.currentView?.mode === 'sessions' &&
      !this.pinned &&
      this.liveSessions.length === 0 &&
      !this.isKeepVisibleWhenIdle()
    ) {
      this.drawerExpanded = false
      this.hideWindowOnly()
    } else {
      this.refreshCurrentLayout()
    }
  }

  private drawerOpen(view: ComputerPillView): boolean {
    return this.drawerExpanded && (view.mode === 'sessions' || view.mode === 'executing')
  }

  private voicePanelOpen(): boolean {
    return voicePanelOpen({ voice: this.voiceState, sessions: this.liveSessions })
  }

  private targetSizeForCurrentView(): { width: number; height: number } {
    return this.currentView
      ? this.targetSizeForView(this.currentView)
      : { width: COMPACT_WIDTH, height: COMPACT_HEIGHT }
  }

  private targetSizeForView(view: ComputerPillView): { width: number; height: number } {
    const isPrompt = view.mode === 'lease_prompt' || view.mode === 'confirming'
    if (isPrompt) {
      const height =
        view.mode === 'lease_prompt'
          ? 220 + (view.leaseOptions?.length ?? 1) * 40 + SHADOW_PAD_Y
          : (view.preview ? 306 : 228) + SHADOW_PAD_Y
      if (this.presentation === 'notch') {
        // The heading sits below the camera, where its whole line can be read.
        const notchPad = Math.max(NOTCH_MIN_HEIGHT, this.activeNotchHeight)
        return {
          width: Math.max(CARD_WIDTH, DRAWER_NOTCH_MIN_WIDTH),
          height: Math.min(DRAWER_MAX_HEIGHT, height + notchPad)
        }
      }
      return { width: CARD_WIDTH, height }
    }

    if (view.mode === 'voice') {
      if (this.voicePanelOpen()) {
        const topBar =
          this.presentation === 'notch'
            ? Math.max(NOTCH_MIN_HEIGHT, this.activeNotchHeight) + 6
            : 52
        const height = topBar + (this.voiceState.error ? 116 : 104) + SHADOW_PAD_Y
        if (this.presentation === 'notch') {
          const notchClearance =
            this.activeNotchWidth > 0 ? this.activeNotchWidth + 240 + EAR_PAD_X * 2 : 0
          return {
            width: Math.min(
              Math.max(320, this.activeDisplayBounds.width - 40),
              Math.max(DRAWER_NOTCH_MIN_WIDTH, notchClearance)
            ),
            height
          }
        }
        return { width: DRAWER_FLOATING_WIDTH, height }
      }
      if (this.presentation === 'notch') {
        const notchH = Math.max(NOTCH_MIN_HEIGHT, this.activeNotchHeight) + 2
        const width =
          this.activeNotchWidth > 0
            ? Math.min(
                Math.max(340, this.activeDisplayBounds.width - 40),
                this.activeNotchWidth + NOTCH_WING_WIDTH * 2 + EAR_PAD_X * 2
              )
            : 368 + EAR_PAD_X * 2
        return { width, height: notchH }
      }
      return { width: COMPACT_WIDTH, height: COMPACT_HEIGHT }
    }

    if (this.drawerOpen(view)) {
      const count = Math.max(1, Math.min(this.liveSessions.length, 4))
      const pendingExtra = this.liveSessions.reduce(
        (acc, s) => acc + Math.min(2, s.pendingActions?.length ?? 0) * 116,
        0
      )
      const topBar =
        this.presentation === 'notch'
          ? Math.max(NOTCH_MIN_HEIGHT, this.activeNotchHeight) + 8
          : 48
      const estHeight = Math.min(
        DRAWER_MAX_HEIGHT,
        topBar + count * 82 + pendingExtra + 64 + SHADOW_PAD_Y
      )
      if (this.presentation === 'notch') {
        const notchClearance = this.activeNotchWidth > 0 ? this.activeNotchWidth + 240 + EAR_PAD_X * 2 : 0
        const width = Math.min(
          Math.max(320, this.activeDisplayBounds.width - 40),
          Math.max(DRAWER_NOTCH_MIN_WIDTH, notchClearance)
        )
        return { width, height: estHeight }
      }
      return { width: DRAWER_FLOATING_WIDTH, height: estHeight }
    }

    if (this.presentation === 'notch') {
      const notchH = Math.max(NOTCH_MIN_HEIGHT, this.activeNotchHeight) + 2
      const width =
        this.activeNotchWidth > 0
          ? Math.min(
              Math.max(340, this.activeDisplayBounds.width - 40),
              this.activeNotchWidth + NOTCH_WING_WIDTH * 2 + EAR_PAD_X * 2
            )
          : 368 + EAR_PAD_X * 2
      return { width, height: notchH }
    }

    if (view.mode === 'handoff') return { width: COMPACT_WIDTH + 24, height: COMPACT_HEIGHT }
    if (view.mode === 'completed') return { width: COMPACT_WIDTH + 16, height: COMPACT_HEIGHT }
    return { width: COMPACT_WIDTH, height: COMPACT_HEIGHT }
  }

  private resolveDisplayGeometry(targetBounds?: HudBounds): DisplayGeometry {
    const { bounds, workArea, internal } = displayFor(targetBounds)
    let notchWidth = 0
    let notchHeight = 0
    if (process.platform === 'darwin') {
      const matched = this.displayNotches.find(
        (d) =>
          Math.abs(d.width - bounds.width) <= 2 &&
          Math.abs(d.height - bounds.height) <= 2 &&
          Math.abs(d.originX - bounds.x) <= 2
      )
      const topInset = workArea.y - bounds.y
      if (matched) {
        notchHeight = Math.round(matched.notchTop)
        notchWidth = Math.round(matched.notchWidth)
      } else if (internal && topInset > 30) {
        // A guess until the helper reports the display: a menu bar without a camera is 30px.
        notchHeight = Math.round(topInset)
        notchWidth = 196
      }
    }
    return { bounds, workArea, notchWidth, notchHeight }
  }

  private placeRect(width: number, height: number): { x: number; y: number } {
    if (this.presentation === 'notch') {
      return {
        x: Math.round(this.activeDisplayBounds.x + (this.activeDisplayBounds.width - width) / 2),
        y: Math.round(this.activeDisplayBounds.y)
      }
    }
    return this.moved
      ? clampRectToArea(this.moved.x, this.moved.y, width, height, this.activeArea)
      : dockPosition(this.activeArea, width, height, this.currentDock)
  }

  private decorateView(view: ComputerPillView): ComputerPillView {
    return {
      ...view,
      presentation: this.presentation,
      notchWidth: this.presentation === 'notch' ? this.activeNotchWidth : 0,
      notchHeight: this.presentation === 'notch' ? Math.max(NOTCH_MIN_HEIGHT, this.activeNotchHeight) : 0,
      drawerExpanded: this.drawerExpanded,
      pinned: this.pinned,
      hoverExpand: this.host.hoverExpand?.() ?? true,
      snappingPreview: this.snappingPreview,
      sessions: this.liveSessions,
      voice: this.voiceState
    }
  }

  /** Answers the open card, if any; `0` declines. */
  private settlePrompt(response: number): void {
    const pending = this.pendingPrompt
    if (!pending) return
    this.pendingPrompt = null
    clearTimeout(pending.timer)
    pending.resolve({ response })
  }

  private theme(): 'system' | 'light' | 'dark' {
    return this.host.theme?.() ?? 'system'
  }

  private language(): string {
    return this.host.language?.() ?? 'en'
  }

  private updateView(view: ComputerPillView, targetBounds?: HudBounds): void {
    // A step that names no window leaves the pill on the display it is on. Read that display
    // again each time: its size changes, and the helper reports its camera later.
    const geo = this.resolveDisplayGeometry(targetBounds ?? this.currentBounds ?? undefined)
    this.activeArea = geo.workArea
    this.activeDisplayBounds = geo.bounds
    this.activeNotchWidth = geo.notchWidth
    this.activeNotchHeight = geo.notchHeight

    const { width, height: fullHeight } = this.targetSizeForView(view)
    const drawer = this.drawerOpen(view)
    const voicePanel = view.mode === 'voice' && this.voicePanelOpen()
    const shown = this.currentView
    // The page already fitted this card or drawer to its content: an update keeps that height.
    const fitted =
      shown?.presentation === this.presentation &&
      (drawer
        ? shown.drawerExpanded && (shown.mode === 'sessions' || shown.mode === 'executing')
        : voicePanel
          ? shown.mode === 'voice' && voicePanelOpen(shown)
          : Boolean(shown.promptId) && shown.promptId === view.promptId)
    const height = fitted && this.currentBounds ? this.currentBounds.height : fullHeight
    this.currentView = this.decorateView(view)
    this.currentMaxHeight = drawer || voicePanel ? DRAWER_MAX_HEIGHT : fullHeight

    const pos = this.placeRect(width, height)
    const nextBounds: DisplayRect = { x: pos.x, y: pos.y, width, height }
    const win = this.ensureWindow(nextBounds)
    this.applyBounds(nextBounds)
    if (win && !win.isDestroyed?.() && !win.isVisible?.()) {
      win.showInactive?.()
    }
    this.pushState()
  }

  private applyBounds(rect: DisplayRect): void {
    this.currentBounds = rect
    if (
      this.pillWindow &&
      !this.pillWindow.isDestroyed?.() &&
      typeof this.pillWindow.setBounds === 'function'
    ) {
      this.pillWindow.setBounds(rect)
    }
  }

  private pushState(): void {
    if (
      !this.currentView ||
      !this.pillWindow ||
      this.pillWindow.isDestroyed?.() ||
      !this.pillWindow.webContents ||
      typeof this.pillWindow.webContents.send !== 'function'
    ) {
      return
    }
    if (this.ready) {
      this.pillWindow.webContents.send('anda:computer-pill:state', this.currentView)
    }
  }

  private ensureWindow(initialBounds?: DisplayRect): BrowserWindow | null {
    if (this.pillWindow && !this.pillWindow.isDestroyed?.()) {
      return this.pillWindow
    }
    const bounds =
      initialBounds ??
      (() => {
        const area = defaultDisplayRect()
        const pos = dockPosition(area, COMPACT_WIDTH, COMPACT_HEIGHT, this.currentDock)
        return { x: pos.x, y: pos.y, width: COMPACT_WIDTH, height: COMPACT_HEIGHT }
      })()

    try {
      // The window outlives a task, hidden. It must stay closable: `quitAndInstall` waits for
      // every window to close. `enableLargerThanScreen` + `roundedCorners: false` allow flush
      // `y = 0` positioning inside the macOS menu bar / hardware notch region.
      const win = new BrowserWindow({
        x: bounds.x,
        y: bounds.y,
        width: bounds.width,
        height: bounds.height,
        frame: false,
        transparent: true,
        resizable: false,
        movable: false,
        minimizable: false,
        maximizable: false,
        fullscreenable: false,
        focusable: false,
        skipTaskbar: true,
        hasShadow: false,
        roundedCorners: false,
        enableLargerThanScreen: true,
        alwaysOnTop: true,
        show: false,
        ...(process.platform === 'darwin' ? { type: 'panel' as const } : {}),
        webPreferences: {
          preload: join(__dirname, '../preload/computer-pill.js'),
          sandbox: true,
          contextIsolation: true,
          nodeIntegration: false,
          webSecurity: true
        }
      })
      if (!win || typeof win.loadURL !== 'function') {
        return null
      }
      this.pillWindow = win
      this.ready = false
      win.setAlwaysOnTop?.(true, 'screen-saver', 1)
      // Without the skip, macOS turns Anda into an accessory app: no Dock icon or menu bar. A
      // panel floats over full-screen apps anyway.
      win.setVisibleOnAllWorkspaces?.(true, {
        visibleOnFullScreen: true,
        skipTransformProcessType: true
      })
      win.webContents?.setWindowOpenHandler?.(() => ({ action: 'deny' }))
      win.webContents?.on?.('will-navigate', (event) => event.preventDefault())
      win.webContents?.once?.('did-finish-load', () => {
        this.ready = true
        this.pushState()
      })
      win.on?.('closed', () => {
        if (this.pillWindow === win) {
          this.pillWindow = null
          this.ready = false
          this.settlePrompt(0)
        }
      })
      const url = this.host.pillUrl?.() ?? 'anda-app://app/computer-pill.html'
      void win.loadURL(url)
      return win
    } catch {
      return null
    }
  }
}
