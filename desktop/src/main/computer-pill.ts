/**
 * Floating, non-activating Dynamic Pill ("Dynamic Island" style) and Main-Window
 * Auto-Stash controller for Anda Desktop Computer Use.
 *
 * Security & OS Interaction Contract:
 * - Uses `focusable: false` (macOS `NSPanel` / Windows `WS_EX_NOACTIVATE`) so
 *   clicking Stop, Expand, or Approve Once delivers DOM clicks & minimal IPC
 *   WITHOUT stealing foreground keyboard focus from the leased target app.
 * - Auto-stashes visible non-fullscreen Anda windows when a desktop lease begins
 *   and restores them when the task ends (staying stashed on `user_handoff` so
 *   the user can click Send/Save in the target window unobstructed).
 * - Automatically dodges away from target pointer coordinates before foreground
 *   mouse actions so the pill itself never causes `occluded_by_window`.
 */

import { BrowserWindow, screen } from 'electron'
import { randomUUID } from 'node:crypto'
import { join } from 'node:path'
import type {
  ComputerPillAccent,
  ComputerPillAction,
  ComputerPillDock,
  ComputerPillView,
  ComputerPillWindowOption
} from '../shared/computer'
import type { HudBounds } from './computer-hud'

const SHADOW_PAD_X = 24
const SHADOW_PAD_Y = 24
const COMPACT_WIDTH = 360 + SHADOW_PAD_X
const COMPACT_HEIGHT = 56 + SHADOW_PAD_Y
const CARD_WIDTH = 416 + SHADOW_PAD_X
const DODGE_BUFFER_PX = 22
const TOP_MARGIN_PX = 10
const SIDE_MARGIN_PX = 16
const BOTTOM_MARGIN_PX = 16
// Lets a prompt outlive its deadline by a moment, so the caller sees it as expired.
const PROMPT_EXPIRY_GRACE_MS = 50
const DODGE_DOCKS: ComputerPillDock[] = ['top-right', 'top-left', 'bottom-center', 'top-center']

export interface ComputerPillHost {
  mainWindow: () => BrowserWindow | null
  panelWindows?: () => BrowserWindow[]
  showMainWindow?: () => void
  shouldCollapseToPill?: () => boolean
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

function defaultWorkArea(): DisplayRect {
  try {
    const primary = screen?.getPrimaryDisplay?.()
    if (primary?.workArea) return primary.workArea
  } catch {
    // headless test fallback
  }
  return { x: 0, y: 0, width: 1440, height: 900 }
}

function workAreaFor(bounds?: HudBounds): DisplayRect {
  try {
    if (bounds && screen?.getDisplayMatching) {
      const display = screen.getDisplayMatching({
        x: Math.round(bounds.x),
        y: Math.round(bounds.y),
        width: Math.max(1, Math.round(bounds.width)),
        height: Math.max(1, Math.round(bounds.height))
      })
      if (display?.workArea) return display.workArea
    }
  } catch {
    // fall back to primary display
  }
  return defaultWorkArea()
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

function pointNearRect(
  px: number,
  py: number,
  rect: DisplayRect,
  buffer: number
): boolean {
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
  private activeArea: DisplayRect = defaultWorkArea()
  private currentDock: ComputerPillDock = 'top-center'
  /** Where the user dragged the pill; it stays there until they dock it or it has to dodge. */
  private moved: { x: number; y: number } | null = null
  private pendingPrompt: PendingPrompt | null = null
  private stashedWindows = new Set<BrowserWindow>()
  private stashedMain = false
  private restoreTimer?: NodeJS.Timeout

  constructor(private readonly host: ComputerPillHost) {}

  isCollapsedModeEnabled(): boolean {
    return this.host.shouldCollapseToPill?.() ?? true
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
    if (this.currentView && (this.currentView.mode === 'handoff' || this.currentView.mode === 'completed')) {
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
      COMPACT_WIDTH,
      COMPACT_HEIGHT,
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
      COMPACT_WIDTH + 24,
      COMPACT_HEIGHT,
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
      COMPACT_WIDTH + 16,
      COMPACT_HEIGHT,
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
      220 + opts.options.length * 40 + SHADOW_PAD_Y,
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
      (opts.preview ? 278 : 200) + SHADOW_PAD_Y,
      opts.targetBounds
    )
  }

  /**
   * Shows a card and waits for its answer. The daemon stops waiting at `expiresAtMs`, so the
   * card declines by itself then instead of keeping Anda's windows hidden. `height` is the
   * card's maximum window height (longer detail scrolls inside it); the renderer reports its
   * fitted height via `resize` so shorter cards do not leave a click-blocking region on Windows.
   */
  private openPrompt(
    view: Omit<ComputerPillView, 'promptId'>,
    height: number,
    targetBounds?: HudBounds
  ): Promise<{ response: number }> {
    this.settlePrompt(0)
    const id = randomUUID()
    this.updateView({ ...view, promptId: id }, CARD_WIDTH, height, targetBounds)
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
    const { width, height } = this.currentBounds
    for (const dock of DODGE_DOCKS) {
      const rect = { ...dockPosition(this.activeArea, width, height, dock), width, height }
      if (covers(rect)) continue
      this.currentDock = dock
      this.moved = null
      this.applyBounds(rect)
      return true
    }
    return false
  }

  handleAction(action: ComputerPillAction): void {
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
        if (
          this.currentBounds &&
          this.pendingPrompt &&
          action.promptId === this.pendingPrompt.id &&
          Number.isFinite(action.height)
        ) {
          const height = Math.max(
            COMPACT_HEIGHT,
            Math.min(Math.ceil(action.height), this.currentMaxHeight)
          )
          if (height !== this.currentBounds.height) {
            const { width } = this.currentBounds
            const pos = this.moved
              ? clampRectToArea(this.moved.x, this.moved.y, width, height, this.activeArea)
              : dockPosition(this.activeArea, width, height, this.currentDock)
            this.applyBounds({ x: pos.x, y: pos.y, width, height })
          }
        }
        break
      case 'move_by':
        if (
          this.currentBounds &&
          Number.isFinite(action.dx) &&
          Number.isFinite(action.dy)
        ) {
          this.moved = clampRectToArea(
            this.currentBounds.x + action.dx,
            this.currentBounds.y + action.dy,
            this.currentBounds.width,
            this.currentBounds.height,
            this.activeArea
          )
          this.applyBounds({ ...this.currentBounds, ...this.moved })
        }
        break
      case 'dock':
        if (
          this.currentBounds &&
          ['top-center', 'top-left', 'top-right', 'bottom-center'].includes(action.position)
        ) {
          this.currentDock = action.position
          this.moved = null
          const pos = dockPosition(
            this.activeArea,
            this.currentBounds.width,
            this.currentBounds.height,
            action.position
          )
          this.applyBounds({ ...this.currentBounds, x: pos.x, y: pos.y })
        }
        break
    }
  }

  hide(restoreWindows = true): void {
    clearTimeout(this.restoreTimer)
    this.settlePrompt(0)
    this.currentView = null
    this.currentBounds = null
    if (this.pillWindow && !this.pillWindow.isDestroyed?.()) {
      this.pillWindow.hide?.()
    }
    if (restoreWindows) {
      this.restoreDesktopWindows()
    }
  }

  dispose(): void {
    clearTimeout(this.restoreTimer)
    this.settlePrompt(0)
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

  private updateView(
    view: ComputerPillView,
    width: number,
    height: number,
    targetBounds?: HudBounds
  ): void {
    this.currentView = view
    this.currentMaxHeight = height
    // A step that names no window leaves the pill on the display it is on.
    if (targetBounds || !this.currentBounds) this.activeArea = workAreaFor(targetBounds)
    const pos = this.moved
      ? clampRectToArea(this.moved.x, this.moved.y, width, height, this.activeArea)
      : dockPosition(this.activeArea, width, height, this.currentDock)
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
        const area = defaultWorkArea()
        const pos = dockPosition(area, COMPACT_WIDTH, COMPACT_HEIGHT, this.currentDock)
        return { x: pos.x, y: pos.y, width: COMPACT_WIDTH, height: COMPACT_HEIGHT }
      })()

    try {
      // The window outlives a task, hidden. It must stay closable: `quitAndInstall` waits for
      // every window to close.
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
      win.setAlwaysOnTop?.(true, 'screen-saver')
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
