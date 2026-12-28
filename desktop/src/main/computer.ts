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

import { app, dialog, globalShortcut, powerMonitor, shell, type BrowserWindow } from 'electron'
import { spawn, type ChildProcessWithoutNullStreams } from 'node:child_process'
import { createInterface } from 'node:readline'
import { access, mkdir, readdir, readFile, rm, writeFile } from 'node:fs/promises'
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
  ComputerUiRequest,
  ComputerUiState,
  PickableWindow
} from '../shared/computer'
import { ComputerHud } from './computer-hud'

const WAL_TTL_MS = 24 * 60 * 60 * 1000
const MAX_FRAME_BYTES = 8 * 1024 * 1024
const EMERGENCY_HOTKEY = 'CommandOrControl+Shift+Escape'

interface WalRecord {
  leaseId: string
  epoch: number
  seq: number
  argsDigest: string
  state: 'dispatched' | 'verified' | 'rejected' | 'unknown'
  rejectCode?: string
  updatedAt: number
}

interface HelperPending {
  resolve(value: unknown): void
  reject(error: Error): void
  timer: NodeJS.Timeout
}

interface LeaseMeta {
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
  private walDir: string
  private shortcutRegistered = false

  constructor(
    private readonly home: string,
    private readonly mainWindow: () => BrowserWindow | null,
    private readonly emitState: (state: ComputerUiState) => void,
    private readonly notifyDaemonStopped: (leaseId: string | null, reason: string) => void
  ) {
    this.walDir = join(home, 'computer-receipts')
    void this.pruneExpiredWal()

    powerMonitor.on('lock-screen', () => {
      void this.emergencyStop('screen_locked')
    })
    powerMonitor.on('suspend', () => {
      void this.emergencyStop('screen_locked')
    })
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
    if (this.activeLease) {
      await this.stopHelperLocally('connection_closed')
    }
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
        return this.doctor()
      case 'list_windows':
        return this.listPickableWindows()
      case 'prepare_grant': {
        if (!Array.isArray(request.windows) || request.windows.length === 0 || request.windows.length > 3)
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
          const url =
            request.kind === 'screen_recording'
              ? 'x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture'
              : 'x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility'
          await shell.openExternal(url)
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
        await this.stopHelperLocally(String(params.reason || 'user_completed'))
        return { stopped: true }
      default:
        throw new Error(`Unsupported computer daemon RPC: ${method}`)
    }
  }

  async doctor(): Promise<ComputerDoctorReport> {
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
      }
      this.helperReady = true
      this.capabilities = reply.capabilities ?? null
      this.accessibilityGranted =
        typeof reply.accessibilityGranted === 'boolean' ? reply.accessibilityGranted : null
      this.screenRecordingGranted =
        typeof reply.screenRecordingGranted === 'boolean' ? reply.screenRecordingGranted : null
      this.lastError = null
      this.emitState(this.state())
      return {
        available: true,
        platform: process.platform,
        helperPath,
        accessibilityGranted: this.accessibilityGranted,
        screenRecordingGranted: this.screenRecordingGranted,
        capabilities: this.capabilities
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
    await this.stopHelperLocally(reason)
    this.notifyDaemonStopped(leaseId, reason)
  }

  dispose(): void {
    this.unregisterEmergencyShortcut()
    this.hud.hide()
    if (this.helper) {
      this.helper.kill()
      this.helper = null
    }
  }

  // MARK: - Lease Prompt, Observe, Apply (with 24h WAL), Confirm

  private async promptLeaseGrant(params: Record<string, unknown>): Promise<ComputerGrantSubmit> {
    const windows = await this.listPickableWindows()
    if (windows.length === 0)
      throw new Error('No eligible application windows found to lease for Computer Use.')
    const appHint = typeof params.appHint === 'string' ? params.appHint.toLowerCase() : ''
    const goal = String(params.goal || 'Operate window')
    const scope = (params.requiredScope as LeaseScope) || 'background_edit'
    const modality = (params.requestedModality as ModalityGrant) || 'ax_ocr_and_vision'

    // Sort matching app_hint window first so the user can approve in one click.
    const sorted = [...windows].sort((a, b) => {
      const am = appHint && (a.appName.toLowerCase().includes(appHint) || a.appId.toLowerCase().includes(appHint)) ? 0 : 1
      const bm = appHint && (b.appName.toLowerCase().includes(appHint) || b.appId.toLowerCase().includes(appHint)) ? 0 : 1
      return am - bm
    })
    const top = sorted.slice(0, 4)
    const buttons = ['Deny', ...top.map((w) => `${w.appName}${w.title ? ` — ${w.title.slice(0, 36)}` : ''}`)]
    const parent = this.mainWindow()
    const choice = await (parent
      ? dialog.showMessageBox(parent, {
          type: 'question',
          title: 'Anda Computer Use — Select Window',
          message: `Allow Anda to operate a window?`,
          detail: `Goal: ${goal}\nScope: ${scope}\nModality: ${modality}\nPress ${EMERGENCY_HOTKEY} anytime to stop immediately.`,
          buttons,
          defaultId: 0,
          cancelId: 0
        })
      : dialog.showMessageBox({
          type: 'question',
          title: 'Anda Computer Use — Select Window',
          message: `Allow Anda to operate a window?`,
          detail: `Goal: ${goal}\nScope: ${scope}\nModality: ${modality}`,
          buttons,
          defaultId: 0,
          cancelId: 0
        }))
    if (choice.response === 0) throw new Error('User declined Computer Use window lease.')
    const picked = top[choice.response - 1]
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
    this.activateLocalLease(grant.grantId, grant.windows, scope, modality, picked.bounds)
    return grant
  }

  private async handleObserve(params: Record<string, unknown>): Promise<unknown> {
    const leaseId = String(params.leaseId || '')
    if (!this.activeLease && leaseId && this.lastConsumedGrant) {
      const g = this.lastConsumedGrant
      this.activateLocalLease(leaseId, g.windows, g.scope, g.modality)
      this.lastConsumedGrant = null
    }
    const slot = Number(params.windowSlot || 0)
    const win = this.activeLease?.windows[slot]
    const windowId = String(params.windowId || win?.windowId || '')
    const result = await this.callHelper(
      'observe',
      {
        ...params,
        windowId
      },
      20_000
    )
    const transform = (result as { transform?: { windowOriginX: number; windowOriginY: number; windowWidth: number; windowHeight: number } })?.transform
    if (transform && this.activeLease) {
      this.activeLease.bounds = {
        x: transform.windowOriginX,
        y: transform.windowOriginY,
        width: transform.windowWidth,
        height: transform.windowHeight
      }
      this.hud.show(this.activeLease.bounds, this.activeLeaseView?.appName || 'Window', 'Observing...')
    }
    return result
  }

  private async handleApply(params: Record<string, unknown>): Promise<unknown> {
    const leaseId = String(params.leaseId || '')
    const epoch = Number(params.epoch || 1)
    const seq = Number(params.seq || 0)
    const argsDigest = String(params.argsDigest || '')
    const slot = Number(params.windowSlot || 0)
    const win = this.activeLease?.windows[slot]
    const windowId = String(params.windowId || win?.windowId || '')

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
        executedSteps: existing.state === 'verified' ? 1 : 0,
        rejectCode: existing.rejectCode,
        message: `Replayed WAL status (${existing.state}) without re-injecting OS input`,
        evidence: { kind: 'unverified', reason: 'wal_replay' }
      }
    }

    // Write durable intent BEFORE forwarding to native helper (fail closed if WAL fails!).
    await this.writeWal({
      leaseId,
      epoch,
      seq,
      argsDigest,
      state: 'dispatched',
      updatedAt: Date.now()
    })

    const steps = Array.isArray(params.steps) ? (params.steps as Array<{ intent?: string }>) : []
    const stepLabel = steps[0]?.intent || 'Executing step'
    if (this.activeLeaseView) {
      this.activeLeaseView = { ...this.activeLeaseView, currentStep: stepLabel }
      this.emitState(this.state())
    }
    if (this.activeLease?.bounds) {
      this.hud.show(this.activeLease.bounds, this.activeLeaseView?.appName || 'Window', stepLabel)
    }

    try {
      const receipt = (await this.callHelper(
        'apply',
        { ...params, windowId },
        Number(params.settleTimeoutMs || 1500) + 15_000
      )) as { state?: string; rejectCode?: string }
      const stateVal =
        receipt?.state === 'verified' || receipt?.state === 'rejected'
          ? receipt.state
          : 'unknown'
      await this.writeWal({
        leaseId,
        epoch,
        seq,
        argsDigest,
        state: stateVal,
        rejectCode: receipt?.rejectCode,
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
    // Pause synthetic input while user reviews the confirmation prompt.
    await this.callHelper('stop', {}, 2_000).catch(() => {})
    const intent = String(params.intent || 'Perform action')
    const riskReason = String(params.riskReason || 'High-impact action')
    const preview = typeof params.valuePreview === 'string' ? `\nPreview: ${params.valuePreview}` : ''
    const layoutEpoch = Number(params.layoutEpoch || 1)
    const parent = this.mainWindow()
    const choice = await (parent
      ? dialog.showMessageBox(parent, {
          type: 'warning',
          title: 'Confirm Computer Use Action',
          message: intent,
          detail: `${riskReason}${preview}`,
          buttons: ['Deny & Stop', 'Approve Once'],
          defaultId: 0,
          cancelId: 0
        })
      : dialog.showMessageBox({
          type: 'warning',
          title: 'Confirm Computer Use Action',
          message: intent,
          detail: `${riskReason}${preview}`,
          buttons: ['Deny & Stop', 'Approve Once'],
          defaultId: 0,
          cancelId: 0
        }))
    if (choice.response === 1) {
      return { decision: 'approved', confirmed_layout_epoch: layoutEpoch }
    }
    return { decision: 'denied', reason: 'User declined confirmation prompt' }
  }

  private activateLocalLease(
    leaseId: string,
    windows: ComputerWindowSelection[],
    scope: LeaseScope,
    modality: ModalityGrant,
    bounds?: { x: number; y: number; width: number; height: number }
  ): void {
    this.activeLease = { leaseId, windows, scope, modality, bounds }
    this.activeLeaseView = {
      leaseId,
      appName: windows[0]?.appName || 'Window',
      windowTitle: windows[0]?.title || '',
      scope,
      modality
    }
    this.registerEmergencyShortcut()
    if (bounds) this.hud.show(bounds, this.activeLeaseView.appName, 'Lease active')
    this.emitState(this.state())
  }

  private async stopHelperLocally(_reason: string): Promise<void> {
    this.unregisterEmergencyShortcut()
    this.hud.hide()
    this.activeLease = null
    this.activeLeaseView = null
    if (this.helper) {
      await this.callHelper('stop', {}, 2_000).catch(() => {})
    }
    this.emitState(this.state())
  }

  private registerEmergencyShortcut(): void {
    if (this.shortcutRegistered) return
    try {
      this.shortcutRegistered = globalShortcut.register(EMERGENCY_HOTKEY, () => {
        void this.emergencyStop('user_emergency_stop')
      })
    } catch {
      this.shortcutRegistered = false
    }
  }

  private unregisterEmergencyShortcut(): void {
    if (!this.shortcutRegistered) return
    try {
      globalShortcut.unregister(EMERGENCY_HOTKEY)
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

    child.on('exit', () => {
      this.helper = null
      for (const [id, pending] of this.helperPending) {
        this.helperPending.delete(id)
        clearTimeout(pending.timer)
        pending.reject(new Error('Computer helper exited unexpectedly'))
      }
    })
    return child
  }

  private async callHelper(method: string, params: Record<string, unknown>, timeoutMs: number): Promise<unknown> {
    const child = await this.ensureHelper()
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
      return JSON.parse(raw) as WalRecord
    } catch {
      return null
    }
  }

  private async writeWal(record: WalRecord): Promise<void> {
    await mkdir(this.walDir, { recursive: true })
    await writeFile(this.walPath(record.leaseId, record.epoch, record.seq), JSON.stringify(record))
  }

  private async pruneExpiredWal(): Promise<void> {
    const cutoff = Date.now() - WAL_TTL_MS
    const files = await readdir(this.walDir).catch(() => [])
    for (const file of files) {
      if (!file.endsWith('.json')) continue
      const full = join(this.walDir, file)
      try {
        const rec = JSON.parse(await readFile(full, 'utf8')) as Partial<WalRecord>
        if (!rec.updatedAt || rec.updatedAt < cutoff) await rm(full, { force: true })
      } catch {
        await rm(full, { force: true }).catch(() => {})
      }
    }
  }
}
