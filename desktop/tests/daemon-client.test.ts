import { afterEach, describe, expect, it, vi } from 'vitest'
import { mkdir, mkdtemp, readFile, rm, utimes, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { createHash, randomUUID } from 'node:crypto'
import { WebSocketServer } from 'ws'
import { DaemonClient } from '../src/main/daemon-client'
import { DesktopStore } from '../src/main/store'

const cleanup: Array<() => Promise<void> | void> = []
afterEach(async () => {
  for (const f of cleanup.splice(0).reverse()) await f()
})

async function fixture(
  dropSubmission = false,
  appTransport: boolean | 'initialize-error' = false,
  failSubmission = false,
  failRead = false
) {
  const directory = await mkdtemp(join(tmpdir(), 'anda-desktop-test-'))
  cleanup.push(() => rm(directory, { recursive: true, force: true }))
  const store = new DesktopStore(join(directory, 'desktop.json'))
  await store.load()
  const server = new WebSocketServer({
    host: '127.0.0.1',
    port: 0,
    verifyClient: ({ req }) => Boolean(appTransport) || req.url !== '/ws/app/v1'
  })
  await new Promise<void>((resolve) => server.once('listening', resolve))
  cleanup.push(
    () =>
      new Promise<void>((resolve) => {
        for (const ws of server.clients) ws.terminate()
        server.close(() => resolve())
      })
  )
  let submissions = 0
  let instanceId = 'fixture'
  const receipts = new Map<string, unknown>()
  const authorization: string[] = []
  server.on('connection', (ws, request) => {
    authorization.push(request.headers.authorization || '')
    expect(request.url).not.toContain('token')
    ws.on('message', (data) => {
      const message = JSON.parse(data.toString())
      if (appTransport === 'initialize-error' && message.method === 'initialize') {
        ws.send(JSON.stringify({ id: message.id, error: { message: 'Initialization failed' } }))
        return
      }
      if (message.method === 'chat/submit') {
        expect(message.jsonrpc).toBe('2.0')
        receipts.set(
          message.params.requestId,
          failSubmission
            ? { state: 'failed', error: 'Task rejected' }
            : { state: 'completed', result: { conversation: 7 } }
        )
      }
      if (['agent_run', 'chat/submit'].includes(message.method)) {
        submissions++
        if (dropSubmission) {
          ws.terminate()
          return
        }
      }
      if (failRead && message.method === 'submission/read') {
        ws.send(
          JSON.stringify({ id: message.id, error: { code: -32000, message: 'Unreadable receipt' } })
        )
        return
      }
      const reply = () =>
        ws.send(
          JSON.stringify({
            id: message.id,
            result:
              message.method === 'initialize'
                ? {
                    protocolVersion: 1,
                    instanceId,
                    capabilities: { stateInvalidation: true, submissionReceipts: true }
                  }
                : message.method === 'capabilities'
                  ? { desktop: { app_transport: Boolean(appTransport) } }
                  : message.method === 'chat/submit'
                    ? receipts.get(message.params.requestId)
                    : message.method === 'submission/read'
                      ? receipts.get(message.params.requestId) || null
                      : message.method === 'agent_run'
                        ? { conversation: 7 }
                        : {}
          })
        )
      if (message.params?.[0]?.prompt?.startsWith('/side ')) setTimeout(reply, 50)
      else reply()
    })
  })
  const address = server.address() as { port: number }
  const client = new DaemonClient(directory, directory, store, `http://127.0.0.1:${address.port}`)
  cleanup.push(() => client.disconnect())
  await client.connect()
  return {
    client,
    store,
    directory,
    authorization,
    submissions: () => submissions,
    setInstanceId: (next: string) => {
      instanceId = next
    },
    notify: () => {
      for (const ws of server.clients)
        ws.send(
          JSON.stringify({
            jsonrpc: '2.0',
            method: 'state/changed',
            params: { instanceId: 'test', revision: '1' }
          })
        )
    }
  }
}

describe('daemon transport and recovery', () => {
  it('keeps a failed app handshake from submitting without receipts', async () => {
    const f = await fixture(false, 'initialize-error')
    expect(f.client.view).toMatchObject({ connected: false, error: 'Initialization failed' })
    await expect(
      f.client.rpc('agent_run', [{ name: '', prompt: 'hello', meta: { source: 'desktop:one' } }])
    ).rejects.toThrow('Initialization failed')
    expect(f.submissions()).toBe(0)
  })

  it('uses negotiated application transport and forwards caller state invalidation', async () => {
    const f = await fixture(false, true)
    expect(f.client.view.liveEvents).toBe(true)
    expect(f.authorization).toEqual(['Bearer desktop-test-token'])
    const event = new Promise((resolve) => f.client.once('state', resolve))
    f.notify()
    expect(await event).toMatchObject({ revision: '1' })
    expect(
      await f.client.rpc('agent_run', [
        { name: '', prompt: 'hello', meta: { source: 'desktop:one' } }
      ])
    ).toEqual({ conversation: 7 })
    expect(f.submissions()).toBe(1)
    expect(f.store.state.pending).toMatchObject([{ state: 'completed', receipt: true }])
    const id = f.store.state.pending[0]!.id
    const restored = new DesktopStore(join(f.directory, 'desktop.json'))
    await restored.load()
    expect(restored.state.pending[0]?.id).toBe(id)
    expect((await f.client.readSubmission(id))?.result).toEqual({ conversation: 7 })
    await f.client.acknowledgeSubmission(id)
    expect(f.store.state.pending).toEqual([])
    // A renderer still holding the acknowledged entry finds nothing to restore.
    expect(await f.client.readSubmission(id)).toBeNull()
    await restored.load()
    expect(restored.state.pending).toEqual([])
  })
  it('retains a failed receipt until the renderer acknowledges its error', async () => {
    const f = await fixture(false, true, true)
    const id = randomUUID()
    await expect(
      f.client.rpc(
        'agent_run',
        [{ name: '', prompt: 'hello', meta: { source: 'desktop:one' } }],
        id
      )
    ).rejects.toThrow('Task rejected')
    expect(f.store.state.pending).toMatchObject([{ id, state: 'failed' }])
    expect(await f.client.readSubmission(id)).toMatchObject({
      state: 'failed',
      error: 'Task rejected'
    })
    await f.client.acknowledgeSubmission(id)
    expect(f.store.state.pending).toEqual([])
  })
  it('reconciles an ACK lost after server acceptance without resubmitting', async () => {
    const f = await fixture(true, true)
    await expect(
      f.client.rpc('agent_run', [{ name: '', prompt: 'hello', meta: { source: 'desktop:one' } }])
    ).rejects.toThrow('SUBMISSION_UNKNOWN')
    expect(f.store.state.pending).toHaveLength(1)
    await f.client.connect()
    expect(f.store.state.pending[0]?.state).toBe('completed')
    expect((await f.client.readSubmission(f.store.state.pending[0]!.id))?.result).toEqual({
      conversation: 7
    })
    const restored = new DesktopStore(join(f.directory, 'desktop.json'))
    await restored.load()
    expect(restored.state.pending[0]?.id).toBe(f.store.state.pending[0]?.id)
    expect(f.submissions()).toBe(1)
  })
  it('connects while an unreadable receipt stays unknown for review', async () => {
    const f = await fixture(true, true, false, true)
    await expect(
      f.client.rpc('agent_run', [{ name: '', prompt: 'hello', meta: { source: 'desktop:one' } }])
    ).rejects.toThrow('SUBMISSION_UNKNOWN')
    await f.client.connect()
    expect(f.client.view.connected).toBe(true)
    expect(f.store.state.pending).toMatchObject([{ state: 'unknown' }])
    expect(f.submissions()).toBe(1)
  })
  it('allows a new foreground message while a side request is awaiting its reply', async () => {
    const f = await fixture()
    const side = f.client.rpc('agent_run', [
      { name: '', prompt: '/side inspect', meta: { source: 'desktop:one' } }
    ])
    await new Promise((resolve) => setTimeout(resolve, 10))
    const foreground = f.client.rpc('agent_run', [
      { name: '', prompt: 'continue', meta: { source: 'desktop:one' } }
    ])
    await Promise.all([side, foreground])
    expect(f.submissions()).toBe(2)
    expect(f.store.state.pending).toEqual([])
  })
  it('does not restart a deliberately stopped daemon when a view polls', async () => {
    const f = await fixture()
    f.client.manuallyStopped = true
    f.client.disconnect()
    await expect(f.client.rpc('information', [])).rejects.toThrow('stopped')
    expect(f.authorization).toHaveLength(1)
  })
  it('authenticates in a header, accepts a submission and persists no bearer', async () => {
    const f = await fixture()
    expect(f.client.view.connected).toBe(true)
    expect(
      await f.client.rpc('agent_run', [
        { name: '', prompt: 'hello', meta: { source: 'desktop:one' } }
      ])
    ).toEqual({ conversation: 7 })
    expect(f.authorization).toEqual(['Bearer desktop-test-token'])
    expect(f.store.state.pending).toEqual([])
    expect(await readFile(join(f.directory, 'desktop.json'), 'utf8')).not.toContain(
      'desktop-test-token'
    )
  })
  it('never retries a submission whose acknowledgement was lost, including after restart', async () => {
    const f = await fixture(true)
    const params = [{ name: '', prompt: 'do work', meta: { source: 'desktop:one' } }]
    await expect(f.client.rpc('agent_run', params)).rejects.toThrow('SUBMISSION_UNKNOWN')
    await f.client.connect()
    await expect(f.client.rpc('agent_run', params)).rejects.toThrow('unconfirmed')
    expect(f.submissions()).toBe(1)
    const restored = new DesktopStore(join(f.directory, 'desktop.json'))
    await restored.load()
    expect(restored.state.pending[0]?.state).toBe('unknown')
    expect(restored.state.pending[0]?.source).toBe('desktop:one')
  })
  it('preserves the latest serialized settings when several writes overlap', async () => {
    const f = await fixture()
    f.store.state.preferences.activeSource = 'one'
    f.store.state.preferences.drafts = { unsent: 'never reopened', empty: '' }
    const writes = []
    for (let i = 0; i < 10; i++) {
      f.store.state.preferences.drafts.one = `draft ${i}`
      writes.push(f.store.save())
    }
    await Promise.all(writes)
    const restored = new DesktopStore(join(f.directory, 'desktop.json'))
    await restored.load()
    // Only drafts of chats that can still be opened survive a restart.
    expect(restored.state.preferences.drafts).toEqual({ one: 'draft 9' })
  })
  it('emits disconnected and reconnected snapshots with the new instanceId on restart', async () => {
    const f = await fixture(false, true)
    expect(f.client.view.instanceId).toBe('fixture')
    const events: Array<{ connected: boolean; liveEvents?: boolean; instanceId?: string }> = []
    f.client.on('change', (state) => events.push(state))
    vi.spyOn(
      f.client as unknown as { command(args: string[]): Promise<string> },
      'command'
    ).mockImplementationOnce(async (args) => {
      expect(args).toEqual(['restart'])
      expect(events).toEqual([expect.objectContaining({ connected: false, liveEvents: false })])
      expect(events[0]?.instanceId).toBeUndefined()
      f.setInstanceId('fixture-restarted')
      return ''
    })

    const view = await f.client.control('restart')
    expect(view).toMatchObject({
      connected: true,
      liveEvents: true,
      instanceId: 'fixture-restarted'
    })
    expect(events).toHaveLength(2)
    expect(events[0]).toMatchObject({ connected: false, liveEvents: false })
    expect(events[0]?.instanceId).toBeUndefined()
    expect(events[1]).toMatchObject({
      connected: true,
      liveEvents: true,
      instanceId: 'fixture-restarted'
    })
  })
})

it('checks bundled runtime contents again after restarting with restored file times', async () => {
  const directory = await mkdtemp(join(tmpdir(), 'anda-desktop-test-'))
  cleanup.push(() => rm(directory, { recursive: true, force: true }))
  const runtime = join(directory, 'runtime')
  await mkdir(runtime)
  const binary = join(runtime, process.platform === 'win32' ? 'anda.exe' : 'anda')
  const manifest = {
    platform: process.platform,
    arch: process.arch,
    sha256: createHash('sha256').update('original').digest('hex')
  }
  await writeFile(join(runtime, 'manifest.json'), JSON.stringify(manifest))
  async function verify(bytes: string) {
    await writeFile(binary, bytes)
    await utimes(binary, 1000, 1000)
    const store = new DesktopStore(join(directory, 'desktop.json'))
    await store.load()
    const client = new DaemonClient(directory, directory, store)
    await (client as unknown as { verifyBundle(): Promise<void> }).verifyBundle()
  }
  await verify('original')
  await expect(verify('restored')).rejects.toThrow('Bundled runtime verification failed')
})

it('lets a desktop update carry only the runtime this app installed', async () => {
  const directory = await mkdtemp(join(tmpdir(), 'anda-desktop-test-'))
  cleanup.push(() => rm(directory, { recursive: true, force: true }))
  const store = new DesktopStore(join(directory, 'desktop.json'))
  await store.load()
  const client = new DaemonClient(directory, directory, store)
  expect(client.bundleOwnsRuntime).toBe(false)
  const report = {
    path: '/bin/anda',
    version: 'v0.13.0',
    skills_installed: false,
    path_updated: false,
    launcher_retired: false,
    launcher_started_at_login: false
  }
  for (const action of ['installed', 'upgraded', 'current', 'kept_newer'] as const) {
    client.installReport = { ...report, action }
    expect(client.bundleOwnsRuntime).toBe(true)
  }
  // Homebrew updates its own anda, and a chosen executable is never replaced.
  client.installReport = { ...report, action: 'homebrew' }
  expect(client.bundleOwnsRuntime).toBe(false)
  client.installReport = { ...report, action: 'current' }
  store.state.binary = '/opt/anda'
  expect(client.bundleOwnsRuntime).toBe(false)
})
