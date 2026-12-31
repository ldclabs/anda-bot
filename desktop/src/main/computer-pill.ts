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
  private activeArea: DisplayRect = defaultWorkArea()
  private currentDock: ComputerPillDock = 'top-center'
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

  windowId(): string | undefined {
    if (!this.pillWindow || this.pillWindow.isDestroyed?.()) return undefined
    if (typeof this.pillWindow.getMediaSourceId !== 'function') return undefined
    return this.pillWindow.getMediaSourceId().split(':')[1]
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

  /** Restores every window stashed at the start of this Computer Use task. */
  restoreDesktopWindows(): void {
    clearTimeout(this.restoreTimer)
    const windows = [...this.stashedWindows]
    const shouldRevealMain = this.stashedMain
    this.stashedWindows.clear()
    this.stashedMain = false

    for (const win of windows) {
      if (win.isDestroyed?.()) continue
      if (win === this.host.mainWindow()) continue
      if (win.isMinimized?.()) win.restore?.()
      win.showInactive?.()
    }

    if (shouldRevealMain) {
      if (this.host.showMainWindow) {
        this.host.showMainWindow()
      } else {
        const main = this.host.mainWindow()
        if (main && !main.isDestroyed?.()) {
          if (main.isMinimized?.()) main.restore?.()
          main.show?.()
          main.focus?.()
        }
      }
    }
  }

  /** Called when the user explicitly opens Anda via Tray, Dock, or Expand button. */
  onMainWindowRevealed(): void {
    const main = this.host.mainWindow()
    if (main) this.stashedWindows.delete(main)
    this.stashedMain = false
    if (this.currentView && (this.currentView.mode === 'handoff' || this.currentView.mode === 'completed')) {
      this.hide(false)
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
    this.cancelPendingPrompt(0)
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
   * does not cover the Send/Save button in the target app; let the user click Open Anda
   * once they finish the final manual step.
   */
  showHandoff(opts: {
    title: string
    subtitle: string
    hotkey: string
    targetBounds?: HudBounds
  }): void {
    clearTimeout(this.restoreTimer)
    this.cancelPendingPrompt(0)
    this.updateView(
      {
        mode: 'handoff',
        theme: this.theme(),
        language: this.language(),
        title: opts.title,
        subtitle: opts.subtitle,
        accent: 'success',
        hotkey: opts.hotkey
      },
      COMPACT_WIDTH + 24,
      COMPACT_HEIGHT,
      opts.targetBounds
    )
  }

  /** Shows brief completion state on the pill, then hides it and restores stashed windows. */
  showCompletedAndRestore(opts: {
    title: string
    subtitle: string
    hotkey: string
    delayMs?: number
    targetBounds?: HudBounds
  }): void {
    clearTimeout(this.restoreTimer)
    this.cancelPendingPrompt(0)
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
        accent: 'success',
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
    targetBounds?: HudBounds
  }): Promise<{ response: number }> {
    this.cancelPendingPrompt(0)
    const promptId = randomUUID()
    const cardHeight = 148 + Math.min(4, opts.options.length) * 42 + SHADOW_PAD_Y
    this.updateView(
      {
        mode: 'lease_prompt',
        theme: this.theme(),
        language: this.language(),
        title: opts.title,
        subtitle: opts.subtitle,
        detail: opts.detail,
        accent: 'background',
        hotkey: opts.hotkey,
        promptId,
        leaseOptions: opts.options
      },
      CARD_WIDTH,
      cardHeight,
      opts.targetBounds
    )
    return new Promise((resolve) => {
      this.pendingPrompt = { id: promptId, resolve }
    })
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
    this.cancelPendingPrompt(0)
    const promptId = randomUUID()
    const cardHeight = (opts.preview ? 236 : 168) + SHADOW_PAD_Y
    this.updateView(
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
        promptId,
        expiresAtMs: opts.expiresAtMs
      },
      CARD_WIDTH,
      cardHeight,
      opts.targetBounds
    )
    return new Promise((resolve) => {
      this.pendingPrompt = { id: promptId, resolve }
    })
  }

  /**
   * Moves the pill out of the way before a foreground pointer click if `(screenX, screenY)`
   * falls inside or near the pill rectangle so the pill never triggers `occluded_by_window`.
   */
  dodgePointIfNeeded(screenX: number, screenY: number, targetBounds?: HudBounds): boolean {
    if (!this.currentBounds) return false
    if (!pointNearRect(screenX, screenY, this.currentBounds, DODGE_BUFFER_PX)) return false

    const area = targetBounds ? workAreaFor(targetBounds) : this.activeArea
    const { width, height } = this.currentBounds
    const candidates: ComputerPillDock[] = [
      'top-right',
      'top-left',
      'bottom-center',
      'top-center'
    ]
    for (const dock of candidates) {
      const pos = dockPosition(area, width, height, dock)
      const rect: DisplayRect = { x: pos.x, y: pos.y, width, height }
      if (!pointNearRect(screenX, screenY, rect, DODGE_BUFFER_PX)) {
        this.currentDock = dock
        this.applyBounds(rect)
        return true
      }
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
        this.cancelPendingPrompt(0)
        this.host.onStop()
        break
      case 'expand_main':
        this.restoreDesktopWindows()
        if (this.currentView?.mode === 'handoff' || this.currentView?.mode === 'completed') {
          this.hide(false)
        }
        break
      case 'resolve_prompt':
        if (
          this.pendingPrompt &&
          action.promptId === this.pendingPrompt.id &&
          Number.isInteger(action.response) &&
          action.response >= 0
        ) {
          const pending = this.pendingPrompt
          this.pendingPrompt = null
          pending.resolve({ response: action.response })
        }
        break
      case 'move_by':
        if (
          this.currentBounds &&
          Number.isFinite(action.dx) &&
          Number.isFinite(action.dy)
        ) {
          const clamped = clampRectToArea(
            this.currentBounds.x + action.dx,
            this.currentBounds.y + action.dy,
            this.currentBounds.width,
            this.currentBounds.height,
            this.activeArea
          )
          this.applyBounds({
            ...this.currentBounds,
            x: clamped.x,
            y: clamped.y
          })
        }
        break
      case 'dock':
        if (
          this.currentBounds &&
          ['top-center', 'top-left', 'top-right', 'bottom-center'].includes(action.position)
        ) {
          this.currentDock = action.position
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
    this.cancelPendingPrompt(0)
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
    this.cancelPendingPrompt(0)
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

  private cancelPendingPrompt(response: number): void {
    if (!this.pendingPrompt) return
    const pending = this.pendingPrompt
    this.pendingPrompt = null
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
    this.activeArea = workAreaFor(targetBounds)
    const pos = dockPosition(this.activeArea, width, height, this.currentDock)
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
        closable: false,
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
      win.setVisibleOnAllWorkspaces?.(true, { visibleOnFullScreen: true })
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
          this.cancelPendingPrompt(0)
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
