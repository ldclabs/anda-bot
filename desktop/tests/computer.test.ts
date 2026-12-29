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
  powerMonitor: { on: vi.fn() },
  screen: {
    screenToDipRect: vi.fn((_window: unknown, rect: Record<string, number>) =>
      Object.fromEntries(Object.entries(rect).map(([key, value]) => [key, value / 1.5]))
    )
  },
  shell: { openExternal: vi.fn(async () => {}) },
  BrowserWindow: vi.fn()
}))

import { ComputerService } from '../src/main/computer'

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

  test('brings Anda to the front before a dialog, even when its window is minimized', async () => {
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
    vi.mocked(app.focus).mockImplementationOnce(() => void calls.push('focus'))
    vi.mocked(dialog.showMessageBox).mockImplementationOnce((async (window: unknown) => {
      calls.push(window === parent ? 'dialog' : 'detached dialog')
      return { response: 1, checkboxChecked: false }
    }) as never)
    try {
      await service.handleDaemonRequest('computer/request_lease', { target: 'host_window' })
      expect(calls).toEqual(['restore', 'show', 'focus', 'dialog'])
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
