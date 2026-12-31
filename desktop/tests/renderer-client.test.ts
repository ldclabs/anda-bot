import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterEach, expect, it, onTestFinished, vi } from 'vitest'
import type { AgentInput, TranscriptionToolOutput } from '$lib/anda/client/types'
import { DesktopStore } from '../src/main/store'
import { DesktopClient } from '../src/renderer/client.svelte'
import { defaultPreferences, type DaemonView, type NativeEvent, type Preferences } from '../src/shared/contract'

async function setup() {
  const directory = await mkdtemp(join(tmpdir(), 'anda-renderer-client-'))
  const path = join(directory, 'desktop.json')
  const store = new DesktopStore(path)
  const agentRun = vi.fn(async (_input: AgentInput, _submissionId?: string) => ({ content: '' }))
  const rpc = vi.fn(
    async (method: string, params: unknown[], submissionId?: string): Promise<unknown> => {
      if (method === 'register_workspace') return { workspace: params[0] }
      if (method === 'tool_call') return { output: { result: {} } }
      if (method === 'agent_run') return agentRun(params[0] as AgentInput, submissionId)
      throw new Error(`Unexpected RPC: ${method}`)
    }
  )
  const acknowledgeSubmission = vi.fn()
  vi.stubGlobal('window', {
    anda: {
      rpc,
      acknowledgeSubmission,
      preferences: (patch: Partial<Preferences>) => {
        Object.assign(store.state.preferences, patch)
        return store.save()
      }
    }
  })
  vi.stubGlobal('document', { hidden: false })
  const client = new DesktopClient()
  client.connection.connected = true
  onTestFinished(async () => {
    client.dispose()
    await rm(directory, { recursive: true, force: true })
  })
  return { client, rpc, agentRun, acknowledgeSubmission, path }
}

afterEach(() => vi.unstubAllGlobals())

it('sends a delayed first voice transcript to its original chat and workspace', async () => {
  const { client, rpc, agentRun, acknowledgeSubmission, path } = await setup()
  const other = {
    source: 'desktop:other',
    workspace: '/other',
    title: 'Other',
    updatedAt: 20,
    readAt: 10
  }
  await client.savePreferences({ chats: [other], drafts: { [other.source]: 'other draft' } })
  client.newChat('/original')
  const original = client.activeSource
  client.voice.capabilities.transcription = ['wav']
  const transcription = Promise.withResolvers<{ output: TranscriptionToolOutput }>()
  rpc.mockReturnValueOnce(transcription.promise)
  const submitted = Promise.withResolvers<{ content: string }>()
  agentRun.mockReturnValueOnce(submitted.promise)

  const sending = client.sendVoiceTurn({
    fileName: 'voice.wav',
    audioBase64: 'AQID',
    ttsEnabled: false
  })
  await vi.waitFor(() =>
    expect(rpc).toHaveBeenCalledWith('tool_call', [
      expect.objectContaining({ name: 'transcribe_audio' })
    ])
  )
  await client.switchChannel(other.source)
  transcription.resolve({
    output: { text: 'voice message', file_name: 'voice.wav', provider: 'test' }
  })
  await vi.waitFor(() => expect(agentRun).toHaveBeenCalledOnce())
  const foregroundSending = client.sending
  const originalSending = client.channels.get(original)?.sending
  submitted.resolve({ content: '' })
  await sending

  expect(agentRun).toHaveBeenCalledExactlyOnceWith(
    expect.objectContaining({
      prompt: 'voice message',
      meta: expect.objectContaining({ source: original, workspace: '/original' })
    }),
    expect.any(String)
  )
  expect(foregroundSending).toBe(false)
  expect(originalSending).toBe(true)
  expect(acknowledgeSubmission).toHaveBeenCalledExactlyOnceWith(agentRun.mock.calls[0]![1])
  const reopened = new DesktopStore(path)
  await reopened.load()
  expect(client.activeSource).toBe(other.source)
  expect(reopened.state.preferences).toMatchObject({
    activeSource: other.source,
    chats: [other, { source: original, workspace: '/original', title: 'voice message' }],
    drafts: { [other.source]: 'other draft' }
  })
})

it.each(['success', 'failure'])(
  'keeps the latest chat after a late folder registration (%s)',
  async (outcome) => {
    const { client, rpc, path } = await setup()
    const registration = Promise.withResolvers<unknown>()
    rpc.mockReturnValueOnce(registration.promise)
    const folder = client.switchChannel('cli:/original')
    expect(rpc).toHaveBeenCalledWith('register_workspace', ['/original'])
    await client.switchChannel('desktop:latest')
    if (outcome === 'success') registration.resolve({ workspace: '/original' })
    else registration.reject(new Error('Folder is unavailable'))
    await folder

    const reopened = new DesktopStore(path)
    await reopened.load()
    expect(client.activeSource).toBe('desktop:latest')
    expect(reopened.state.preferences.activeSource).toBe('desktop:latest')
    expect(client.systemMessage).toBeNull()
  }
)

it('keeps a new unsent chat open when the previous folder finishes registering', async () => {
  const { client, rpc, path } = await setup()
  await client.switchChannel('desktop:saved')
  const registration = Promise.withResolvers<unknown>()
  rpc.mockReturnValueOnce(registration.promise)
  const folder = client.switchChannel('cli:/original')
  client.newChat('/next')
  const draftSource = client.activeSource
  registration.resolve({ workspace: '/original' })
  await folder

  const reopened = new DesktopStore(path)
  await reopened.load()
  expect(client.activeSource).toBe(draftSource)
  expect(client.workspace).toBe('/next')
  expect(reopened.state.preferences.activeSource).toBe('desktop:saved')
})

it('refreshes model and voice capabilities after config changes without starting a stopped daemon', async () => {
  const { client, rpc } = await setup()
  const connect = vi.fn(async () => ({ ...client.connection, connected: true, needsSetup: false }))
  vi.stubGlobal('window', { anda: { ...window.anda, connect } })
  rpc.mockImplementation(async (method) => {
    if (method === 'model_names') return { active_model: 'test', model_names: ['test'] }
    if (method === 'capabilities') return { transcription: ['wav'], tts: ['mp3'] }
    throw new Error(`Unexpected RPC: ${method}`)
  })

  client.connection.connected = false
  await client.refreshAfterConfigChange()
  expect(connect).not.toHaveBeenCalled()
  expect(rpc).not.toHaveBeenCalled()

  client.connection.connected = true
  await client.refreshAfterConfigChange()
  expect(connect).not.toHaveBeenCalled()
  expect(client.modelState.activeModel).toBe('test')
  expect(client.voice.capabilities).toEqual({
    transcription: ['wav'],
    daemonTts: ['mp3'],
    chromeTts: false
  })

  client.connection.connected = false
  client.connection.needsSetup = true
  await client.refreshAfterConfigChange()
  expect(connect).toHaveBeenCalledOnce()
  expect(client.authorized).toBe(true)
})

it('refreshes activeModel and voice capabilities after daemon restart and instance changes', async () => {
  const baseDaemon: DaemonView = {
    connected: true,
    home: '/tmp/anda',
    baseUrl: 'http://127.0.0.1:8042',
    binary: '/usr/local/bin/anda',
    liveEvents: true,
    instanceId: 'daemon-1'
  }
  let serverModel = 'gemini-4-neon'
  let serverVoiceCaps = { transcription: [] as string[], tts: [] as string[] }
  let listener: ((event: NativeEvent) => void) | undefined
  const rpc = vi.fn(async (method: string): Promise<unknown> => {
    if (method === 'model_names') {
      return { active_model: serverModel, model_names: ['gpt-6.2-astra', 'gemini-4-neon'] }
    }
    if (method === 'capabilities') {
      return serverVoiceCaps
    }
    if (method === 'tool_call') return { output: { result: {} } }
    throw new Error(`Unexpected RPC: ${method}`)
  })
  vi.stubGlobal('window', {
    anda: {
      bootstrap: async () => ({
        daemon: { ...baseDaemon },
        preferences: { ...defaultPreferences },
        platform: 'darwin',
        version: '0.16.2',
        pending: [],
        update: null,
        updateOffer: null,
        updateRequested: false,
        fullScreen: false,
        panelWindows: []
      }),
      storageGet: async () => ({}),
      storageSet: async () => {},
      onEvent: (cb: (event: NativeEvent) => void) => {
        listener = cb
        return () => {
          listener = undefined
        }
      },
      ready: async () => {},
      rpc
    }
  })
  vi.stubGlobal('document', {
    hidden: false,
    documentElement: { dataset: {}, toggleAttribute: vi.fn() }
  })
  vi.stubGlobal('navigator', { language: 'en' })
  const client = new DesktopClient()
  onTestFinished(() => client.dispose())

  await client.init()
  expect(client.modelState.activeModel).toBe('gemini-4-neon')
  const modelCalls = () => rpc.mock.calls.filter(([method]) => method === 'model_names').length
  expect(modelCalls()).toBe(1)

  // Same daemon instance re-broadcasting connected stays quiet.
  listener?.({ type: 'connection', value: { ...baseDaemon } })
  await Promise.resolve()
  expect(modelCalls()).toBe(1)

  // Tray restart emits disconnected then connected with the daemon's default model.
  serverModel = 'gpt-6.2-astra'
  serverVoiceCaps = { transcription: ['wav', 'ogg'], tts: ['wav'] }
  const { recorder } = client.islandVoice
  recorder.stage = 'recording'
  recorder.continuous = true
  listener?.({ type: 'connection', value: { ...baseDaemon, connected: false, liveEvents: false, instanceId: undefined } })
  // The island must not keep the microphone open for a daemon that is gone.
  expect(recorder.continuous).toBe(false)
  expect(recorder.stage).toBe('idle')
  listener?.({ type: 'connection', value: { ...baseDaemon, instanceId: 'daemon-2' } })
  await vi.waitFor(() => {
    expect(client.modelState.activeModel).toBe('gpt-6.2-astra')
    expect(client.voice.capabilities).toEqual({
      transcription: ['wav', 'ogg'],
      daemonTts: ['wav'],
      chromeTts: false
    })
  })
  expect(modelCalls()).toBe(2)

  // Direct reconnect to a newer daemon instance also refreshes even without a false frame.
  serverModel = 'deepseek-flash'
  serverVoiceCaps = { transcription: ['webm'], tts: [] }
  listener?.({ type: 'connection', value: { ...baseDaemon, instanceId: 'daemon-3' } })
  await vi.waitFor(() => {
    expect(client.modelState.activeModel).toBe('deepseek-flash')
    expect(client.voice.capabilities).toEqual({
      transcription: ['webm'],
      daemonTts: [],
      chromeTts: false
    })
  })
  expect(modelCalls()).toBe(3)
})
