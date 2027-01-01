import { afterEach, beforeAll, beforeEach, expect, it, onTestFinished, vi } from 'vitest'
import type { AgentInput, TranscriptionToolOutput } from '$lib/anda/client/types'
import { DesktopClient } from '../src/renderer/client.svelte'
import { loadMessages } from '../src/renderer/messages'
import { computerPillCopy } from '../src/shared/computer-pill-i18n'

type HandsFree = Parameters<
  typeof import('$lib/anda/composer/continuous-voice').listenContinuously
>[1]
type Capture = Parameters<typeof import('$lib/anda/composer/continuous-voice').captureLivePcm>[1]

const microphone = vi.hoisted(() => ({
  capture: undefined as unknown,
  handsFree: undefined as unknown
}))
vi.mock('$lib/anda/composer/continuous-voice', () => ({
  captureLivePcm: async (_signal: AbortSignal, callbacks: Capture) => {
    microphone.capture = callbacks
    return { stop: () => [new Float32Array(8)], dispose: () => {} }
  },
  listenContinuously: async (_signal: AbortSignal, callbacks: HandsFree) => {
    microphone.handsFree = callbacks
    callbacks.ready()
    return { setCaption: () => {} }
  }
}))

const copy = computerPillCopy('en')

beforeAll(() => loadMessages('en'))

beforeEach(() => {
  vi.stubGlobal('navigator', { language: 'en', mediaDevices: { getUserMedia: vi.fn() } })
  vi.stubGlobal(
    'AudioContext',
    class {
      close = async () => {}
    }
  )
  vi.stubGlobal('AudioWorkletNode', class {})
  vi.stubGlobal('document', { hidden: true })
})
afterEach(() => vi.unstubAllGlobals())

/** Anda connected to a daemon that hears `heard`; `null` leaves the words to the WAV upload. */
function setup({ heard = 'hello' as string | null, tts = ['mp3'] } = {}) {
  const agentRun = vi.fn(async (_input: AgentInput) => ({ content: '' }))
  const transcribe = vi.fn(async () => ({ output: { text: 'uploaded' } as TranscriptionToolOutput }))
  const rpc = vi.fn(async (method: string, params: unknown[]): Promise<unknown> => {
    if (method === 'agent_run') return agentRun(params[0] as AgentInput)
    if (method === 'tool_call')
      return (params[0] as { name: string }).name === 'transcribe_audio'
        ? transcribe()
        : { output: { result: {} } }
    return null
  })
  vi.stubGlobal('window', {
    anda: { rpc, acknowledgeSubmission: vi.fn(), preferences: vi.fn(async () => {}) }
  })
  const client = new DesktopClient()
  onTestFinished(() => client.dispose())
  client.connection.connected = true
  client.voice.capabilities = { transcription: ['wav'], daemonTts: tts, chromeTts: false }
  vi.spyOn(client.voice, 'openTranscription').mockReturnValue({
    append: () => {},
    commit: async () => heard ?? undefined
  } as never)
  client.newChat()
  const { islandVoice } = client
  return { client, islandVoice, agentRun, transcribe }
}
const sources = (agentRun: ReturnType<typeof setup>['agentRun']) =>
  agentRun.mock.calls.map(([input]) => (input.meta as { source?: string }).source)

const speak = () => {
  ;(microphone.handsFree as HandsFree).append([new Float32Array(8)])
  ;(microphone.handsFree as HandsFree).utterance(() => 'AAA')
}

it('starts in hands-free mode when opened and exits on the next toggle', async () => {
  const { islandVoice, agentRun } = setup()
  await islandVoice.handleCommand('toggle')
  expect(islandVoice.snapshot()).toMatchObject({ phase: 'listening', continuous: true })
  speak()
  await vi.waitFor(() => expect(agentRun).toHaveBeenCalledOnce())
  expect(islandVoice.snapshot()).toMatchObject({ phase: 'listening', continuous: true })
  await islandVoice.handleCommand('toggle')
  expect(islandVoice.snapshot()).toMatchObject({ phase: 'idle', continuous: false })
})

it('answers a read-only IM chat in a new chat instead of its reply route', async () => {
  const { client, islandVoice, agentRun } = setup()
  await client.switchChannel('telegram:reply_target:chat-1')
  await islandVoice.handleCommand('toggle')
  speak()
  await vi.waitFor(() =>
    expect(sources(agentRun)).toEqual([expect.stringMatching(/^desktop:/)])
  )
  expect(client.activeSource).toBe(sources(agentRun)[0])
})

it('sends nothing once cancelled while the words are transcribed', async () => {
  const { islandVoice, agentRun, transcribe } = setup({ heard: null })
  const upload = Promise.withResolvers<{ output: TranscriptionToolOutput }>()
  transcribe.mockReturnValueOnce(upload.promise)
  await islandVoice.handleCommand('toggle')
  speak()
  await vi.waitFor(() => expect(transcribe).toHaveBeenCalled())
  expect(islandVoice.snapshot().phase).toBe('processing')
  await islandVoice.handleCommand('cancel')
  upload.resolve({ output: { text: 'delete everything' } as TranscriptionToolOutput })
  await Promise.resolve()
  expect(agentRun).not.toHaveBeenCalled()
  // The next turn is not affected.
  await islandVoice.handleCommand('toggle')
  speak()
  await vi.waitFor(() => expect(agentRun).toHaveBeenCalledOnce())
})

it('shows only the replies to its own turns', async () => {
  const { client, islandVoice, agentRun } = setup()
  client.voice.beginTurn()
  client.voice.speaking = true
  expect(islandVoice.snapshot().phase).toBe('idle')
  client.voice.speaking = false

  await islandVoice.handleCommand('toggle')
  speak()
  await vi.waitFor(() => expect(agentRun).toHaveBeenCalledOnce())
  client.voice.speaking = true
  expect(islandVoice.snapshot().phase).toBe('speaking')
  client.voice.speaking = false
  expect(islandVoice.snapshot().phase).toBe('listening')
})

it('asks for a spoken reply only when speech output is configured', async () => {
  for (const [tts, spoken] of [
    [[], false],
    [['mp3'], true]
  ] as [string[], boolean][]) {
    const { client, islandVoice } = setup({ tts })
    const send = vi.spyOn(client, 'sendVoiceTurn')
    await islandVoice.handleCommand('toggle')
    speak()
    await vi.waitFor(() => expect(send).toHaveBeenCalledOnce())
    expect(send.mock.calls[0]![0].ttsEnabled).toBe(spoken)
  }
})

it('keeps a recording that reached its limit until it is sent', async () => {
  const { islandVoice, agentRun } = setup()
  await islandVoice.recorder.start()
  ;(microphone.capture as Capture).limitReached()
  expect(islandVoice.snapshot()).toMatchObject({
    phase: 'listening',
    error: '120 s recording limit reached'
  })
  await islandVoice.handleCommand('toggle')
  expect(agentRun).toHaveBeenCalledOnce()
})

it('goes hands-free from a recording and sends what was said', async () => {
  const { islandVoice, agentRun } = setup()
  await islandVoice.recorder.start()
  await islandVoice.handleCommand('continuous')
  expect(agentRun).toHaveBeenCalledOnce()
  expect(islandVoice.snapshot()).toMatchObject({ phase: 'listening', continuous: true })
  await islandVoice.handleCommand('continuous')
  expect(islandVoice.snapshot()).toMatchObject({ phase: 'idle', continuous: false })
})

it('reports a hands-free turn that was not sent', async () => {
  const { islandVoice, agentRun } = setup()
  agentRun.mockRejectedValueOnce(new Error('daemon is busy'))
  await islandVoice.handleCommand('continuous')
  speak()
  await vi.waitFor(() =>
    expect(islandVoice.snapshot()).toMatchObject({ phase: 'listening', error: 'daemon is busy' })
  )
})

it('tells a missing connection from missing speech recognition', async () => {
  const { client, islandVoice } = setup()
  client.connection.connected = false
  await islandVoice.handleCommand('toggle')
  expect(islandVoice.snapshot()).toMatchObject({ available: true, error: copy.voiceOffline })
  client.connection.connected = true
  client.voice.capabilities = { transcription: [], daemonTts: [], chromeTts: false }
  await islandVoice.handleCommand('toggle')
  expect(islandVoice.snapshot()).toMatchObject({ available: false, error: copy.voiceUnavailable })
})
