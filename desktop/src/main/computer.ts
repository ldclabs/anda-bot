/**
 * Anda Desktop Main — Computer Use Bridge, 24h WAL Receipt Ledger, and Helper Host.
 *
 * Security & Lifecycle Contract:
 * - Spawns the signed `anda-computer-helper` binary from bundled resources over an
 *   inherited anonymous stdio pipe (`--stdio-rpc --parent-pid <pid>`).
 * - Never exposes raw `observe`/`apply` controls to renderer IPC or `anda:rpc`.
 * - Persists a minimal 24-hour WAL receipt (`<home>/computer-receipts/`) keyed by
 *   `(leaseId, epoch, seq)` containing ONLY digest/status/timestamp (zero text or frames).
 * - Hooks `powerMonitor` (lock-screen/suspend), WebSocket disconnect, and an active-lease
 *   `globalShortcut` (`CommandOrControl+Shift+Escape`) to halt helper inputs immediately
 *   before notifying the daemon via `computer/stopped`.
 */

import {
  app,
  dialog,
  globalShortcut,
  powerMonitor,
  screen,
  shell,
  systemPreferences,
  type BrowserWindow,
  type MessageBoxOptions
} from 'electron'
import { spawn, type ChildProcessWithoutNullStreams } from 'node:child_process'
import { createInterface } from 'node:readline'
import { access, mkdir, readdir, readFile, rename, rm, writeFile } from 'node:fs/promises'
import { join, resolve } from 'node:path'
import { randomUUID } from 'node:crypto'
import type {
  ComputerGrantSubmit,
  ComputerWindowSelection,
  LeaseScope,
  ModalityGrant
} from '../shared/app-protocol'
import type {
  ActiveComputerLeaseView,
  ComputerDoctorReport,
  ComputerPillAction,
  ComputerUiRequest,
  ComputerUiState,
  DisplayNotchInfo,
  IslandPresentation,
  IslandSessionItem,
  IslandVoiceState,
  PickableWindow
} from '../shared/computer'
import { ComputerHud } from './computer-hud'
import { ComputerPillController, type ComputerPillHost } from './computer-pill'
import { computerPillCopy } from '../shared/computer-pill-i18n'

const WAL_TTL_MS = 24 * 60 * 60 * 1000
const MAX_FRAME_BYTES = 8 * 1024 * 1024
const EMERGENCY_HOTKEY = 'CommandOrControl+Shift+Escape'
const POINTER_OPS = ['click', 'double_click', 'right_click', 'hover', 'scroll']

interface WalRecord {
  leaseId: string
  epoch: number
  seq: number
  argsDigest: string
  state: 'dispatched' | 'verified' | 'rejected' | 'unknown'
  rejectCode?: string
  executedSteps?: number
  updatedAt: number
}

interface HelperPending {
  resolve(value: unknown): void
  reject(error: Error): void
  timer: NodeJS.Timeout
}

interface LeaseMeta {
  confirmation?: {
    observationId: string
    layoutEpoch: number
    digest: string
    expiresAt: number
    approved: boolean
  }
  expiresAtMs: number
  hotkey: string
  leaseId: string
  windows: ComputerWindowSelection[]
  scope: LeaseScope
  modality: ModalityGrant
  bounds?: { x: number; y: number; width: number; height: number }
}

export class ComputerService {
  private helper: ChildProcessWithoutNullStreams | null = null
  private helperSeq = 0
  private helperPending = new Map<number, HelperPending>()
  private helperReady = false
  private accessibilityGranted: boolean | null = null
  private screenRecordingGranted: boolean | null = null
  private capabilities: Record<string, unknown> | null = null
  private lastError: string | null = null
  private enabledOnDaemon = false
  private stagedGrant: ComputerGrantSubmit | null = null
  private lastConsumedGrant: ComputerGrantSubmit | null = null
  private activeLease: LeaseMeta | null = null
  private activeLeaseView: ActiveComputerLeaseView | null = null
  private hud = new ComputerHud()
  private pill: ComputerPillController
  private walDir: string
  private shortcutRegistered = false
  private leaseTimer?: NodeJS.Timeout
  private generation = 0
  private pillLanguage: () => string
  private capabilitiesListener?: (payload: Record<string, unknown>) => void

  constructor(
    private readonly home: string,
    private readonly mainWindow: () => BrowserWindow | null,
    private readonly emitState: (state: ComputerUiState) => void,
    private readonly notifyDaemonStopped: (leaseId: string | null, reason: string) => void,
    pillHost?: Partial<Omit<ComputerPillHost, 'mainWindow' | 'onStop'>>
  ) {
    this.walDir = join(home, 'computer-receipts')
    this.pillLanguage = pillHost?.language ?? (() => 'en')
    this.pill = new ComputerPillController({
      ...pillHost,
      mainWindow,
      onStop: () => void this.emergencyStop('user_emergency_stop')
    })
    void this.pruneExpiredWal()

    powerMonitor.on('lock-screen', () => {
      void this.emergencyStop('screen_locked')
    })
    powerMonitor.on('suspend', () => {
      void this.emergencyStop('screen_locked')
    })
  }

  pillWebContentsId(): number | null {
    return this.pill.webContentsId()
  }

  handlePillAction(action: ComputerPillAction): Promise<boolean> | void {
    return this.pill.handleAction(action)
  }

  onMainWindowRevealed(): void {
    this.pill.onMainWindowRevealed()
  }

  pillController(): ComputerPillController {
    return this.pill
  }

  updateLiveSessions(sessions: IslandSessionItem[]): void {
    this.pill.setLiveSessions(sessions)
  }

  setIslandMode(mode: IslandPresentation): void {
    this.pill.setPreferredPresentation(mode, false)
  }

  updateVoiceState(voice: IslandVoiceState): void {
    this.pill.setVoiceState(voice)
  }

  syncIslandVisibility(): void {
    this.pill.syncVisibility()
  }

  setCapabilitiesListener(listener: (payload: Record<string, unknown>) => void): void {
    this.capabilitiesListener = listener
  }

  state(): ComputerUiState {
    return {
      enabled: this.enabledOnDaemon,
      helperReady: this.helperReady,
      accessibilityGranted: this.accessibilityGranted,
      screenRecordingGranted: this.screenRecordingGranted,
      activeLease: this.activeLeaseView,
      stagedGrant: this.stagedGrant,
      lastError: this.lastError
    }
  }

  /** Consumes any composer-staged grant for an outgoing `chat/submit`. */
  consumeStagedGrant(): ComputerGrantSubmit | undefined {
    const grant = this.stagedGrant ?? undefined
    if (grant) this.lastConsumedGrant = grant
    this.stagedGrant = null
    this.emitState(this.state())
    return grant
  }

  setDaemonEnabled(enabled: boolean): void {
    this.enabledOnDaemon = enabled
    this.emitState(this.state())
  }

  async onDaemonDisconnected(): Promise<void> {
    this.pill.setLiveSessions([])
    this.pill.setVoiceState({ available: false, phase: 'idle', continuous: false, level: 0 })
    await this.stopHelperLocally('connection_closed')
  }

  async registerPayload(): Promise<Record<string, unknown> | null> {
    const doc = await this.doctor()
    if (!doc.available || !doc.capabilities) return null
    return {
      capabilities: doc.capabilities,
      accessibilityGranted: doc.accessibilityGranted,
      screenRecordingGranted: doc.screenRecordingGranted,
      warnings: doc.error ? [doc.error] : []
    }
  }

  async handleUiRequest(request: ComputerUiRequest): Promise<unknown> {
    if (!request || typeof request !== 'object') throw new Error('Invalid computer UI request')
    switch (request.action) {
      case 'status':
        return this.state()
      case 'doctor':
        return this.doctor({ refreshHelper: Boolean(request.refresh) })
      case 'list_windows':
        return this.listPickableWindows()
      case 'prepare_grant': {
        if (request.target !== 'host_window') throw new Error('Virtual display unavailable')
        if (
          !Array.isArray(request.windows) ||
          request.windows.length === 0 ||
          request.windows.length > 3
        )
          throw new Error('Select 1 to 3 windows for a Computer Use lease.')
        this.stagedGrant = {
          grantId: randomUUID(),
          target: request.target,
          windows: request.windows,
          scope: request.scope,
          modality: request.modality,
          localOnly: Boolean(request.localOnly)
        }
        this.emitState(this.state())
        return this.state()
      }
      case 'clear_grant':
        this.stagedGrant = null
        this.emitState(this.state())
        return this.state()
      case 'stop':
        await this.emergencyStop('user_emergency_stop')
        return this.state()
      case 'open_privacy_settings':
        if (process.platform === 'darwin') {
          if (request.kind === 'screen_recording') {
            if (this.screenRecordingGranted !== true) {
              await this.callHelper('request_permission', { kind: 'screen_recording' }, 5_000).catch(
                () => {}
              )
            }
            await shell.openExternal(
              'x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture'
            )
          } else {
            let prompted = false
            try {
              if (typeof systemPreferences?.isTrustedAccessibilityClient === 'function') {
                if (!systemPreferences.isTrustedAccessibilityClient(false)) {
                  systemPreferences.isTrustedAccessibilityClient(true)
                }
                prompted = true
              }
            } catch {
              // fall back to helper below
            }
            if (!prompted && this.accessibilityGranted !== true) {
              await this.callHelper('request_permission', { kind: 'accessibility' }, 5_000).catch(
                () => {}
              )
            }
            await shell.openExternal(
              'x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility'
            )
          }
          await this.doctor().catch(() => {})
        }
        return this.state()
      default:
        throw new Error('Unsupported computer UI action')
    }
  }

  /** Handles daemon-initiated `computer/*` RPCs over `/ws/app/v1`. */
  async handleDaemonRequest(method: string, params: Record<string, unknown>): Promise<unknown> {
    switch (method) {
      case 'computer/status':
        return this.doctor()
      case 'computer/request_lease':
        return this.promptLeaseGrant(params)
      case 'computer/observe':
        return this.handleObserve(params)
      case 'computer/apply':
        return this.handleApply(params)
      case 'computer/confirm':
        return this.handleConfirm(params)
      case 'computer/stop':
        if (!params.leaseId) return { stopped: false }
        if (params.leaseId === this.activeLease?.leaseId) {
          await this.stopHelperLocally(String(params.reason || 'user_completed'), true)
          return { stopped: true }
        }
        if (params.leaseId === this.lastConsumedGrant?.grantId) {
          // The lease never became active here: the pill still says it is connecting.
          this.lastConsumedGrant = null
          if (!this.activeLease) this.pill.hide()
          return { stopped: true }
        }
        return { stopped: false }
      default:
        throw new Error(`Unsupported computer daemon RPC: ${method}`)
    }
  }

  async doctor(opts?: { refreshHelper?: boolean }): Promise<ComputerDoctorReport> {
    if (opts?.refreshHelper && !this.activeLease && this.helper && this.helperPending.size === 0) {
      // Respawn an idle helper so macOS re-reads freshly granted TCC permissions.
      const stale = this.helper
      this.helper = null
      this.helperReady = false
      try {
        stale.kill()
      } catch {
        // ignore
      }
    }
    const helperPath = await this.resolveHelperPath()
    if (!helperPath) {
      this.helperReady = false
      this.lastError = `Native helper binary not found for ${process.platform}`
      this.emitState(this.state())
      return {
        available: false,
        platform: process.platform,
        helperPath: null,
        accessibilityGranted: null,
        screenRecordingGranted: null,
        error: this.lastError
      }
    }
    try {
      const reply = (await this.callHelper('doctor', {}, 8_000)) as {
        capabilities?: Record<string, unknown>
        accessibilityGranted?: boolean
        screenRecordingGranted?: boolean
        displays?: DisplayNotchInfo[]
      }
      this.helperReady = true
      this.capabilities = reply.capabilities ?? null
      this.accessibilityGranted =
        typeof reply.accessibilityGranted === 'boolean' ? reply.accessibilityGranted : null
      this.screenRecordingGranted =
        typeof reply.screenRecordingGranted === 'boolean' ? reply.screenRecordingGranted : null
      if (Array.isArray(reply.displays)) {
        this.pill.setDisplayNotches(reply.displays)
      }
      this.lastError = null
      this.emitState(this.state())
      if (this.enabledOnDaemon && this.capabilities) {
        this.capabilitiesListener?.({
          capabilities: this.capabilities,
          accessibilityGranted: this.accessibilityGranted,
          screenRecordingGranted: this.screenRecordingGranted,
          warnings: []
        })
      }
      return {
        available: true,
        platform: process.platform,
        helperPath,
        accessibilityGranted: this.accessibilityGranted,
        screenRecordingGranted: this.screenRecordingGranted,
        capabilities: this.capabilities,
        displays: reply.displays
      }
    } catch (error) {
      const msg = error instanceof Error ? error.message : String(error)
      this.helperReady = false
      this.lastError = msg
      this.emitState(this.state())
      return {
        available: false,
        platform: process.platform,
        helperPath,
        accessibilityGranted: null,
        screenRecordingGranted: null,
        error: msg
      }
    }
  }

  async listPickableWindows(): Promise<PickableWindow[]> {
    const res = await this.callHelper('list_windows', {}, 10_000)
    return Array.isArray(res) ? (res as PickableWindow[]) : []
  }

  async emergencyStop(reason: string): Promise<void> {
    const leaseId = this.activeLease?.leaseId ?? null
    const stopped = this.stopHelperLocally(reason)
    this.notifyDaemonStopped(leaseId, reason)
    await stopped
  }

  dispose(): void {
    this.generation++
    clearTimeout(this.leaseTimer)
    this.unregisterEmergencyShortcut()
    this.hud.hide()
    this.pill.dispose()
    if (this.helper) {
      this.helper.kill()
      this.helper = null
    }
  }

  // MARK: - Lease Prompt, Observe, Apply (with 24h WAL), Confirm

  private async promptLeaseGrant(params: Record<string, unknown>): Promise<ComputerGrantSubmit> {
    if (params.target !== 'host_window') throw new Error('Virtual display unavailable')
    if (this.activeLease) throw new Error('A desktop lease is already active')
    const generation = ++this.generation
    const windows = await this.listPickableWindows()
    if (windows.length === 0)
      throw new Error('No eligible application windows found to lease for Computer Use.')
    const appHint = typeof params.appHint === 'string' ? params.appHint.toLowerCase() : ''
    const hotkey = String(params.emergencyHotkey || EMERGENCY_HOTKEY)
    const goal = String(params.goal || 'Operate window')
    const models = [...new Set([params.planner, params.groundingModel].filter(Boolean))].join(', ')
    const scope = (params.requiredScope as LeaseScope) || 'background_edit'
    const modality = (params.requestedModality as ModalityGrant) || 'ax_ocr_and_vision'

    // Sort matching app_hint window first so the user can approve in one click.
    const sorted = [...windows].sort((a, b) => {
      const am =
        appHint &&
        (a.appName.toLowerCase().includes(appHint) || a.appId.toLowerCase().includes(appHint))
          ? 0
          : 1
      const bm =
        appHint &&
        (b.appName.toLowerCase().includes(appHint) || b.appId.toLowerCase().includes(appHint))
          ? 0
          : 1
      return am - bm
    })
    const top = sorted.slice(0, 4)
    const buttons = [
      'Deny',
      ...top.map((w) => `${w.appName}${w.title ? ` — ${w.title.slice(0, 36)}` : ''}`)
    ]
    const detail = `Goal: ${goal}\nScope: ${scope} · Modality: ${modality}${models ? `\nModels: ${models}` : ''}`
    const copy = computerPillCopy(this.pillLanguage())
    let choice: { response: number }
    if (this.pill.supportsInlinePrompts()) {
      this.pill.stashDesktopWindows()
      choice = await this.pill.promptLease({
        title: copy.selectWindowTitle,
        subtitle: goal.slice(0, 72),
        detail,
        hotkey,
        options: top.map((w, idx) => ({
          index: idx + 1,
          appName: w.appName,
          title: w.title.slice(0, 44),
          appId: w.appId
        })),
        expiresAtMs: Number.isSafeInteger(params.expiresAtMs)
          ? Number(params.expiresAtMs)
          : undefined,
        targetBounds: top[0]?.bounds
      })
    } else {
      choice = await this.ask({
        type: 'question',
        title: 'Anda Computer Use — Select Window',
        message: `Allow Anda to operate a window?`,
        detail: `${detail}\nPress ${hotkey} anytime to stop immediately.`,
        buttons,
        defaultId: 0,
        cancelId: 0
      })
    }
    if (generation !== this.generation || this.activeLease) {
      this.pill.hide(true)
      throw new Error('Window request cancelled')
    }
    if (choice.response === 0) {
      this.pill.hide(true)
      throw new Error('User declined Computer Use window lease.')
    }
    const picked = top[choice.response - 1]
    if (!picked) {
      this.pill.hide(true)
      throw new Error('Invalid window choice')
    }
    const grant: ComputerGrantSubmit = {
      grantId: randomUUID(),
      target: String(params.target || 'host_window'),
      windows: [
        {
          windowId: picked.windowId,
          appId: picked.appId,
          appName: picked.appName,
          title: picked.title,
          pid: picked.pid,
          processStartMs: picked.processStartMs ?? 0
        }
      ],
      scope,
      modality,
      localOnly: false
    }
    if (this.pill.isCollapsedModeEnabled()) {
      this.pill.showExecuting({
        title: copy.running,
        subtitle: copy.connectingTo(picked.appName),
        accent: scope === 'interactive_input' ? 'foreground' : 'background',
        hotkey,
        targetBounds: picked.bounds
      })
    }
    // The daemon checks policy and acquires exclusivity before its first observation.
    this.lastConsumedGrant = grant
    return grant
  }

  /**
   * Asks the owner. The leased application is usually in front of Anda at this point, and a
   * dialog attached to a covered window would expire unseen. The helper brings the leased
   * window back before it sends input.
   */
  private ask(options: MessageBoxOptions): Promise<{ response: number }> {
    const parent = this.mainWindow()
    if (parent?.isMinimized()) parent.restore()
    parent?.show()
    app.focus({ steal: true })
    return parent ? dialog.showMessageBox(parent, options) : dialog.showMessageBox(options)
  }

  private leasedWindow(params: Record<string, unknown>): ComputerWindowSelection {
    const lease = this.activeLease
    const slot = Number(params.windowSlot)
    const win = lease?.windows[slot]
    if (
      !lease ||
      lease.leaseId !== params.leaseId ||
      Date.now() >= lease.expiresAtMs ||
      !win ||
      win.windowId !== params.windowId
    ) {
      throw new Error('Missing, expired or mismatched Computer Use lease')
    }
    return win
  }

  private async handleObserve(params: Record<string, unknown>): Promise<unknown> {
    const grant = this.lastConsumedGrant
    if (!this.activeLease && grant && params.leaseId === grant.grantId) {
      const expiresAtMs = Number(params.expiresAtMs)
      if (!Number.isSafeInteger(expiresAtMs) || expiresAtMs <= Date.now())
        throw new Error('Expired lease')
      this.activateLocalLease(
        grant,
        expiresAtMs,
        String(params.emergencyHotkey || EMERGENCY_HOTKEY)
      )
      this.lastConsumedGrant = null
    }
    const win = this.leasedWindow(params)
    const modality = this.activeLease!.modality
    if (
      ((params.mode === 'hybrid' || params.mode === 'zoom') && modality !== 'ax_ocr_and_vision') ||
      (params.mode === 'ocr' && modality === 'ax_only')
    )
      throw new Error('Observation not granted')
    const result = await this.callHelper('observe', { ...params, window: win }, 20_000)
    this.leasedWindow(params)
    const transform = (
      result as {
        transform?: {
          windowOriginX: number
          windowOriginY: number
          windowWidth: number
          windowHeight: number
        }
      }
    )?.transform
    if (transform && this.activeLease) {
      const bounds = {
        x: transform.windowOriginX,
        y: transform.windowOriginY,
        width: transform.windowWidth,
        height: transform.windowHeight
      }
      // The Windows helper reports physical pixels; Electron places windows in DIPs.
      this.activeLease.bounds =
        process.platform === 'win32' ? screen.screenToDipRect(null, bounds) : bounds
      const copy = computerPillCopy(this.pillLanguage())
      const minimalHud = this.pill.isCollapsedModeEnabled()
      this.hud.show(this.activeLease.bounds, win.appName, copy.observingLabel, this.activeLease.hotkey, {
        minimal: minimalHud
      })
      if (minimalHud) {
        this.pill.showExecuting({
          title: copy.running,
          subtitle: copy.observingApp(win.appName),
          accent: this.activeLease.scope === 'interactive_input' ? 'foreground' : 'background',
          hotkey: this.activeLease.hotkey,
          targetBounds: this.activeLease.bounds
        })
      }
    }
    return result
  }

  private async handleApply(params: Record<string, unknown>): Promise<unknown> {
    const leaseId = String(params.leaseId || '')
    const epoch = Number(params.epoch)
    const seq = Number(params.seq)
    const argsDigest = String(params.argsDigest || '')
    if (
      !/^[a-zA-Z0-9_-]{1,128}$/.test(leaseId) ||
      !Number.isSafeInteger(epoch) ||
      epoch < 1 ||
      !Number.isSafeInteger(seq) ||
      seq < 1 ||
      !argsDigest
    )
      throw new Error('Invalid receipt identity')

    // WAL deduplication check before dispatching to the OS helper.
    const existing = await this.readWal(leaseId, epoch, seq)
    if (existing) {
      if (existing.argsDigest !== argsDigest) {
        return {
          leaseId,
          epoch,
          seq,
          state: 'rejected',
          executedSteps: 0,
          abortedAt: 0,
          rejectCode: 'sequence_mismatch',
          message: 'WAL detected duplicate seq with mismatched args_digest',
          evidence: { kind: 'unverified', reason: 'wal_digest_mismatch' }
        }
      }
      return {
        leaseId,
        epoch,
        seq,
        state: existing.state === 'dispatched' ? 'unknown' : existing.state,
        executedSteps: existing.executedSteps ?? 0,
        rejectCode: existing.rejectCode,
        message: `Replayed WAL status (${existing.state}) without re-injecting OS input`,
        evidence: { kind: 'unverified', reason: 'wal_replay' }
      }
    }

    const win = this.leasedWindow(params)
    const lease = this.activeLease!
    const steps = Array.isArray(params.steps)
      ? (params.steps as Array<{ intent?: string; op?: string; x?: number; y?: number }>)
      : []
    const foreground = steps.some(
      (s) => !['ax_set_value', 'ax_press', 'ax_select'].includes(s.op ?? '')
    )
    if (
      !steps.length ||
      steps.length > 3 ||
      lease.scope === 'observe_only' ||
      ((foreground || params.allowForeground) && lease.scope !== 'interactive_input') ||
      (params.observeAfter === 'hybrid' && lease.modality !== 'ax_ocr_and_vision')
    ) {
      throw new Error('Action not granted')
    }
    const confirmation = lease.confirmation
    if (confirmation) {
      if (
        !confirmation.approved ||
        confirmation.digest !== argsDigest ||
        confirmation.layoutEpoch !== params.layoutEpoch ||
        confirmation.observationId !== params.observationId ||
        Date.now() >= confirmation.expiresAt
      ) {
        throw new Error('Action does not match the confirmed observation')
      }
      delete lease.confirmation
    }
    // Exclusive create makes concurrent duplicate requests fail before dispatch.
    await this.writeWal({
      leaseId,
      epoch,
      seq,
      argsDigest,
      state: 'dispatched',
      updatedAt: Date.now()
    })

    this.leasedWindow(params)
    const copy = computerPillCopy(this.pillLanguage())
    const stepLabel = steps[0]?.intent || copy.executingStep
    if (this.activeLeaseView) {
      this.activeLeaseView = { ...this.activeLeaseView, currentStep: stepLabel }
      this.emitState(this.state())
    }
    // Helpers scroll in the middle of the window when a step has no coordinates.
    const pointerTargets = steps
      .filter((s) => POINTER_OPS.includes(s.op ?? ''))
      .map((s) => ({ xNorm: s.x ?? 500, yNorm: s.y ?? 500 }))
    const minimalHud = this.pill.isCollapsedModeEnabled()
    const bounds = lease.bounds
    if (minimalHud) {
      this.pill.showExecuting({
        title: copy.running,
        subtitle: `${win.appName} · ${stepLabel}`,
        accent: foreground ? 'foreground' : 'background',
        hotkey: lease.hotkey,
        targetBounds: bounds
      })
    }
    if (bounds) {
      // Once the pill is where this step puts it, clear it off every point of the batch.
      this.pill.dodgePoints(
        pointerTargets.map(({ xNorm, yNorm }) => ({
          x: bounds.x + (bounds.width * xNorm) / 1000,
          y: bounds.y + (bounds.height * yNorm) / 1000
        }))
      )
      this.hud.show(bounds, win.appName, stepLabel, lease.hotkey, {
        minimal: minimalHud,
        pulse: pointerTargets[0]
      })
    }

    try {
      const receipt = (await this.callHelper(
        'apply',
        {
          ...params,
          window: win,
          hudWindowId: this.hud.windowId()
        },
        Number(params.settleTimeoutMs || 1500) + 15_000
      )) as { state?: string; rejectCode?: string; executedSteps?: number }
      const stateVal =
        receipt?.state === 'verified' || receipt?.state === 'rejected' ? receipt.state : 'unknown'
      await this.writeWal({
        leaseId,
        epoch,
        seq,
        argsDigest,
        state: stateVal,
        rejectCode: receipt?.rejectCode,
        executedSteps: receipt?.executedSteps,
        updatedAt: Date.now()
      })
      return receipt
    } catch (error) {
      await this.writeWal({
        leaseId,
        epoch,
        seq,
        argsDigest,
        state: 'unknown',
        updatedAt: Date.now()
      })
      const msg = error instanceof Error ? error.message : String(error)
      return {
        leaseId,
        epoch,
        seq,
        state: 'unknown',
        executedSteps: 0,
        abortedAt: 0,
        message: `Helper interrupted after dispatch: ${msg}`,
        evidence: { kind: 'unverified', reason: msg }
      }
    }
  }

  private async handleConfirm(params: Record<string, unknown>): Promise<unknown> {
    // Actions are serialized. A helper stop here would destroy the observation being approved.
    this.leasedWindow(params)
    const expired = () =>
      !Number.isSafeInteger(params.expiresAtMs) || Date.now() >= Number(params.expiresAtMs)
    if (expired()) return { decision: 'expired' }
    const intent = String(params.intent || 'Perform action')
    const riskReason = String(params.riskReason || 'High-impact action')
    const preview =
      typeof params.valuePreview === 'string' ? `\nPreview: ${params.valuePreview}` : ''
    const layoutEpoch = Number(params.layoutEpoch)
    const confirmation = {
      observationId: String(params.observationId || ''),
      layoutEpoch,
      digest: String(params.argsDigest || ''),
      expiresAt: Number(params.expiresAtMs),
      approved: false
    }
    if (!confirmation.observationId || !confirmation.digest || !Number.isSafeInteger(layoutEpoch))
      throw new Error('Invalid confirmation identity')
    this.activeLease!.confirmation = confirmation
    const lease = this.activeLease!
    const win = lease.windows[Number(params.windowSlot)]
    const copy = computerPillCopy(this.pillLanguage())
    let choice: { response: number }
    if (this.pill.supportsInlinePrompts()) {
      choice = await this.pill.promptConfirm({
        title: copy.confirmTitle,
        subtitle: win ? `${win.appName} · ${intent}` : intent,
        detail: riskReason,
        preview: typeof params.valuePreview === 'string' ? params.valuePreview : undefined,
        hotkey: lease.hotkey,
        expiresAtMs: Number(params.expiresAtMs),
        targetBounds: lease.bounds
      })
    } else {
      choice = await this.ask({
        type: 'warning',
        title: 'Confirm Computer Use Action',
        message: intent,
        detail: `${riskReason}${preview}`,
        buttons: ['Deny & Stop', 'Approve Once'],
        defaultId: 0,
        cancelId: 0
      })
    }
    this.leasedWindow(params)
    if (expired()) {
      if (this.pill.isCollapsedModeEnabled()) {
        this.pill.showExecuting({
          title: copy.confirmExpired,
          subtitle: win?.appName || 'Window',
          accent: 'warning',
          hotkey: lease.hotkey,
          targetBounds: lease.bounds
        })
      }
      return { decision: 'expired' }
    }
    if (choice.response === 1) {
      confirmation.approved = true
      if (this.pill.isCollapsedModeEnabled()) {
        this.pill.showExecuting({
          title: copy.running,
          subtitle: win ? `${win.appName} · ${intent}` : intent,
          accent: 'foreground',
          hotkey: lease.hotkey,
          targetBounds: lease.bounds
        })
      }
      return { decision: 'approved', confirmed_layout_epoch: layoutEpoch }
    }
    return { decision: 'denied', reason: 'User declined confirmation prompt' }
  }

  private activateLocalLease(
    grant: ComputerGrantSubmit,
    expiresAtMs: number,
    hotkey: string
  ): void {
    const { grantId: leaseId, windows, scope, modality } = grant
    this.registerEmergencyShortcut(hotkey)
    if (!this.shortcutRegistered && scope !== 'observe_only') {
      throw new Error(
        'Emergency shortcut unavailable. Choose another hotkey before allowing input.'
      )
    }
    this.activeLease = { leaseId, windows, scope, modality, expiresAtMs, hotkey }
    this.leaseTimer = setTimeout(
      () => void this.emergencyStop('lease_expired'),
      expiresAtMs - Date.now()
    )
    this.leaseTimer.unref()
    this.activeLeaseView = {
      leaseId,
      appName: windows[0]?.appName || 'Window',
      windowTitle: windows[0]?.title || '',
      scope,
      modality
    }
    this.pill.stashDesktopWindows()
    if (this.pill.isCollapsedModeEnabled()) {
      const copy = computerPillCopy(this.pillLanguage())
      this.pill.showExecuting({
        title: copy.running,
        subtitle: copy.operatingApp(this.activeLeaseView.appName),
        accent: scope === 'interactive_input' ? 'foreground' : 'background',
        hotkey
      })
    }
    this.emitState(this.state())
  }

  private async stopHelperLocally(reason: string, activeOnly = false): Promise<void> {
    this.generation++
    clearTimeout(this.leaseTimer)
    const previousLease = this.activeLease
    const previousView = this.activeLeaseView
    // A new submission can already have a grant when the previous lease ends.
    if (!activeOnly) {
      this.lastConsumedGrant = null
      this.stagedGrant = null
    }
    this.unregisterEmergencyShortcut()
    this.hud.hide()
    this.activeLease = null
    this.activeLeaseView = null
    if (this.helper) {
      // Never queue an emergency stop behind a blocking native operation.
      if (reason !== 'user_completed' && reason !== 'user_handoff') this.helper.kill()
      else await this.callHelper('stop', {}, 2_000).catch(() => {})
    }
    const appName = previousView?.appName || previousLease?.windows[0]?.appName || 'Window'
    const hotkey = previousLease?.hotkey ?? EMERGENCY_HOTKEY
    const copy = computerPillCopy(this.pillLanguage())
    if (reason === 'user_handoff' && this.pill.isCollapsedModeEnabled()) {
      // Keep the main window stashed so it does not cover the target window. The task may have
      // stopped anywhere, not only at a final Send or Save, so do not ask to submit.
      this.pill.showHandoff({
        title: copy.handoffTitle,
        subtitle: copy.handoffSubtitle(appName),
        hotkey,
        targetBounds: previousLease?.bounds
      })
    } else if (
      reason === 'user_completed' &&
      this.pill.isCollapsedModeEnabled() &&
      this.pill.hasStashedMainWindow()
    ) {
      this.pill.showCompletedAndRestore({
        title: copy.taskEndedTitle,
        subtitle: appName,
        hotkey,
        targetBounds: previousLease?.bounds
      })
    } else {
      this.pill.hide(true)
    }
    this.emitState(this.state())
  }

  private registerEmergencyShortcut(hotkey: string): void {
    if (this.shortcutRegistered) return
    try {
      this.shortcutRegistered = globalShortcut.register(hotkey, () => {
        void this.emergencyStop('user_emergency_stop')
      })
    } catch {
      this.shortcutRegistered = false
    }
  }

  private unregisterEmergencyShortcut(): void {
    if (!this.shortcutRegistered) return
    try {
      globalShortcut.unregister(this.activeLease?.hotkey ?? EMERGENCY_HOTKEY)
    } catch {
      // ignore
    }
    this.shortcutRegistered = false
  }

  // MARK: - Signed Native Helper Subprocess (Inherited Stdio Pipe)

  private async resolveHelperPath(): Promise<string | null> {
    const bin =
      process.platform === 'win32'
        ? 'anda-computer-helper.exe'
        : process.platform === 'linux'
          ? 'anda-computer-helper.py'
          : 'anda-computer-helper'
    const candidates = app.isPackaged
      ? [join(process.resourcesPath, 'computer', bin)]
      : [
          resolve(__dirname, '../../resources/computer', bin),
          resolve(__dirname, '../../native/linux-helper', bin)
        ]
    for (const candidate of candidates) {
      try {
        await access(candidate)
        return candidate
      } catch {
        // try next
      }
    }
    return null
  }

  private async ensureHelper(): Promise<ChildProcessWithoutNullStreams> {
    if (this.helper && !this.helper.killed && this.helper.exitCode === null) return this.helper
    const path = await this.resolveHelperPath()
    if (!path) throw new Error('Signed anda-computer-helper binary is not installed.')
    // Another request may have started the helper during path resolution.
    if (this.helper && !this.helper.killed && this.helper.exitCode === null) return this.helper
    const command = path.endsWith('.py') ? 'python3' : path
    const args = path.endsWith('.py')
      ? [path, '--stdio-rpc', '--parent-pid', String(process.pid)]
      : ['--stdio-rpc', '--parent-pid', String(process.pid)]

    const child = spawn(command, args, {
      stdio: ['pipe', 'pipe', 'pipe']
    })
    this.helper = child

    const rl = createInterface({ input: child.stdout })
    rl.on('line', (line) => {
      if (!line || Buffer.byteLength(line) > MAX_FRAME_BYTES) return
      let msg: { id?: number; result?: unknown; error?: { message?: string } }
      try {
        msg = JSON.parse(line)
      } catch {
        return
      }
      if (typeof msg.id !== 'number') return
      const pending = this.helperPending.get(msg.id)
      if (!pending) return
      this.helperPending.delete(msg.id)
      clearTimeout(pending.timer)
      if (msg.error) pending.reject(new Error(msg.error.message || 'Helper RPC failed'))
      else pending.resolve(msg.result)
    })

    const closed = () => {
      if (this.helper !== child) return
      this.helper = null
      this.helperReady = false
      for (const [id, pending] of this.helperPending) {
        this.helperPending.delete(id)
        clearTimeout(pending.timer)
        pending.reject(new Error('Computer helper exited unexpectedly'))
      }
      if (this.activeLease) void this.emergencyStop('connection_closed')
    }
    child.on('exit', closed)
    child.on('error', closed)
    child.stdin.on('error', closed)
    child.stderr.resume()
    return child
  }

  private async callHelper(
    method: string,
    params: Record<string, unknown>,
    timeoutMs: number
  ): Promise<unknown> {
    const generation = this.generation
    const child = await this.ensureHelper()
    if (generation !== this.generation && (method === 'apply' || method === 'observe'))
      throw new Error('Desktop task was stopped')
    const id = ++this.helperSeq
    const payload = JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n'
    if (Buffer.byteLength(payload) > MAX_FRAME_BYTES) {
      throw new Error('Helper RPC payload exceeds maximum frame size')
    }
    return new Promise((resolvePromise, rejectPromise) => {
      const timer = setTimeout(() => {
        this.helperPending.delete(id)
        rejectPromise(new Error(`Helper RPC ${method} timed out`))
      }, timeoutMs)
      this.helperPending.set(id, { resolve: resolvePromise, reject: rejectPromise, timer })
      child.stdin.write(payload, (err) => {
        if (err) {
          this.helperPending.delete(id)
          clearTimeout(timer)
          rejectPromise(err)
        }
      })
    })
  }

  // MARK: - Durable 24h WAL (Metadata Only — Zero User Text or Images)

  private walPath(leaseId: string, epoch: number, seq: number): string {
    const safeLease = leaseId.replace(/[^a-zA-Z0-9_-]/g, '_')
    return join(this.walDir, `${safeLease}-${epoch}-${seq}.json`)
  }

  private async readWal(leaseId: string, epoch: number, seq: number): Promise<WalRecord | null> {
    try {
      const raw = await readFile(this.walPath(leaseId, epoch, seq), 'utf8')
      const record = JSON.parse(raw) as WalRecord
      if (record?.leaseId !== leaseId || record.epoch !== epoch || record.seq !== seq)
        throw new Error('Receipt identity mismatch')
      return record
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code === 'ENOENT') return null
      throw error
    }
  }

  private async writeWal(record: WalRecord): Promise<void> {
    await mkdir(this.walDir, { recursive: true })
    const file = this.walPath(record.leaseId, record.epoch, record.seq)
    const intent = record.state === 'dispatched'
    const dest = intent ? file : `${file}.${randomUUID()}.tmp`
    await writeFile(dest, JSON.stringify(record), { flag: 'wx', flush: true, mode: 0o600 })
    if (!intent) await rename(dest, file)
  }

  private async pruneExpiredWal(): Promise<void> {
    const cutoff = Date.now() - WAL_TTL_MS
    const files = await readdir(this.walDir).catch(() => [])
    for (const file of files) {
      if (!file.endsWith('.json')) continue
      const full = join(this.walDir, file)
      try {
        const rec = JSON.parse(await readFile(full, 'utf8')) as Partial<WalRecord>
        if (rec.updatedAt && rec.updatedAt < cutoff) await rm(full, { force: true })
      } catch {
        // An unreadable intent is still evidence of a possible dispatch.
      }
    }
  }
}
