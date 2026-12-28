import { mkdtemp, readdir, writeFile, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { describe, expect, test, vi } from 'vitest'

// Mock electron modules used by ComputerService so WAL & state machine logic
// can be tested deterministically in Node without a display server.
vi.mock('electron', () => ({
  app: { isPackaged: false },
  dialog: { showMessageBox: vi.fn(async () => ({ response: 0 })) },
  globalShortcut: {
    register: vi.fn(() => true),
    unregister: vi.fn()
  },
  powerMonitor: { on: vi.fn() },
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

      const svc = new ComputerService(home, () => null, () => {}, () => {})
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
      const svc = new ComputerService(home, () => null, () => {}, () => {})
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
