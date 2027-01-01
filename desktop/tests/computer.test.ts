import { mkdtemp, readdir, writeFile, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { describe, expect, test, vi } from 'vitest'

// Mock electron modules used by ComputerService so WAL & state machine logic
// can be tested deterministically in Node without a display server.
vi.mock('electron', () => ({
  app: { isPackaged: false, focus: vi.fn() },
  dialog: { showMessageBox: vi.fn(async () => ({ response: 0 })) },
  globalShortcut: {
    register: vi.fn(() => true),
    unregister: vi.fn()
  },
  powerMonitor: { on: vi.fn(), getSystemIdleState: vi.fn(() => 'active') },
  screen: {
    screenToDipRect: vi.fn((_window: unknown, rect: Record<string, number>) =>
      Object.fromEntries(Object.entries(rect).map(([key, value]) => [key, value / 1.5]))
    )
  },
  shell: { openExternal: vi.fn(async () => {}) },
  systemPreferences: {
    isTrustedAccessibilityClient: vi.fn(() => false),
    getMediaAccessStatus: vi.fn(() => 'unknown')
  },
  BrowserWindow: vi.fn()
}))

import { ComputerService } from '../src/main/computer'
import { ComputerHud } from '../src/main/computer-hud'
import type { ComputerPillHost } from '../src/main/computer-pill'
import type { ComputerGrantSubmit } from '../src/shared/app-protocol'
import { PILL_LAYOUT } from '../src/shared/computer'
import { computerPillCopy, computerPillLocale } from '../src/shared/computer-pill-i18n'

describe('ComputerService WAL & lease lifecycle', () => {
  test('replays recorded WAL status without re-dispatching and rejects digest mismatch', async () => {
    const home = await mkdtemp(join(tmpdir(), 'anda-computer-wal-'))
    try {
      const stopped: Array<[string | null, string]> = []
      const svc = new ComputerService(
        home,
        () => null,
        () => {},
        (leaseId, reason) => stopped.push([leaseId, reason])
      )

      // Seed a durable WAL entry as if Desktop crashed right after dispatching seq=1.
      const walDir = join(home, 'computer-receipts')
      const fs = await import('node:fs/promises')
      await fs.mkdir(walDir, { recursive: true })
      await writeFile(
        join(walDir, 'lease_1-1-1.json'),
        JSON.stringify({
          leaseId: 'lease_1',
          epoch: 1,
          seq: 1,
          argsDigest: 'digest_abc',
          state: 'dispatched',
          updatedAt: Date.now()
        })
      )

      // Same (lease, epoch, seq) + same digest must replay as `unknown` (never re-injecting OS input).
      const replayed = (await svc.handleDaemonRequest('computer/apply', {
        leaseId: 'lease_1',
        epoch: 1,
        seq: 1,
        argsDigest: 'digest_abc',
        windowSlot: 0,
        windowId: '100',
        steps: []
      })) as { state: string }
      expect(replayed.state).toBe('unknown')

      // Same (lease, epoch, seq) + different digest MUST reject with sequence_mismatch.
      const mismatched = (await svc.handleDaemonRequest('computer/apply', {
        leaseId: 'lease_1',
        epoch: 1,
        seq: 1,
        argsDigest: 'digest_tampered',
        windowSlot: 0,
        windowId: '100',
        steps: []
      })) as { state: string; rejectCode?: string }
      expect(mismatched.state).toBe('rejected')
      expect(mismatched.rejectCode).toBe('sequence_mismatch')

      await svc.emergencyStop('user_emergency_stop')
      expect(stopped).toEqual([[null, 'user_emergency_stop']])
      svc.dispose()
    } finally {
      await rm(home, { recursive: true, force: true })
    }
  })

  test('prunes expired WAL entries older than 24 hours on startup', async () => {
    const home = await mkdtemp(join(tmpdir(), 'anda-computer-prune-'))
    try {
      const walDir = join(home, 'computer-receipts')
      const fs = await import('node:fs/promises')
      await fs.mkdir(walDir, { recursive: true })
      await writeFile(
        join(walDir, 'expired-1-1.json'),
        JSON.stringify({
          leaseId: 'expired',
          epoch: 1,
          seq: 1,
          argsDigest: 'd1',
          state: 'verified',
          updatedAt: Date.now() - 25 * 60 * 60 * 1000
        })
      )
      await writeFile(
        join(walDir, 'fresh-1-1.json'),
        JSON.stringify({
          leaseId: 'fresh',
          epoch: 1,
          seq: 1,
          argsDigest: 'd2',
          state: 'verified',
          updatedAt: Date.now()
        })
      )

      const svc = new ComputerService(
        home,
        () => null,
        () => {},
        () => {}
      )
      // Allow async startup pruning to flush.
      await new Promise((r) => setTimeout(r, 50))
      const remaining = await readdir(walDir)
      expect(remaining).toEqual(['fresh-1-1.json'])
      svc.dispose()
    } finally {
      await rm(home, { recursive: true, force: true })
    }
  })

  test('stages and consumes composer grants once and rejects invalid window counts', async () => {
    const home = await mkdtemp(join(tmpdir(), 'anda-computer-grant-'))
    try {
      const svc = new ComputerService(
        home,
        () => null,
        () => {},
        () => {}
      )
      await expect(
        svc.handleUiRequest({
          action: 'prepare_grant',
          target: 'host_window',
          windows: [],
          scope: 'background_edit',
          modality: 'ax_only'
        })
      ).rejects.toThrow('1 to 3 windows')

      await svc.handleUiRequest({
        action: 'prepare_grant',
        target: 'host_window',
        windows: [
          {
            windowId: '42',
            appId: 'com.apple.TextEdit',
            appName: 'TextEdit',
            title: 'Untitled',
            pid: 99,
            processStartMs: 123
          }
        ],
        scope: 'background_edit',
        modality: 'ax_ocr_and_vision',
        localOnly: true
      })

      const first = svc.consumeStagedGrant()
      expect(first?.windows).toHaveLength(1)
      expect(first?.localOnly).toBe(true)
      // Second consume must return undefined (one-time grant).
      expect(svc.consumeStagedGrant()).toBeUndefined()
      svc.dispose()
    } finally {
      await rm(home, { recursive: true, force: true })
    }
  })
})

describe('Desktop Computer Use authorization', () => {
  const win = {
    windowId: '42',
    appId: 'com.apple.textedit',
    appName: 'TextEdit',
    title: 'Document',
    pid: 99,
    processStartMs: 123
  }

  async function setup(scope: 'observe_only' | 'background_edit' = 'background_edit') {
    const home = await mkdtemp(join(tmpdir(), 'anda-computer-active-'))
    const stopped = vi.fn()
    const service = new ComputerService(
      home,
      () => null,
      () => {},
      stopped
    )
    const helper = vi.fn(async (op: string, params: Record<string, unknown>) => {
      if (op === 'list_windows') return [win]
      if (op === 'apply') return { state: 'verified', executedSteps: 1 }
      return { observationId: 'obs_1', window: params.window }
    })
    vi.spyOn(service as unknown as { callHelper: typeof helper }, 'callHelper').mockImplementation(
      helper
    )
    const { dialog } = await import('electron')
    vi.mocked(dialog.showMessageBox).mockResolvedValueOnce({ response: 1, checkboxChecked: false })
    const grant = (await service.handleDaemonRequest('computer/request_lease', {
      target: 'host_window',
      requiredScope: scope,
      requestedModality: 'ax_only'
    })) as { grantId: string }
    const params = {
      windowSlot: 0,
      windowId: '42',
      leaseId: grant.grantId,
      expiresAtMs: Date.now() + 30_000,
      mode: 'ax'
    }
    const action = {
      ...params,
      epoch: 1,
      seq: 1,
      argsDigest: 'digest',
      observationId: 'obs_1',
      steps: [{ op: 'ax_set_value', value: 'private-draft' }]
    }
    const dispose = async () => {
      service.dispose()
      await rm(home, { recursive: true, force: true })
    }
    return { service, stopped, helper, params, action, dispose, home }
  }

  test('keeps one grant ID through confirmation and invalidates all new input on stop', async () => {
    const { service, stopped, helper, params, action, dispose } = await setup()
    try {
      await service.handleDaemonRequest('computer/observe', params)
      expect(service.state().activeLease?.leaseId).toBe(params.leaseId)
      const { dialog } = await import('electron')
      vi.mocked(dialog.showMessageBox).mockResolvedValueOnce({
        response: 1,
        checkboxChecked: false
      })
      await expect(
        service.handleDaemonRequest('computer/confirm', { ...action, layoutEpoch: 7 })
      ).resolves.toEqual({ decision: 'approved', confirmed_layout_epoch: 7 })
      expect(helper.mock.calls.map(([op]) => op)).toEqual(['list_windows', 'observe'])
      await expect(
        service.handleDaemonRequest('computer/apply', { ...action, layoutEpoch: 8 })
      ).rejects.toThrow(/confirmed observation/)
      await expect(
        service.handleDaemonRequest('computer/apply', {
          ...action,
          layoutEpoch: 7,
          argsDigest: 'changed'
        })
      ).rejects.toThrow(/confirmed observation/)
      await service.handleDaemonRequest('computer/stop', { leaseId: 'old-lease' })
      expect(service.state().activeLease?.leaseId).toBe(params.leaseId)
      await service.emergencyStop('user_emergency_stop')
      expect(stopped).toHaveBeenCalledWith(params.leaseId, 'user_emergency_stop')
      await expect(service.handleDaemonRequest('computer/apply', action)).rejects.toThrow(/lease/)
      await expect(service.handleDaemonRequest('computer/observe', params)).rejects.toThrow(/lease/)
      expect(helper.mock.calls.some(([op]) => op === 'apply')).toBe(false)
    } finally {
      await dispose()
    }
  })

  test('does not restore a minimized chat to host a fallback dialog', async () => {
    const { app, dialog } = await import('electron')
    const calls: string[] = []
    const parent = {
      isMinimized: () => true,
      restore: () => calls.push('restore'),
      show: () => calls.push('show')
    }
    const home = await mkdtemp(join(tmpdir(), 'anda-computer-front-'))
    const service = new ComputerService(
      home,
      () => parent as never,
      () => {},
      () => {}
    )
    vi.spyOn(
      service as unknown as { callHelper: () => Promise<unknown> },
      'callHelper'
    ).mockResolvedValue([win])
    vi.mocked(app.focus).mockClear()
    vi.mocked(dialog.showMessageBox).mockImplementationOnce((async (window: unknown) => {
      calls.push(window === parent ? 'dialog' : 'detached dialog')
      return { response: 1, checkboxChecked: false }
    }) as never)
    try {
      await service.handleDaemonRequest('computer/request_lease', { target: 'host_window' })
      expect(calls).toEqual(['detached dialog'])
      expect(app.focus).not.toHaveBeenCalled()
    } finally {
      service.dispose()
      await rm(home, { recursive: true, force: true })
    }
  })

  test.each([
    ['win32', { x: 600, y: 200, width: 800, height: 400 }],
    ['darwin', { x: 900, y: 300, width: 1200, height: 600 }]
  ] as const)('draws the HUD around the window on %s', async (platform, expected) => {
    const { service, helper, params, dispose } = await setup()
    const show = vi.fn()
    Object.assign(service, { hud: { show, hide: vi.fn(), windowId: () => undefined } })
    helper.mockResolvedValueOnce({
      transform: { windowOriginX: 900, windowOriginY: 300, windowWidth: 1200, windowHeight: 600 }
    } as never)
    const original = process.platform
    Object.defineProperty(process, 'platform', { value: platform })
    try {
      await service.handleDaemonRequest('computer/observe', params)
      expect(show.mock.calls[0][0]).toEqual(expected)
    } finally {
      Object.defineProperty(process, 'platform', { value: original })
      await dispose()
    }
  })

  test('checks slot, window, scope and modality before accessing the native helper', async () => {
    const { service, helper, params, action, dispose } = await setup('observe_only')
    try {
      await service.handleDaemonRequest('computer/observe', params)
      for (const invalid of [
        { windowSlot: 2 },
        { windowId: '43' },
        { leaseId: 'other' },
        { mode: 'hybrid' },
        { mode: 'ocr' }
      ]) {
        await expect(
          service.handleDaemonRequest('computer/observe', { ...params, ...invalid })
        ).rejects.toThrow()
      }
      await expect(service.handleDaemonRequest('computer/apply', action)).rejects.toThrow(
        /not granted/
      )
      expect(helper.mock.calls.map(([op]) => op)).toEqual(['list_windows', 'observe'])
      await service.onDaemonDisconnected()
      expect(service.state().activeLease).toBeNull()
    } finally {
      await dispose()
    }
  })

  test('stopping the previous task leaves a new submission grant intact', async () => {
    const { service, params, dispose } = await setup()
    try {
      await service.handleDaemonRequest('computer/observe', params)
      await service.handleUiRequest({
        action: 'prepare_grant',
        target: 'host_window',
        windows: [win],
        scope: 'observe_only',
        modality: 'ax_only'
      })
      const next = service.consumeStagedGrant()!
      await service.handleDaemonRequest('computer/stop', {
        leaseId: params.leaseId,
        reason: 'session_cancelled'
      })
      await service.handleDaemonRequest('computer/observe', { ...params, leaseId: next.grantId })
      expect(service.state().activeLease?.leaseId).toBe(next.grantId)
    } finally {
      await dispose()
    }
  })

  test('dispatches concurrent duplicates at most once and never retries an unreadable receipt', async () => {
    const { service, helper, params, action, dispose, home } = await setup()
    try {
      await service.handleDaemonRequest('computer/observe', params)
      await Promise.allSettled(
        [1, 2].map(() => service.handleDaemonRequest('computer/apply', action))
      )
      expect(helper.mock.calls.filter(([op]) => op === 'apply')).toHaveLength(1)
      const path = join(home, 'computer-receipts', params.leaseId + '-1-1.json')
      const { readFile } = await import('node:fs/promises')
      expect(await readFile(path, 'utf8')).not.toContain('private-draft')
      await writeFile(path, '{')
      await expect(service.handleDaemonRequest('computer/apply', action)).rejects.toThrow()
      expect(helper.mock.calls.filter(([op]) => op === 'apply')).toHaveLength(1)
    } finally {
      await dispose()
    }
  })
})

describe('Dynamic Pill bar, Auto-Stash, inline confirmation, and Smart Auto-Dodge', () => {
  interface FakePillWindow {
    bounds: { x: number; y: number; width: number; height: number }
    visible: boolean
    destroyed: boolean
    states: Array<Record<string, unknown>>
    webContents: {
      id: number
      send: (channel: string, payload: Record<string, unknown>) => void
      setWindowOpenHandler: ReturnType<typeof vi.fn>
      on: ReturnType<typeof vi.fn>
      once: (event: string, cb: () => void) => void
    }
    setBounds: (rect: { x: number; y: number; width: number; height: number }) => void
    setAlwaysOnTop: ReturnType<typeof vi.fn>
    setIgnoreMouseEvents: ReturnType<typeof vi.fn>
    setVisibleOnAllWorkspaces: ReturnType<typeof vi.fn>
    showInactive: () => void
    hide: () => void
    destroy: () => void
    isDestroyed: () => boolean
    isVisible: () => boolean
    loadURL: ReturnType<typeof vi.fn>
    getMediaSourceId: () => string
    on: ReturnType<typeof vi.fn>
  }

  function mockRealPillWindow(): { created: FakePillWindow[] } {
    const created: FakePillWindow[] = []
    return { created }
  }

  async function installPillWindowFactory(created: FakePillWindow[]) {
    const { BrowserWindow } = await import('electron')
    vi.mocked(BrowserWindow).mockImplementation(function (
      this: unknown,
      opts?: Record<string, unknown>
    ) {
      const states: Array<Record<string, unknown>> = []
      const fake: FakePillWindow = {
        bounds: {
          x: Number(opts?.x ?? 0),
          y: Number(opts?.y ?? 0),
          width: Number(opts?.width ?? 384),
          height: Number(opts?.height ?? 80)
        },
        visible: false,
        destroyed: false,
        states,
        webContents: {
          id: 900 + created.length,
          send: (_channel, payload) => {
            states.push(payload)
          },
          setWindowOpenHandler: vi.fn(),
          on: vi.fn(),
          once: (event, cb) => {
            if (event === 'did-finish-load') cb()
          }
        },
        setBounds: (rect) => {
          fake.bounds = { ...rect }
        },
        setAlwaysOnTop: vi.fn(),
        setIgnoreMouseEvents: vi.fn(),
        setVisibleOnAllWorkspaces: vi.fn(),
        showInactive: () => {
          fake.visible = true
        },
        hide: () => {
          fake.visible = false
        },
        destroy: () => {
          fake.destroyed = true
          fake.visible = false
        },
        isDestroyed: () => fake.destroyed,
        isVisible: () => fake.visible,
        loadURL: vi.fn(async () => {}),
        getMediaSourceId: () => 'window:777:0',
        on: vi.fn()
      }
      created.push(fake)
      return fake as never
    } as never)
  }

  function fakeDesktopWindow(visible: boolean) {
    const win = {
      visible,
      isDestroyed: () => false,
      isVisible: () => win.visible,
      isMinimized: () => false,
      isFullScreen: () => false,
      hide: vi.fn(() => {
        win.visible = false
      }),
      show: vi.fn(() => {
        win.visible = true
      }),
      showInactive: vi.fn(() => {
        win.visible = true
      }),
      focus: vi.fn()
    }
    return win
  }

  /** Anda with a main window and one panel window, asked to operate a full-screen app. */
  async function pillFixture({
    mainVisible = true,
    language = 'en',
    host = {}
  }: { mainVisible?: boolean; language?: string; host?: Partial<ComputerPillHost> } = {}) {
    const { BrowserWindow } = await import('electron')
    const { created } = mockRealPillWindow()
    await installPillWindowFactory(created)
    const home = await mkdtemp(join(tmpdir(), 'anda-computer-pill-'))
    const main = fakeDesktopWindow(mainVisible)
    const panel = fakeDesktopWindow(true)
    const service: ComputerService = new ComputerService(
      home,
      () => main as never,
      () => {},
      () => {},
      {
        language: () => language,
        panelWindows: () => [panel as never],
        showMainWindow: () => {
          main.show()
          service.onMainWindowRevealed()
        },
        ...host
      }
    )
    const helper = vi
      .spyOn(service as unknown as { callHelper: (op: string) => Promise<unknown> }, 'callHelper')
      .mockImplementation(async (op: string) => {
        if (op === 'list_windows')
          return [{ windowId: '7', appId: 'app.notes', appName: 'Notes', title: 'Note', pid: 70 }]
        if (op === 'observe') {
          // The Windows helper reports physical pixels; the mocked screenToDipRect divides by 1.5.
          const scale = process.platform === 'win32' ? 1.5 : 1
          return {
            transform: {
              windowOriginX: 0,
              windowOriginY: 0,
              windowWidth: 1440 * scale,
              windowHeight: 900 * scale
            }
          }
        }
        return { state: 'verified', executedSteps: 1 }
      })
    const view = () => created[0]!.states.at(-1)!
    const request = async (params: Record<string, unknown> = {}) => {
      const reply = service.handleDaemonRequest('computer/request_lease', {
        target: 'host_window',
        requiredScope: 'interactive_input',
        requestedModality: 'ax_only',
        goal: 'Write a note',
        ...params
      }) as Promise<ComputerGrantSubmit>
      reply.catch(() => {})
      await vi.waitFor(() => expect(view().mode).toBe('lease_prompt'))
      return { reply }
    }
    let seq = 0
    return {
      service,
      helper,
      created,
      main,
      panel,
      view,
      pillWindow: () => created[0]!,
      request,
      approve: async () => {
        const { reply } = await request()
        service.handlePillAction({
          action: 'resolve_prompt',
          promptId: String(view().promptId),
          response: 1
        })
        return (await reply).grantId
      },
      observe: (leaseId: string) =>
        service.handleDaemonRequest('computer/observe', {
          leaseId,
          windowSlot: 0,
          windowId: '7',
          expiresAtMs: Date.now() + 60_000,
          mode: 'ax'
        }),
      apply: (leaseId: string, steps: Array<Record<string, unknown>>) =>
        service.handleDaemonRequest('computer/apply', {
          leaseId,
          epoch: 1,
          seq: ++seq,
          argsDigest: `d${seq}`,
          windowSlot: 0,
          windowId: '7',
          allowForeground: true,
          steps
        }),
      dispose: async () => {
        service.dispose()
        vi.mocked(BrowserWindow).mockReset()
        await rm(home, { recursive: true, force: true })
      }
    }
  }

  test('leaves windows untouched until the first observation activates the lease', async () => {
    const anda = await pillFixture()
    try {
      const leaseId = await anda.approve()
      expect(anda.view()).toMatchObject({ mode: 'executing', subtitle: 'Connecting to Notes' })
      expect(anda.main.hide).not.toHaveBeenCalled()
      expect(anda.panel.hide).not.toHaveBeenCalled()

      await anda.service.handleDaemonRequest('computer/stop', {
        leaseId,
        reason: 'session_cancelled'
      })
      expect(anda.pillWindow().visible).toBe(false)
      expect([anda.main.visible, anda.panel.visible]).toEqual([true, true])
    } finally {
      await anda.dispose()
    }
  })

  test('does not hide the chat if the emergency shortcut is taken', async () => {
    const { globalShortcut } = await import('electron')
    const anda = await pillFixture()
    try {
      const leaseId = await anda.approve()
      vi.mocked(globalShortcut.register).mockReturnValueOnce(false)
      await expect(anda.observe(leaseId)).rejects.toThrow('Emergency shortcut unavailable')
      expect(anda.main.visible).toBe(true)
      await anda.service.handleDaemonRequest('computer/stop', { leaseId, reason: 'user_completed' })
      expect(anda.pillWindow().visible).toBe(false)
      expect([anda.main.visible, anda.panel.visible]).toEqual([true, true])
    } finally {
      await anda.dispose()
    }
  })

  test('declines a window request by itself once the daemon stops waiting for it', async () => {
    const anda = await pillFixture()
    try {
      const { reply } = await anda.request({ expiresAtMs: Date.now() + 100 })
      expect(anda.main.hide).not.toHaveBeenCalled()
      await expect(reply).rejects.toThrow('declined')
      expect(anda.pillWindow().visible).toBe(false)
      expect([anda.main.visible, anda.panel.visible]).toEqual([true, true])
    } finally {
      await anda.dispose()
    }
  })

  test('one submission cannot re-prompt on denial or replace a pending picker', async () => {
    const anda = await pillFixture()
    const params = { target: 'host_window', requestId: 'turn-1', goal: '1 + 1' }
    try {
      const { reply } = await anda.request(params)
      const promptId = String(anda.view().promptId)
      await expect(
        anda.service.handleDaemonRequest('computer/request_lease', params)
      ).rejects.toThrow('already active')
      expect(anda.view().promptId).toBe(promptId)
      anda.service.handlePillAction({ action: 'resolve_prompt', promptId, response: 0 })
      await expect(reply).rejects.toThrow('declined')
      await expect(
        anda.service.handleDaemonRequest('computer/request_lease', {
          ...params,
          goal: 'Try again'
        })
      ).rejects.toThrow('already requested')
      expect(anda.pillWindow().visible).toBe(false)
      expect(anda.main.hide).not.toHaveBeenCalled()
    } finally {
      await anda.dispose()
    }
  })

  const candidates = Array.from({ length: 6 }, (_, i) => ({
    windowId: String(i + 1),
    appId: 'app.notes',
    appName: 'Notes',
    title: `Doc ${i + 1}`,
    pid: 70,
    processStartMs: 123
  }))

  test('selects up to three windows in order, keeping each highlight and confirmation on its target', async () => {
    const anda = await pillFixture()
    const { service, helper } = anda
    const show = vi.fn()
    Object.assign(service, { hud: { show, hide: vi.fn(), windowId: () => undefined } })
    try {
      helper.mockResolvedValueOnce(candidates)
      const { reply } = await anda.request()
      expect(anda.view().leaseOptions).toHaveLength(6)
      service.handlePillAction({
        action: 'resolve_prompt',
        promptId: String(anda.view().promptId),
        response: [6, 2, 4]
      })
      const grant = await reply
      expect(grant.windows.map((w) => w.windowId)).toEqual(['6', '2', '4'])
      const targets = grant.windows.map(({ windowId }, windowSlot) => ({
        leaseId: grant.grantId,
        windowId,
        windowSlot,
        mode: 'ax',
        expiresAtMs: Date.now() + 30_000
      }))
      await expect(
        service.handleDaemonRequest('computer/observe', {
          ...targets[0],
          windowId: '2'
        })
      ).rejects.toThrow('grant')
      expect(anda.main.hide).not.toHaveBeenCalled()
      for (const slot of [1, 2, 0]) {
        helper.mockResolvedValueOnce({
          transform: {
            windowOriginX: slot * 300,
            windowOriginY: 10,
            windowWidth: 240,
            windowHeight: 360
          }
        })
        await service.handleDaemonRequest('computer/observe', targets[slot])
        expect(service.state().activeLease).toMatchObject({
          windowSlot: slot,
          windowCount: 3,
          windowTitle: grant.windows[slot].title
        })
      }
      const action = {
        ...targets[1],
        epoch: 1,
        seq: 1,
        argsDigest: 'one',
        observationId: 'obs_2',
        layoutEpoch: 1,
        steps: [{ op: 'ax_press', intent: 'Press' }]
      }
      const confirmation = service.handleDaemonRequest('computer/confirm', action)
      expect(anda.view().subtitle).toContain('2/3 · Notes · Doc 2')
      service.handlePillAction({
        action: 'resolve_prompt',
        promptId: String(anda.view().promptId),
        response: 1
      })
      expect(await confirmation).toMatchObject({ decision: 'approved' })
      const other = { ...action, ...targets[2] }
      await expect(service.handleDaemonRequest('computer/apply', other)).rejects.toThrow(
        'confirmed'
      )
      await service.handleDaemonRequest('computer/apply', action)
      expect(show.mock.calls.at(-1)?.[0].x).toBe(process.platform === 'win32' ? 200 : 300)
      expect(service.state().activeLease?.windowSlot).toBe(1)
      expect(await service.handleDaemonRequest('computer/apply', other)).toMatchObject({
        rejectCode: 'sequence_mismatch'
      })
      expect(helper.mock.calls.filter(([op]) => op === 'apply')).toHaveLength(1)
      await service.handleDaemonRequest('computer/stop', {
        leaseId: grant.grantId,
        reason: 'user_handoff'
      })
      expect(anda.view().subtitle).toContain('2/3 · Notes · Doc 2')
      expect(anda.main.hide).toHaveBeenCalledTimes(1)
    } finally {
      await anda.dispose()
    }
  })

  test('rejects invalid multi-window choices without granting any window', async () => {
    const anda = await pillFixture()
    try {
      for (const response of [[], [1, 1], [0, 2], [1, 7], [1, 2, 3, 4], [1.5]]) {
        anda.helper.mockResolvedValueOnce(candidates)
        const { reply } = await anda.request()
        anda.service.handlePillAction({
          action: 'resolve_prompt',
          promptId: String(anda.view().promptId),
          response
        })
        await expect(reply).rejects.toThrow('Invalid window choice')
      }
      expect(anda.main.hide).not.toHaveBeenCalled()
    } finally {
      await anda.dispose()
    }
  })

  test('native dialog adds another window only by explicit choice', async () => {
    const { dialog } = await import('electron')
    const anda = await pillFixture({ host: { shouldCollapseToPill: () => false } })
    try {
      anda.helper.mockResolvedValueOnce(candidates)
      vi.mocked(dialog.showMessageBox)
        .mockClear()
        .mockResolvedValueOnce({ response: 5, checkboxChecked: false })
        .mockResolvedValueOnce({ response: 2, checkboxChecked: true })
        .mockResolvedValueOnce({ response: 1, checkboxChecked: false })
      const result = (await anda.service.handleDaemonRequest('computer/request_lease', {
        target: 'host_window',
        requestedModality: 'ax_only'
      })) as ComputerGrantSubmit
      expect(result.windows.map((w) => w.windowId)).toEqual(['6', '1'])
      expect(dialog.showMessageBox).toHaveBeenCalledTimes(3)
      expect(anda.main.hide).not.toHaveBeenCalled()
    } finally {
      await anda.dispose()
    }
  })

  test('does not start window selection when Desktop was launched on a locked screen', async () => {
    const { powerMonitor } = await import('electron')
    const anda = await pillFixture()
    try {
      vi.mocked(powerMonitor.getSystemIdleState).mockReturnValueOnce('locked')
      await expect(
        anda.service.handleDaemonRequest('computer/request_lease', {
          target: 'host_window'
        })
      ).rejects.toThrow('Screen locked')
      expect(anda.created).toHaveLength(0)
      expect(anda.main.hide).not.toHaveBeenCalled()
    } finally {
      await anda.dispose()
    }
  })

  test('checks macOS grants without prompting and limits a pending screen grant to AX', async () => {
    const { systemPreferences } = await import('electron')
    const platform = process.platform
    const anda = await pillFixture({ language: 'zh-Hans' })
    const { helper } = anda
    const report = {
      accessibilityGranted: true,
      screenRecordingGranted: false,
      capabilities: { protocolVersion: 1, platform: 'macos' }
    }
    const publish = vi.fn()
    vi.spyOn(
      anda.service as unknown as {
        resolveHelperPath: () => Promise<string>
      },
      'resolveHelperPath'
    ).mockResolvedValue('/mock/helper')
    Object.defineProperty(process, 'platform', { value: 'darwin' })
    vi.mocked(systemPreferences.getMediaAccessStatus).mockClear().mockReturnValue('granted')
    try {
      helper.mockResolvedValueOnce([])
      await anda.service.refreshDisplayNotches()
      expect(helper.mock.calls.map(([method]) => method)).toEqual(['displays'])
      expect(systemPreferences.getMediaAccessStatus).not.toHaveBeenCalled()

      anda.service.setCapabilitiesListener(publish)
      anda.service.setDaemonEnabled(true)
      helper.mockResolvedValueOnce(report)
      const [first, concurrent] = await Promise.all([anda.service.doctor(), anda.service.doctor()])
      expect(first).toEqual(concurrent)
      expect(first).toMatchObject({
        desktopScreenRecordingGranted: true,
        screenRecordingGranted: false
      })
      expect(publish).toHaveBeenCalledTimes(1)
      expect(publish).toHaveBeenCalledWith(
        expect.objectContaining({ screenRecordingGranted: false })
      )
      await anda.service.handleUiRequest({
        action: 'open_privacy_settings',
        kind: 'screen_recording'
      })
      expect(helper.mock.calls.map(([method]) => method)).toEqual(['displays', 'doctor'])
      helper.mockResolvedValueOnce(report)
      const { reply } = await anda.request({
        requestedModality: 'ax_ocr_and_vision',
        groundingModel: 'vision-model'
      })
      expect(anda.view().detail).toContain('仅辅助功能')
      expect(anda.view().detail).not.toContain('vision-model')
      anda.service.handlePillAction({
        action: 'resolve_prompt',
        promptId: String(anda.view().promptId),
        response: 1
      })
      const grant = await reply
      expect(grant).toMatchObject({ modality: 'ax_only' })
      await anda.observe(grant.grantId)
      await expect(
        anda.service.handleDaemonRequest('computer/observe', {
          leaseId: grant.grantId,
          windowSlot: 0,
          windowId: '7',
          mode: 'hybrid'
        })
      ).rejects.toThrow('Observation not granted')
      expect(helper.mock.calls.filter(([method]) => method === 'observe')).toHaveLength(1)
      helper.mockResolvedValueOnce({ ...report, screenRecordingGranted: true })
      expect((await anda.service.doctor()).screenRecordingGranted).toBe(true)
      expect(helper.mock.calls.some(([method]) => method === 'request_permission')).toBe(false)
    } finally {
      vi.mocked(systemPreferences.getMediaAccessStatus).mockReset()
      Object.defineProperty(process, 'platform', { value: platform })
      await anda.dispose()
    }
  })

  test('a completed task cannot dismiss the next prompt or reuse its grant', async () => {
    const anda = await pillFixture()
    try {
      const { reply } = await anda.request({ requestId: 'first' })
      anda.service.handlePillAction({
        action: 'resolve_prompt',
        promptId: String(anda.view().promptId),
        response: 1
      })
      const { grantId } = await reply
      await anda.observe(grantId)
      await anda.service.handleDaemonRequest('computer/stop', { leaseId: grantId })
      await expect(
        anda.service.handleDaemonRequest('computer/request_lease', {
          target: 'host_window',
          requestId: 'first',
          goal: 'Write a note'
        })
      ).rejects.toThrow('already requested')
      const next = await anda.request({ requestId: 'second' })
      await new Promise((resolve) => setTimeout(resolve, 950))
      expect(anda.view().mode).toBe('lease_prompt')
      expect(anda.pillWindow().visible).toBe(true)
      expect(anda.main.visible).toBe(false)
      anda.service.handlePillAction({
        action: 'resolve_prompt',
        promptId: String(anda.view().promptId),
        response: 1
      })
      expect((await next.reply).grantId).not.toBe(grantId)
    } finally {
      await anda.dispose()
    }
  })

  test('a background keypad sequence stays in one window without activating chat or a dialog', async () => {
    const { app, dialog } = await import('electron')
    const anda = await pillFixture()
    vi.mocked(app.focus).mockClear()
    vi.mocked(dialog.showMessageBox).mockClear()
    const { helper } = anda
    helper.mockResolvedValueOnce([
      {
        windowId: '7',
        appName: 'Calculator',
        appId: 'com.apple.calculator',
        pid: 42,
        title: 'Calculator',
        processStartMs: 1
      }
    ])
    try {
      const { reply } = await anda.request({
        goal: 'Calculate 1 + 1',
        requestId: 'calculate',
        requiredScope: 'background_edit'
      })
      anda.service.handlePillAction({
        action: 'resolve_prompt',
        promptId: String(anda.view().promptId),
        response: 1
      })
      const { grantId } = await reply
      await anda.observe(grantId)
      for (const [i, key] of ['1', '+', '1', '='].entries()) {
        await anda.service.handleDaemonRequest('computer/apply', {
          leaseId: grantId,
          epoch: 1,
          seq: i + 1,
          argsDigest: `key-${i}`,
          windowSlot: 0,
          windowId: '7',
          allowForeground: false,
          observeAfter: 'ax_diff',
          steps: [{ op: 'ax_press', targetRef: key, intent: `Press ${key}` }]
        })
        expect(anda.view().mode).toBe('executing')
        expect(anda.main.visible).toBe(false)
      }
      expect(helper.mock.calls.map(([op]) => op)).toEqual([
        'list_windows',
        'observe',
        'apply',
        'apply',
        'apply',
        'apply'
      ])
      expect(anda.pillWindow().states.filter((s) => s.mode === 'lease_prompt')).toHaveLength(1)
      expect(app.focus).not.toHaveBeenCalled()
      expect(dialog.showMessageBox).not.toHaveBeenCalled()
      expect(anda.main.showInactive).not.toHaveBeenCalled()
    } finally {
      await anda.dispose()
    }
  })

  test('stays where the user dragged it and clears every pointer target of a batch', async () => {
    const anda = await pillFixture()
    try {
      const leaseId = await anda.approve()
      await anda.observe(leaseId)
      const pill = anda.service.pillController()
      const topCenter = pill.bounds()!

      // Only the second click lands under the bar.
      await anda.apply(leaseId, [
        { op: 'click', x: 100, y: 500 },
        { op: 'click', x: 500, y: 40 }
      ])
      const dodged = pill.bounds()!
      expect(dodged.y).toBe(topCenter.y)
      expect(dodged.x).toBeGreaterThan(720 + 20)

      anda.service.handlePillAction({ action: 'move_by', dx: -500, dy: 400 })
      const dragged = pill.bounds()!
      expect(dragged).toEqual({ ...dodged, x: dodged.x - 500, y: dodged.y + 400 })
      await anda.apply(leaseId, [{ op: 'click', x: 10, y: 990 }])
      expect(pill.bounds()).toEqual(dragged)

      // A scroll without coordinates happens in the middle of the window, under the dragged bar.
      await anda.apply(leaseId, [{ op: 'scroll', scrollDy: -100 }])
      expect(pill.bounds()).toEqual(dodged)
    } finally {
      await anda.dispose()
    }
  })

  test('leaves the result visible after completion until the user reopens Anda', async () => {
    const anda = await pillFixture()
    try {
      const leaseId = await anda.approve()
      await anda.observe(leaseId)
      vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] })
      await anda.service.handleDaemonRequest('computer/stop', { leaseId, reason: 'user_completed' })
      expect(anda.view()).toMatchObject({
        mode: 'completed',
        title: 'Task ended',
        accent: 'background'
      })
      vi.advanceTimersByTime(900)
      expect([anda.main.visible, anda.panel.visible]).toEqual([false, false])
      await anda.service.onDaemonDisconnected()
      expect(anda.main.showInactive).not.toHaveBeenCalled()
      expect(anda.main.show).not.toHaveBeenCalled()
      expect(anda.main.focus).not.toHaveBeenCalled()
      anda.main.show()
      anda.service.onMainWindowRevealed()
      expect(anda.panel.visible).toBe(true)
    } finally {
      vi.useRealTimers()
      await anda.dispose()
    }
  })

  test('opens Anda from the pill even when its window was hidden before the task', async () => {
    const anda = await pillFixture({ mainVisible: false })
    try {
      await anda.approve()
      anda.service.handlePillAction({ action: 'expand_main' })
      expect(anda.main.show).toHaveBeenCalledTimes(1)
      expect(anda.panel.visible).toBe(true)
    } finally {
      await anda.dispose()
    }
  })

  test('brings panel windows back when the user opens Anda from the Dock after a handoff', async () => {
    const anda = await pillFixture()
    try {
      const leaseId = await anda.approve()
      await anda.observe(leaseId)
      await anda.service.handleDaemonRequest('computer/stop', { leaseId, reason: 'user_handoff' })
      expect(anda.view()).toMatchObject({ mode: 'handoff', accent: 'warning' })
      expect([anda.main.visible, anda.panel.visible]).toEqual([false, false])

      anda.main.show()
      anda.service.onMainWindowRevealed()
      expect(anda.pillWindow().visible).toBe(false)
      expect(anda.panel.visible).toBe(true)
    } finally {
      await anda.dispose()
    }
  })

  test('keeps both the pill and HUD overlay windows closable and the app in the Dock', async () => {
    const { BrowserWindow } = await import('electron')
    const anda = await pillFixture()
    const hud = new ComputerHud()
    try {
      await anda.approve()
      const pillOptions = vi.mocked(BrowserWindow).mock.calls.at(-1)![0]!
      expect(pillOptions.closable).not.toBe(false)
      expect(anda.pillWindow().setVisibleOnAllWorkspaces).toHaveBeenCalledWith(true, {
        visibleOnFullScreen: true,
        skipTransformProcessType: true
      })

      hud.show(
        { x: 100, y: 100, width: 640, height: 480 },
        'Notes',
        'Observing...',
        'Cmd+Shift+Esc',
        {
          minimal: true
        }
      )
      const hudOptions = vi.mocked(BrowserWindow).mock.calls.at(-1)![0]!
      expect(hudOptions.closable).not.toBe(false)
      const overlay = anda.created.at(-1)!
      const resize = vi.spyOn(overlay, 'setBounds')
      hud.show({ x: 100, y: 100, width: 640, height: 480 }, 'Notes', 'Next step', 'Cmd+Shift+Esc', {
        minimal: true
      })
      expect(overlay.loadURL).toHaveBeenCalledTimes(1)
      expect(resize).not.toHaveBeenCalled()
    } finally {
      hud.hide()
      await anda.dispose()
    }
  })

  test('resizes active prompt cards to rendered height, clamps bounds, and re-anchors bottom dock', async () => {
    const anda = await pillFixture()
    try {
      const { reply } = await anda.request()
      const pill = anda.service.pillController()
      const promptId = String(anda.view().promptId)
      const initial = pill.bounds()!
      expect(initial.height).toBe(284)

      // Shrinks to fit rendered content height so Windows has no transparent click-blocking tail.
      anda.service.handlePillAction({ action: 'resize', promptId, height: 192.4 })
      expect(pill.bounds()!.height).toBe(193)

      // Ignores stale prompt ids.
      anda.service.handlePillAction({ action: 'resize', promptId: 'stale-id', height: 120 })
      expect(pill.bounds()!.height).toBe(193)

      // Clamps oversize height back to the card's max height (preserving internal detail scroll).
      anda.service.handlePillAction({ action: 'resize', promptId, height: 900 })
      expect(pill.bounds()!.height).toBe(initial.height)

      // Clamps undersize height to compact bar height and keeps bottom-center anchored.
      anda.service.handlePillAction({ action: 'dock', position: 'bottom-center' })
      const bottomTall = pill.bounds()!
      anda.service.handlePillAction({ action: 'resize', promptId, height: 180 })
      const bottomShort = pill.bounds()!
      expect(bottomShort.height).toBe(180)
      expect(bottomShort.y + bottomShort.height).toBe(bottomTall.y + bottomTall.height)

      anda.service.handlePillAction({ action: 'resolve_prompt', promptId, response: 0 })
      await expect(reply).rejects.toThrow('declined')
    } finally {
      await anda.dispose()
    }
  })

  test('localizes pill copy across all 6 desktop languages and sets RTL for Arabic', async () => {
    expect(computerPillLocale('zh-CN')).toBe('zh')
    expect(computerPillLocale('fr-FR')).toBe('fr')
    expect(computerPillLocale('es-419')).toBe('es')
    expect(computerPillLocale('ru')).toBe('ru')
    expect(computerPillLocale('ar-SA')).toBe('ar')
    expect(computerPillLocale('ja')).toBe('en')

    for (const locale of ['en', 'zh', 'fr', 'es', 'ru', 'ar'] as const) {
      const copy = computerPillCopy(locale)
      expect(copy.locale).toBe(locale)
      expect(copy.dir).toBe(locale === 'ar' ? 'rtl' : 'ltr')
      expect(copy.stop.length).toBeGreaterThan(0)
      expect(copy.openAnda.length).toBeGreaterThan(0)
      expect(copy.thinking.length).toBeGreaterThan(0)
      expect(copy.working.length).toBeGreaterThan(0)
      expect(copy.sessionsCount(3)).toContain('3')
      expect(copy.snapToNotch.length).toBeGreaterThan(0)
      expect(copy.detachToPill.length).toBeGreaterThan(0)
      expect(copy.approve.length).toBeGreaterThan(0)
      expect(copy.alwaysAllow.length).toBeGreaterThan(0)
      expect(copy.pendingCount(2)).toContain('2')
      expect(copy.answerInChat.length).toBeGreaterThan(0)
      expect(copy.voiceStart.length).toBeGreaterThan(0)
      expect(copy.voiceStop.length).toBeGreaterThan(0)
      expect(copy.voiceCancel.length).toBeGreaterThan(0)
      expect(copy.voiceListening.length).toBeGreaterThan(0)
      expect(copy.voiceProcessing.length).toBeGreaterThan(0)
      expect(copy.voiceSpeaking.length).toBeGreaterThan(0)
      expect(copy.voiceHandsFree.length).toBeGreaterThan(0)
      expect(copy.voiceConfigure.length).toBeGreaterThan(0)
      expect(copy.voiceUnavailable.length).toBeGreaterThan(0)
      expect(copy.connectingTo('Notes')).toContain('Notes')
      expect(copy.handoffSubtitle('Notes')).toContain('Notes')
    }

    const fr = await pillFixture({ language: 'fr' })
    try {
      const leaseId = await fr.approve()
      expect(fr.view()).toMatchObject({
        language: 'fr',
        title: 'En cours',
        subtitle: 'Connexion à Notes'
      })
      await fr.observe(leaseId)
      expect(fr.view()).toMatchObject({
        title: 'En cours',
        subtitle: 'Observation de Notes'
      })
      await fr.service.handleDaemonRequest('computer/stop', { leaseId, reason: 'user_handoff' })
      expect(fr.view()).toMatchObject({
        mode: 'handoff',
        title: 'À vous de jouer',
        subtitle: 'Continuer dans Notes'
      })
    } finally {
      await fr.dispose()
    }
  })

  test('magnetically snaps between top Dynamic Island notch mode and detached floating pill', async () => {
    const { BrowserWindow, screen } = await import('electron')
    const { created } = mockRealPillWindow()
    await installPillWindowFactory(created)
    const prevPrimary = screen.getPrimaryDisplay
    screen.getPrimaryDisplay = vi.fn(
      () =>
        ({
          bounds: { x: 0, y: 0, width: 1728, height: 1117 },
          workArea: { x: 0, y: 33, width: 1728, height: 1084 }
        }) as never
    )
    const home = await mkdtemp(join(tmpdir(), 'anda-island-morph-'))
    const presentations: string[] = []
    const main = fakeDesktopWindow(true)
    const service = new ComputerService(
      home,
      () => main as never,
      () => {},
      () => {},
      {
        showLiveIsland: () => true,
        islandMode: () => 'notch',
        onPresentationChange: (p) => presentations.push(p)
      }
    )
    const pill = service.pillController()
    pill.setDisplayNotches([
      {
        index: 0,
        originX: 0,
        originY: 0,
        width: 1728,
        height: 1117,
        backingScale: 2,
        notchTop: 33,
        notchWidth: 196
      }
    ])

    const sampleSession = {
      sessionId: 'sess-1',
      source: 'desktop:chat-1',
      conversationId: 10,
      title: 'Render a voice waveform',
      phase: 'working' as const,
      detail: 'shell',
      model: 'chatgpt:acct:gpt-5.2',
      startedAtMs: Date.now() - 65_000,
      activeAtMs: Date.now(),
      contextTokens: 84_000,
      contextWindow: 100_000,
      totalTokens: 18_400,
      hasGoal: false,
      backgroundTaskCount: 0
    }

    try {
      service.updateLiveSessions([sampleSession])
      const pillWin = created[0]!
      const notchBounds = pill.bounds()!
      expect(notchBounds.y).toBe(0)
      expect(pillWin.states.at(-1)).toMatchObject({
        mode: 'sessions',
        presentation: 'notch'
      })
      if (process.platform === 'darwin') {
        expect(pillWin.states.at(-1)?.notchWidth).toBe(196)
        expect(pillWin.states.at(-1)?.notchHeight).toBe(48)
        expect(notchBounds.height).toBe(50)
      }

      // Small downward pull stays magnetically tethered to top edge.
      service.handlePillAction({ action: 'drag_start' })
      service.handlePillAction({ action: 'move_by', dx: 4, dy: 14 })
      expect(pill.currentPresentation()).toBe('notch')
      expect(pill.bounds()!.y).toBe(0)

      // Pulling past the detach threshold pops it out into a free-floating pill.
      service.handlePillAction({ action: 'move_by', dx: 0, dy: 20 })
      expect(pill.currentPresentation()).toBe('floating')
      expect(presentations).toEqual(['floating'])
      expect(pill.bounds()!.y).toBeGreaterThanOrEqual(33)
      service.handlePillAction({ action: 'drag_end' })

      // Dragging up near top-center activates snapping preview, and drag_end snaps back to notch.
      const cur = pill.bounds()!
      service.handlePillAction({ action: 'drag_start' })
      service.handlePillAction({ action: 'move_by', dx: 0, dy: -(cur.y - 20) })
      expect(pillWin.states.at(-1)?.snappingPreview).toBe(true)
      service.handlePillAction({ action: 'drag_end' })
      expect(pill.currentPresentation()).toBe('notch')
      expect(pill.bounds()!.y).toBe(0)
      expect(presentations).toEqual(['floating', 'notch'])
    } finally {
      service.dispose()
      screen.getPrimaryDisplay = prevPrimary
      vi.mocked(BrowserWindow).mockReset()
      await rm(home, { recursive: true, force: true })
    }
  })

  test('expands live multi-session drawer, focuses/stops sessions, pins open, and yields to Computer Use', async () => {
    const { BrowserWindow } = await import('electron')
    const { created } = mockRealPillWindow()
    await installPillWindowFactory(created)
    const home = await mkdtemp(join(tmpdir(), 'anda-island-drawer-'))
    const main = fakeDesktopWindow(false)
    const focused: Array<[string, number]> = []
    const stoppedSessions: string[] = []
    const service = new ComputerService(
      home,
      () => main as never,
      () => {},
      () => {},
      {
        showMainWindow: () => main.show(),
        showLiveIsland: () => true,
        islandMode: () => 'notch',
        onFocusSession: (source, convId) => focused.push([source, convId]),
        onStopSession: (sessionId) => stoppedSessions.push(sessionId)
      }
    )
    const pill = service.pillController()
    const sessions = [
      {
        sessionId: 's1',
        source: 'desktop:a',
        conversationId: 1,
        title: 'Task A',
        phase: 'working' as const,
        detail: 'shell',
        model: 'claude-opus-4-6',
        startedAtMs: Date.now() - 120_000,
        activeAtMs: Date.now(),
        contextTokens: 50_000,
        contextWindow: 200_000,
        totalTokens: 12_000,
        hasGoal: true,
        backgroundTaskCount: 1
      },
      {
        sessionId: 's2',
        source: 'desktop:b',
        conversationId: 2,
        title: 'Task B',
        phase: 'thinking' as const,
        model: 'gemini-3.1-pro',
        startedAtMs: Date.now() - 30_000,
        activeAtMs: Date.now() - 1_000,
        contextTokens: 20_000,
        contextWindow: 1_000_000,
        totalTokens: 5_000,
        hasGoal: false,
        backgroundTaskCount: 0
      }
    ]

    try {
      service.updateLiveSessions(sessions)
      const pillWin = created[0]!
      expect(pillWin.visible).toBe(true)
      expect(pill.isDrawerExpanded()).toBe(false)

      // Expand drawer & resize to fitted height.
      service.handlePillAction({ action: 'toggle_drawer' })
      expect(pill.isDrawerExpanded()).toBe(true)
      const expandedBounds = pill.bounds()!
      expect(expandedBounds.height).toBeGreaterThan(120)
      service.handlePillAction({ action: 'resize', drawer: true, height: 210 })
      expect(pill.bounds()!.height).toBe(210)

      // Focus & stop session actions route to host callbacks.
      service.handlePillAction({ action: 'focus_session', source: 'desktop:b', conversationId: 2 })
      expect(focused).toEqual([['desktop:b', 2]])
      expect(main.show).toHaveBeenCalledTimes(1)
      expect(pill.isDrawerExpanded()).toBe(false)

      service.handlePillAction({ action: 'stop_session', sessionId: 's1' })
      expect(stoppedSessions).toEqual(['s1'])

      // Computer Use takes priority and temporarily dodges from notch, then restores notch + sessions.
      pill.showExecuting({
        title: 'Running',
        subtitle: 'Operating Calculator',
        accent: 'foreground',
        hotkey: 'Cmd+Shift+Esc'
      })
      expect(pillWin.states.at(-1)?.mode).toBe('executing')
      const notchCenter = pill.bounds()!
      expect(pill.dodgePoints([{ x: notchCenter.x + notchCenter.width / 2, y: 12 }])).toBe(true)
      expect(pill.currentPresentation()).toBe('floating')

      pill.hide()
      expect(pill.currentPresentation()).toBe('notch')
      expect(pillWin.states.at(-1)?.mode).toBe('sessions')
      expect(pillWin.visible).toBe(true)

      // Pin keeps drawer open even after all sessions finish; unpin hides when idle.
      service.handlePillAction({ action: 'toggle_pin' })
      service.updateLiveSessions([])
      expect(pillWin.visible).toBe(true)
      service.handlePillAction({ action: 'toggle_drawer', expanded: false })
      service.updateLiveSessions([])
      expect(pillWin.visible).toBe(false)
    } finally {
      service.dispose()
      vi.mocked(BrowserWindow).mockReset()
      await rm(home, { recursive: true, force: true })
    }
  })

  test('auto-surfaces pending session approvals in the island, routes responses, and persists pin', async () => {
    const { BrowserWindow } = await import('electron')
    const { created } = mockRealPillWindow()
    await installPillWindowFactory(created)
    const home = await mkdtemp(join(tmpdir(), 'anda-island-approval-'))
    const main = fakeDesktopWindow(true)
    const responses: Array<Record<string, unknown>> = []
    const pinnedChanges: boolean[] = []
    const service = new ComputerService(
      home,
      () => main as never,
      () => {},
      () => {},
      {
        showLiveIsland: () => true,
        islandMode: () => 'notch',
        hoverExpand: () => false,
        islandPinned: () => false,
        onPinnedChange: (pinned) => pinnedChanges.push(pinned),
        onRespondAction: async (payload) => {
          responses.push(payload)
          return false
        }
      }
    )
    const pill = service.pillController()
    const baseSession = {
      sessionId: 's-approve',
      source: 'desktop:approve',
      conversationId: 77,
      title: 'Run release build',
      phase: 'waiting_approval' as const,
      detail: 'Approve shell command',
      model: 'claude-opus-4-6',
      startedAtMs: Date.now() - 10_000,
      activeAtMs: Date.now(),
      contextTokens: 30_000,
      contextWindow: 200_000,
      totalTokens: 9_000,
      hasGoal: false,
      backgroundTaskCount: 0,
      pendingActions: [
        {
          actionId: 'act-1',
          sessionId: 's-approve',
          conversationId: 77,
          kind: 'tool_approval',
          title: 'Run shell command',
          summary: 'Execute cargo test',
          command: 'cargo test -p anda_bot',
          approveLabel: 'Approve',
          denyLabel: 'Deny',
          rememberLabel: 'Always allow',
          createdAtMs: Date.now() - 1_000
        }
      ]
    }

    try {
      // New pending approval automatically opens the drawer once (without stealing focus).
      service.updateLiveSessions([baseSession])
      const pillWin = created[0]!
      expect(pill.isDrawerExpanded()).toBe(true)
      expect(pillWin.states.at(-1)).toMatchObject({
        mode: 'sessions',
        hoverExpand: false,
        drawerExpanded: true
      })
      expect(main.focus).not.toHaveBeenCalled()

      // Collapsing manually does not re-open on the next poll for the same approval ID.
      service.handlePillAction({ action: 'toggle_drawer', expanded: false, source: 'click' })
      expect(pill.isDrawerExpanded()).toBe(false)
      service.updateLiveSessions([baseSession])
      expect(pill.isDrawerExpanded()).toBe(false)

      // Responding from the island routes approve/remember directly to daemon, and the page learns
      // when the answer did not arrive.
      await expect(
        service.handlePillAction({
          action: 'respond_action',
          actionId: 'act-1',
          conversationId: 77,
          approve: true,
          remember: true
        })
      ).resolves.toBe(false)
      expect(responses).toEqual([
        {
          actionId: 'act-1',
          conversationId: 77,
          approve: true,
          remember: true,
          choiceId: undefined
        }
      ])

      // A second brand-new pending approval re-surfaces automatically, and collapses once resolved.
      service.updateLiveSessions([
        {
          ...baseSession,
          pendingActions: [{ ...baseSession.pendingActions[0]!, actionId: 'act-2' }]
        }
      ])
      expect(pill.isDrawerExpanded()).toBe(true)
      service.updateLiveSessions([{ ...baseSession, phase: 'working', pendingActions: [] }])
      expect(pill.isDrawerExpanded()).toBe(false)

      // Toggling pin persists via onPinnedChange.
      service.handlePillAction({ action: 'toggle_pin' })
      expect(pinnedChanges).toEqual([true])
      expect(pill.isDrawerExpanded()).toBe(true)
      service.handlePillAction({ action: 'toggle_drawer', expanded: false, source: 'click' })
      expect(pinnedChanges).toEqual([true, false])
    } finally {
      service.dispose()
      vi.mocked(BrowserWindow).mockReset()
      await rm(home, { recursive: true, force: true })
    }
  })

  const islandHost: Partial<ComputerPillHost> = {
    showLiveIsland: () => true,
    islandMode: () => 'notch'
  }

  function liveSession(sessionId: string, approvals: string[] = []) {
    return {
      sessionId,
      source: `desktop:${sessionId}`,
      conversationId: 1,
      title: sessionId,
      phase: approvals.length ? ('waiting_approval' as const) : ('working' as const),
      startedAtMs: 1,
      activeAtMs: 1,
      contextTokens: 0,
      contextWindow: 0,
      totalTokens: 0,
      hasGoal: false,
      backgroundTaskCount: 0,
      pendingActions: approvals.map((actionId) => ({
        actionId,
        sessionId,
        conversationId: 1,
        kind: 'tool_approval',
        title: 'Approve shell command',
        createdAtMs: 1
      }))
    }
  }

  test('shows an approval raised during a Computer Use task until a click lands under it', async () => {
    const anda = await pillFixture({ host: islandHost })
    try {
      const pill = anda.service.pillController()
      const { reply } = await anda.request()
      // The window request on screen goes first.
      anda.service.updateLiveSessions([liveSession('s1', ['act-1'])])
      expect(anda.view()).toMatchObject({ mode: 'lease_prompt', drawerExpanded: false })
      anda.service.handlePillAction({
        action: 'resolve_prompt',
        promptId: String(anda.view().promptId),
        response: 1
      })
      const leaseId = (await reply).grantId
      anda.service.updateLiveSessions([liveSession('s1', ['act-1'])])
      expect(anda.view()).toMatchObject({ mode: 'executing', drawerExpanded: true })

      await anda.observe(leaseId)
      await anda.apply(leaseId, [{ op: 'click', x: 10, y: 990 }])
      expect(anda.view()).toMatchObject({ mode: 'executing', drawerExpanded: true })

      const compact = PILL_LAYOUT.notchMinHeight + PILL_LAYOUT.notchPadY
      expect(pill.bounds()!.height).toBeGreaterThan(compact)
      await anda.apply(leaseId, [{ op: 'click', x: 500, y: 180 }])
      expect(anda.view()).toMatchObject({ mode: 'executing', drawerExpanded: false })
      expect(pill.bounds()!.height).toBeLessThanOrEqual(compact)

      // Still unanswered when the task ends, so it comes back.
      await anda.service.handleDaemonRequest('computer/stop', { leaseId, reason: 'cancelled' })
      expect(anda.view()).toMatchObject({ mode: 'sessions', drawerExpanded: true })
      anda.service.updateLiveSessions([liveSession('s1')])
      expect(pill.isDrawerExpanded()).toBe(false)
    } finally {
      await anda.dispose()
    }
  })

  test('keeps the fitted height of an open drawer or card across updates', async () => {
    const anda = await pillFixture({ host: { ...islandHost, islandMode: () => 'floating' } })
    try {
      const pill = anda.service.pillController()
      anda.service.updateLiveSessions([liveSession('s1')])
      anda.service.handlePillAction({ action: 'toggle_drawer', expanded: true })
      const resize = vi.spyOn(anda.pillWindow(), 'setBounds')
      // A long approval needs more room than the first estimate.
      for (const height of [150, 430]) {
        anda.service.handlePillAction({ action: 'resize', drawer: true, height })
        resize.mockClear()
        anda.service.updateLiveSessions([liveSession('s1')])
        expect(resize).not.toHaveBeenCalled()
        expect(pill.bounds()!.height).toBe(height)
      }

      await anda.request()
      const promptId = String(anda.view().promptId)
      anda.service.handlePillAction({ action: 'resize', promptId, height: 190 })
      anda.service.updateLiveSessions([liveSession('s1')])
      expect(pill.bounds()!.height).toBe(190)
    } finally {
      await anda.dispose()
    }
  })

  test('leaves the top edge at full size when clicked, only for the task', async () => {
    const anda = await pillFixture({ host: islandHost })
    try {
      const pill = anda.service.pillController()
      pill.showHandoff({ title: 'Over to you', subtitle: 'Continue in Notes', hotkey: 'x' })
      expect(pill.bounds()!.y).toBe(0)
      anda.service.handlePillAction({ action: 'dock', position: 'top-right' })
      expect(pill.currentPresentation()).toBe('floating')
      expect(pill.bounds()!).toMatchObject({ width: 408, height: 78 })
      pill.hide()
      expect(pill.currentPresentation()).toBe('notch')
    } finally {
      await anda.dispose()
    }
  })

  test('hides an empty bar once unpinned and reopens a pinned drawer after a task', async () => {
    const anda = await pillFixture({ host: islandHost })
    try {
      const pill = anda.service.pillController()
      for (const close of [{ action: 'toggle_pin' }, { action: 'toggle_drawer' }] as const) {
        anda.service.updateLiveSessions([liveSession('s1')])
        anda.service.handlePillAction({ action: 'toggle_pin' })
        anda.service.updateLiveSessions([])
        expect(anda.pillWindow().visible).toBe(true)

        pill.showExecuting({ title: 'Running', subtitle: '', accent: 'background', hotkey: 'x' })
        expect(pill.isDrawerExpanded()).toBe(false)
        pill.hide()
        expect(anda.view()).toMatchObject({ mode: 'sessions', drawerExpanded: true })

        anda.service.handlePillAction(close)
        expect(anda.pillWindow().visible).toBe(false)
      }
    } finally {
      await anda.dispose()
    }
  })

  test('trusts the helper about the camera, also when it answers late', async () => {
    const { screen } = await import('electron')
    const previous = screen.getPrimaryDisplay
    screen.getPrimaryDisplay = vi.fn(
      () =>
        ({
          internal: true,
          bounds: { x: 0, y: 0, width: 1728, height: 1117 },
          workArea: { x: 0, y: 33, width: 1728, height: 1084 }
        }) as never
    )
    const anda = await pillFixture({ host: islandHost })
    const display = { index: 0, originX: 0, originY: 0, width: 1728, height: 1117, backingScale: 2 }
    const pill = anda.service.pillController()
    try {
      anda.service.updateLiveSessions([liveSession('s1')])
      for (const [notchTop, notchWidth] of [
        [32, 185],
        [0, 0]
      ] as const) {
        pill.setDisplayNotches([{ ...display, notchTop, notchWidth }])
        expect(anda.view().notchWidth).toBe(process.platform === 'darwin' ? notchWidth : 0)
      }
    } finally {
      await anda.dispose()
      screen.getPrimaryDisplay = previous
    }
  })

  test('lets clicks through the margins only where the page can take that back', async () => {
    const anda = await pillFixture({ host: islandHost })
    const platform = Object.getOwnPropertyDescriptor(process, 'platform')!
    try {
      anda.service.updateLiveSessions([liveSession('s1')])
      const { setIgnoreMouseEvents } = anda.pillWindow()
      for (const [value, calls] of [
        ['linux', 0],
        ['win32', 1]
      ] as const) {
        Object.defineProperty(process, 'platform', { ...platform, value })
        anda.service.handlePillAction({ action: 'set_mouse_passthrough', ignore: true })
        expect(setIgnoreMouseEvents).toHaveBeenCalledTimes(calls)
      }
    } finally {
      Object.defineProperty(process, 'platform', platform)
      await anda.dispose()
    }
  })

  test('explicit island voice mode stays hidden at rest, streams levels/captions, routes controls, and returns to sessions', async () => {
    const toggled: boolean[] = []
    let cancelled = 0
    let configured = 0
    const anda = await pillFixture({
      host: {
        ...islandHost,
        onVoiceToggle: (continuous) => toggled.push(continuous),
        onVoiceCancel: () => {
          cancelled++
        },
        onVoiceConfigure: () => {
          configured++
        }
      }
    })
    try {
      const pill = anda.service.pillController()
      // Idle voice reports keep the island hidden until explicitly triggered.
      anda.service.updateVoiceState({
        available: true,
        phase: 'idle',
        continuous: false,
        level: 0
      })
      expect(pill.bounds()).toBeNull()

      // Explicit voice start wakes the island without stealing main-window focus.
      anda.service.updateVoiceState({
        available: true,
        phase: 'listening',
        continuous: false,
        level: 0.35,
        shortcut: 'CommandOrControl+Shift+Space'
      })
      expect(anda.pillWindow().visible).toBe(true)
      expect(anda.main.focus).not.toHaveBeenCalled()
      expect(anda.view()).toMatchObject({
        mode: 'voice',
        title: 'Listening',
        voice: { phase: 'listening', level: 0.35 }
      })

      // Live amplitude ticks fast-path without re-invoking setBounds on every audio frame.
      const setBoundsSpy = vi.spyOn(anda.pillWindow(), 'setBounds')
      anda.service.updateVoiceState({
        available: true,
        phase: 'listening',
        continuous: false,
        level: 0.85,
        shortcut: 'CommandOrControl+Shift+Space'
      })
      expect(setBoundsSpy).not.toHaveBeenCalled()
      expect(anda.view().voice?.level).toBe(0.85)

      // Streaming transcript expands cleanly to show live captions and allows resize fitting.
      anda.service.updateVoiceState({
        available: true,
        phase: 'listening',
        continuous: false,
        level: 0.6,
        transcript: 'Summarize today’s meetings',
        shortcut: 'CommandOrControl+Shift+Space'
      })
      expect(setBoundsSpy).toHaveBeenCalled()
      expect(pill.bounds()!.height).toBeGreaterThan(100)
      anda.service.handlePillAction({ action: 'resize', drawer: true, height: 148 })
      expect(pill.bounds()!.height).toBe(148)

      // Voice controls route cleanly to host callbacks.
      anda.service.handlePillAction({ action: 'voice_toggle' })
      anda.service.handlePillAction({ action: 'voice_toggle', continuous: true })
      anda.service.handlePillAction({ action: 'voice_cancel' })
      anda.service.handlePillAction({ action: 'voice_configure' })
      expect(toggled).toEqual([false, true])
      expect(cancelled).toBe(1)
      expect(configured).toBe(1)
      expect(anda.main.show).toHaveBeenCalledTimes(1)

      // Returning to idle falls back cleanly to active sessions when present, or hides when empty.
      anda.service.updateLiveSessions([liveSession('s-voice')])
      expect(anda.view().mode).toBe('voice')
      anda.service.updateVoiceState({
        available: true,
        phase: 'idle',
        continuous: false,
        level: 0
      })
      expect(anda.view().mode).toBe('sessions')
      expect(anda.pillWindow().visible).toBe(true)

      anda.service.updateLiveSessions([])
      expect(anda.pillWindow().visible).toBe(false)
    } finally {
      await anda.dispose()
    }
  })

  test('answers approvals and says what failed in voice mode', async () => {
    const anda = await pillFixture({ host: islandHost })
    try {
      const pill = anda.service.pillController()
      const voice = { available: true, phase: 'listening' as const, continuous: false, level: 0 }
      anda.service.updateVoiceState(voice)
      const compact = pill.bounds()!.height
      // Hands-free can go on for long, and the agent waits for this answer meanwhile.
      anda.service.updateLiveSessions([liveSession('s1', ['act-1'])])
      expect(anda.view()).toMatchObject({
        mode: 'voice',
        sessions: [{ pendingActions: [{ actionId: 'act-1' }] }]
      })
      expect(pill.bounds()!.height).toBeGreaterThan(compact)
      anda.service.handlePillAction({ action: 'resize', drawer: true, height: 430 })
      anda.service.updateVoiceState({ ...voice, phase: 'processing' })
      expect(pill.bounds()!.height).toBe(430)
      anda.service.updateLiveSessions([liveSession('s1')])
      expect(pill.bounds()!.height).toBe(compact)

      anda.service.updateVoiceState({
        ...voice,
        phase: 'error',
        error: 'No speech was recognized.'
      })
      expect(anda.view()).toMatchObject({ title: 'Voice input failed' })
    } finally {
      await anda.dispose()
    }
  })

  test('runs inline lease & confirmation prompts inside the non-activating pill without stealing focus or opening MessageBox', async () => {
    const { app, dialog, BrowserWindow } = await import('electron')
    vi.mocked(app.focus).mockClear()
    vi.mocked(dialog.showMessageBox).mockClear()
    const { created } = mockRealPillWindow()
    await installPillWindowFactory(created)

    const mainVisible = { value: true }
    const mainWin = {
      isDestroyed: () => false,
      isVisible: () => mainVisible.value,
      isMinimized: () => false,
      isFullScreen: () => false,
      hide: vi.fn(() => {
        mainVisible.value = false
      }),
      show: vi.fn(() => {
        mainVisible.value = true
      }),
      restore: vi.fn(),
      focus: vi.fn()
    }
    const home = await mkdtemp(join(tmpdir(), 'anda-computer-pill-inline-'))
    const stopped = vi.fn()
    const service = new ComputerService(
      home,
      () => mainWin as never,
      () => {},
      stopped,
      {
        language: () => 'zh-Hans',
        shouldCollapseToPill: () => true
      }
    )
    const targetWin = {
      windowId: '55',
      appId: 'com.apple.calculator',
      appName: '计算器',
      title: '计算器',
      pid: 300,
      processStartMs: 100
    }
    vi.spyOn(
      service as unknown as { callHelper: (op: string) => Promise<unknown> },
      'callHelper'
    ).mockImplementation(async (op: string) => {
      if (op === 'list_windows') return [targetWin]
      if (op === 'observe') {
        return {
          observationId: 'obs_1',
          transform: { windowOriginX: 100, windowOriginY: 200, windowWidth: 320, windowHeight: 480 }
        }
      }
      if (op === 'stop') return { stopped: true }
      return { state: 'verified', executedSteps: 1 }
    })

    try {
      // 1. The prompt does not hide and restore the chat while the user decides.
      const leasePromise = service.handleDaemonRequest('computer/request_lease', {
        target: 'host_window',
        requiredScope: 'interactive_input',
        requestedModality: 'ax_only',
        goal: '计算 4419 + 300'
      })
      await new Promise((r) => setTimeout(r, 10))
      expect(mainWin.hide).not.toHaveBeenCalled()
      expect(dialog.showMessageBox).not.toHaveBeenCalled()
      expect(app.focus).not.toHaveBeenCalled()
      const pillWin = created[0]!
      const leaseView = pillWin.states.at(-1)!
      expect(leaseView.mode).toBe('lease_prompt')
      service.handlePillAction({
        action: 'resolve_prompt',
        promptId: String(leaseView.promptId),
        response: 1
      })
      const grant = (await leasePromise) as { grantId: string }
      expect(grant.grantId).toBeTruthy()

      // 2. Observe activates lease and enters compact executing pill.
      await service.handleDaemonRequest('computer/observe', {
        leaseId: grant.grantId,
        windowSlot: 0,
        windowId: '55',
        expiresAtMs: Date.now() + 60_000,
        mode: 'ax'
      })
      expect(pillWin.states.at(-1)?.mode).toBe('executing')
      expect(mainWin.hide).toHaveBeenCalledTimes(1)

      // 3. Inline confirmation inside the pill: still zero MessageBox & zero app.focus!
      const confirmPromise = service.handleDaemonRequest('computer/confirm', {
        leaseId: grant.grantId,
        windowSlot: 0,
        windowId: '55',
        observationId: 'obs_1',
        layoutEpoch: 2,
        argsDigest: 'd1',
        intent: '点击等号',
        riskReason: '确认计算提交',
        expiresAtMs: Date.now() + 30_000
      })
      const confirmView = pillWin.states.at(-1)!
      expect(confirmView.mode).toBe('confirming')
      service.handlePillAction({
        action: 'resolve_prompt',
        promptId: String(confirmView.promptId),
        response: 1
      })
      await expect(confirmPromise).resolves.toEqual({
        decision: 'approved',
        confirmed_layout_epoch: 2
      })
      expect(dialog.showMessageBox).not.toHaveBeenCalled()
      expect(app.focus).not.toHaveBeenCalled()

      // 4. Stopping with `user_handoff` keeps the main window stashed so it does not cover
      //    the target app; clicking Expand on the pill restores the main window!
      await service.handleDaemonRequest('computer/stop', {
        leaseId: grant.grantId,
        reason: 'user_handoff'
      })
      expect(pillWin.states.at(-1)?.mode).toBe('handoff')
      expect(mainWin.show).not.toHaveBeenCalled()

      service.handlePillAction({ action: 'expand_main' })
      expect(mainWin.show).toHaveBeenCalledTimes(1)
      expect(pillWin.visible).toBe(false)
    } finally {
      service.dispose()
      vi.mocked(BrowserWindow).mockReset()
      await rm(home, { recursive: true, force: true })
    }
  })

  test('dodges pointer click coordinates overlapping the pill, stops on pill click, and skips hiding macOS fullscreen windows', async () => {
    const { BrowserWindow } = await import('electron')
    const { created } = mockRealPillWindow()
    await installPillWindowFactory(created)

    const mainWin = {
      isDestroyed: () => false,
      isVisible: () => true,
      isMinimized: () => false,
      isFullScreen: () => true,
      hide: vi.fn(),
      show: vi.fn(),
      restore: vi.fn(),
      focus: vi.fn()
    }
    const home = await mkdtemp(join(tmpdir(), 'anda-computer-pill-dodge-'))
    const stopped = vi.fn()
    const service = new ComputerService(
      home,
      () => mainWin as never,
      () => {},
      stopped,
      { shouldCollapseToPill: () => true }
    )
    const targetWin = {
      windowId: '88',
      appId: 'com.apple.Safari',
      appName: 'Safari',
      title: 'Full Width Window',
      pid: 400,
      processStartMs: 200
    }
    vi.spyOn(
      service as unknown as { callHelper: (op: string) => Promise<unknown> },
      'callHelper'
    ).mockImplementation(async (op: string) => {
      if (op === 'observe') {
        return {
          observationId: 'obs_1',
          // Full-screen target window whose top toolbar sits directly under the top-center pill!
          transform: { windowOriginX: 0, windowOriginY: 0, windowWidth: 1440, windowHeight: 900 }
        }
      }
      return { state: 'verified', executedSteps: 1 }
    })

    const originalPlatform = process.platform
    Object.defineProperty(process, 'platform', { value: 'darwin' })
    try {
      await service.handleUiRequest({
        action: 'prepare_grant',
        target: 'host_window',
        windows: [targetWin],
        scope: 'interactive_input',
        modality: 'ax_only'
      })
      const staged = service.consumeStagedGrant()!
      await service.handleDaemonRequest('computer/observe', {
        leaseId: staged.grantId,
        windowSlot: 0,
        windowId: '88',
        expiresAtMs: Date.now() + 60_000,
        mode: 'ax'
      })

      // macOS native fullscreen main window MUST NOT be hidden (avoids blank Space).
      expect(mainWin.hide).not.toHaveBeenCalled()

      const pill = service.pillController()
      const before = pill.bounds()!
      expect(before.x).toBeGreaterThan(400)
      expect(before.y).toBe(10)

      // Foreground click at (500, 40) -> screen (720, 36), right inside top-center pill!
      await service.handleDaemonRequest('computer/apply', {
        leaseId: staged.grantId,
        epoch: 1,
        seq: 1,
        argsDigest: 'd-click',
        windowSlot: 0,
        windowId: '88',
        observationId: 'obs_1',
        allowForeground: true,
        steps: [{ op: 'click', x: 500, y: 40, intent: 'Click top toolbar' }]
      })
      const after = pill.bounds()!
      // Pill must have dodged away from x=720!
      expect(after.x).not.toBe(before.x)
      expect(720 < after.x - 20 || 720 > after.x + after.width + 20).toBe(true)

      // Clicking Stop on the pill immediately revokes the lease & notifies daemon!
      service.handlePillAction({ action: 'stop' })
      expect(stopped).toHaveBeenCalledWith(staged.grantId, 'user_emergency_stop')
    } finally {
      Object.defineProperty(process, 'platform', { value: originalPlatform })
      service.dispose()
      vi.mocked(BrowserWindow).mockReset()
      await rm(home, { recursive: true, force: true })
    }
  })

  test('keeps Dynamic Island / floating pill visible when idle if keepVisibleWhenIdle is enabled', async () => {
    let keepIdle = true
    let liveEnabled = true
    const anda = await pillFixture({
      host: {
        showLiveIsland: () => liveEnabled,
        keepVisibleWhenIdle: () => keepIdle,
        islandMode: () => 'notch',
        voiceShortcut: () => 'Alt+Shift+Space'
      }
    })
    try {
      anda.service.syncIslandVisibility()
      expect(anda.pillWindow().visible).toBe(true)
      expect(anda.view()).toMatchObject({
        mode: 'sessions',
        presentation: 'notch',
        title: 'Anda',
        subtitle: 'Ready',
        hotkey: 'Alt+Shift+Space',
        drawerExpanded: false,
        sessions: []
      })

      // Opening and collapsing the idle drawer leaves the compact bar visible.
      anda.service.handlePillAction({ action: 'toggle_drawer', expanded: true })
      expect(anda.view().drawerExpanded).toBe(true)
      anda.service.handlePillAction({ action: 'toggle_drawer', expanded: false })
      expect(anda.view().drawerExpanded).toBe(false)
      expect(anda.pillWindow().visible).toBe(true)

      // Returning from voice mode keeps the idle bar visible instead of hiding it.
      anda.service.updateVoiceState({
        available: true,
        phase: 'listening',
        continuous: false,
        level: 0.4,
        shortcut: 'Alt+Shift+Space'
      })
      expect(anda.view().mode).toBe('voice')
      anda.service.updateVoiceState({
        available: true,
        phase: 'idle',
        continuous: false,
        level: 0,
        shortcut: 'Alt+Shift+Space'
      })
      expect(anda.view().mode).toBe('sessions')
      expect(anda.pillWindow().visible).toBe(true)

      // Disabling keepVisibleWhenIdle hides the empty bar right away.
      keepIdle = false
      anda.service.syncIslandVisibility()
      expect(anda.pillWindow().visible).toBe(false)

      // Re-enabling shows it again; disabling showLiveIsland hides it completely.
      keepIdle = true
      anda.service.syncIslandVisibility()
      expect(anda.pillWindow().visible).toBe(true)
      liveEnabled = false
      anda.service.syncIslandVisibility()
      expect(anda.pillWindow().visible).toBe(false)
    } finally {
      await anda.dispose()
    }
  })

  test('triggers macOS TCC permission requests on open_privacy_settings and re-registers doctor updates', async () => {
    const { shell, systemPreferences } = await import('electron')
    const home = await mkdtemp(join(tmpdir(), 'anda-computer-tcc-'))
    const svc = new ComputerService(
      home,
      () => null,
      () => {},
      () => {}
    )
    const calls: Array<[string, Record<string, unknown>]> = []
    const published: Array<Record<string, unknown>> = []
    svc.setDaemonEnabled(true)
    svc.setCapabilitiesListener((payload) => published.push(payload))
    vi.spyOn(
      svc as unknown as { resolveHelperPath: () => Promise<string | null> },
      'resolveHelperPath'
    ).mockResolvedValue('/mock/anda-computer-helper')
    vi.spyOn(
      svc as unknown as {
        callHelper: (method: string, params: Record<string, unknown>) => Promise<unknown>
      },
      'callHelper'
    ).mockImplementation(async (method, params) => {
      calls.push([method, params])
      if (method === 'request_permission') return { kind: params.kind, granted: true }
      return {
        capabilities: { protocolVersion: 1, platform: 'macos' },
        accessibilityGranted: true,
        screenRecordingGranted: true
      }
    })

    const originalPlatform = process.platform
    Object.defineProperty(process, 'platform', { value: 'darwin' })
    try {
      await svc.handleUiRequest({ action: 'open_privacy_settings', kind: 'accessibility' })
      expect(systemPreferences.isTrustedAccessibilityClient).toHaveBeenCalledWith(false)
      expect(systemPreferences.isTrustedAccessibilityClient).toHaveBeenCalledWith(true)
      expect(calls).not.toContainEqual(['request_permission', { kind: 'accessibility' }])
      expect(shell.openExternal).toHaveBeenCalledWith(
        'x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility'
      )

      await svc.handleUiRequest({ action: 'open_privacy_settings', kind: 'screen_recording' })
      expect(calls).toContainEqual(['request_permission', { kind: 'screen_recording' }])
      expect(shell.openExternal).toHaveBeenCalledWith(
        'x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture'
      )

      // The Settings page checks again when the user returns from System Settings.
      await svc.doctor({ refreshHelper: true })
      expect(published.at(-1)).toMatchObject({
        accessibilityGranted: true,
        screenRecordingGranted: true
      })
    } finally {
      Object.defineProperty(process, 'platform', { value: originalPlatform })
      svc.dispose()
      await rm(home, { recursive: true, force: true })
    }
  })
})
