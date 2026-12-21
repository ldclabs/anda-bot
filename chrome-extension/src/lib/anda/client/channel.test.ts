import { describe, expect, it, vi } from 'vitest'

import {
  Channel,
  knownServerMessageCount,
  mergePendingLocalMessages,
  preserveMessageTimestamps,
  type API
} from './channel.svelte'
import type {
  AgentInput,
  AgentOutput,
  ChatMessage,
  Conversation,
  ConversationDelta,
  MessageGroup,
  PlanStep,
  SourceState
} from './types'
import { SubmitMessageConversationId } from './types'

function chatMessage(overrides: Partial<ChatMessage> = {}): ChatMessage {
  return {
    id: 'm-test',
    conversation: 5,
    role: 'user',
    text: 'hello',
    timestamp: 1000,
    ...overrides
  }
}

function messageGroup(overrides: Partial<MessageGroup> = {}): MessageGroup {
  return {
    _id: 5,
    status: 'idle',
    ancestors: [],
    messages: [],
    createdAt: 1000,
    updatedAt: 1000,
    current: true,
    ...overrides
  }
}

function conversation(overrides: Partial<Conversation> = {}): Conversation {
  return {
    _id: 5,
    user: 'user-1',
    status: 'idle',
    usage: { input_tokens: 0, output_tokens: 0, cached_tokens: 0, requests: 1 },
    messages: [
      { role: 'user', content: [{ type: 'Text', text: '继续' }], timestamp: 900 },
      { role: 'assistant', content: [{ type: 'Text', text: '好的，已继续。' }], timestamp: 950 }
    ],
    created_at: 800,
    updated_at: 1000,
    ...overrides
  }
}

interface MockBackend {
  api: API
  rpcCalls: Array<{ method: string; type?: string }>
  statusUpdates: string[]
  agentRun: (input: AgentInput) => Promise<AgentOutput>
  // Workspaces passed to register_workspace, in call order.
  registered: string[]
  registerWorkspace: (workspace: string) => Promise<void>
  conversations: Map<number, Conversation>
  sourceState: SourceState | null
  // Consumed one per GetConversationDelta call; falls back to an empty delta
  // derived from `conversations` once drained.
  deltaQueue: ConversationDelta[]
}

function createBackend(options: {
  conversations?: Conversation[]
  sourceState?: SourceState | null
  agentRun?: (input: AgentInput) => Promise<AgentOutput>
  registerWorkspace?: (workspace: string) => Promise<void>
}): MockBackend {
  const backend: MockBackend = {
    rpcCalls: [],
    statusUpdates: [],
    conversations: new Map((options.conversations || []).map((conv) => [conv._id, conv])),
    sourceState: options.sourceState ?? null,
    agentRun:
      options.agentRun ||
      (async () => {
        throw new Error('agent_run not mocked')
      }),
    registered: [],
    registerWorkspace: options.registerWorkspace || (async () => {}),
    deltaQueue: [],
    api: null as unknown as API
  }

  backend.api = {
    activeChannel: () => 'browser:test',
    requestExtra: async () => ({ conversation: 0 }),
    updateStatus: (status) => {
      backend.statusUpdates.push(status)
    },
    rpc: async <Result>(method: string, tupleArgs: unknown[]): Promise<Result> => {
      const input = (tupleArgs[0] || {}) as {
        prompt?: string
        args?: { type?: string; _id?: number }
      }
      backend.rpcCalls.push({ method, type: input.args?.type })
      if (method === 'agent_run') {
        return (await backend.agentRun(input as AgentInput)) as Result
      }
      if (method === 'register_workspace') {
        const workspace = String(tupleArgs[0])
        backend.registered.push(workspace)
        await backend.registerWorkspace(workspace)
        return { workspace } as Result
      }
      if (method === 'tool_call') {
        switch (input.args?.type) {
          case 'GetSourceState':
            return { output: { result: backend.sourceState || {} }, usage: {} } as Result
          case 'GetConversation': {
            const conv = backend.conversations.get(input.args._id || 0)
            if (!conv) {
              return { output: { error: `conversation not found: ${input.args._id}` } } as Result
            }
            return { output: { result: conv }, usage: {} } as Result
          }
          case 'GetConversationDelta': {
            const queued = backend.deltaQueue.shift()
            if (queued) {
              return { output: { result: queued }, usage: {} } as Result
            }
            const conv = backend.conversations.get(input.args._id || 0)
            const delta: ConversationDelta = {
              _id: input.args._id || 0,
              messages: [],
              artifacts: [],
              status: conv?.status || 'completed',
              usage: conv?.usage || {
                input_tokens: 0,
                output_tokens: 0,
                cached_tokens: 0,
                requests: 1
              },
              plan: conv?.plan,
              updated_at: conv?.updated_at || 0
            }
            return { output: { result: delta }, usage: {} } as Result
          }
          default:
            return { output: { error: `unexpected tool call: ${input.args?.type}` } } as Result
        }
      }
      throw new Error(`unexpected rpc: ${method}`)
    }
  }

  return backend
}

it('acknowledges a side reply only after applying it and deduplicates receipt recovery', async () => {
  const backend = createBackend({})
  const channel = new Channel('browser:test', backend.api)
  const output = {
    chat_history: [{ role: 'assistant', content: [{ type: 'Text', text: 'Delivered side reply' }] }]
  } as AgentOutput
  const finish = vi.fn(async (applied: boolean) => {
    expect(applied).toBe(true)
    expect(channel.sideMessages.some((m) => m.text === 'Delivered side reply')).toBe(true)
  })
  backend.api.agentRun = async () => ({ id: 'receipt-delivered', output, finish })
  await channel.sendPrompt('/side inspect', [])
  expect(finish).toHaveBeenCalledOnce()
  await channel.restoreSubmission('receipt-delivered', output, 1000)
  expect(channel.sideMessages.filter((m) => m.text === 'Delivered side reply')).toHaveLength(1)
  channel.destroy()
})

it('leaves a receipt recoverable when applying the response fails', async () => {
  const backend = createBackend({})
  const channel = new Channel('browser:test', backend.api)
  const finish = vi.fn(async () => {})
  backend.api.agentRun = async () => ({
    id: 'receipt-unapplied',
    output: { conversation: 99 } as AgentOutput,
    finish
  })
  await channel.sendPrompt('hello', [])
  expect(finish).toHaveBeenCalledWith(false)
  channel.destroy()
})

it('restores a durable side reply once without replaying or rewinding the active conversation', async () => {
  const backend = createBackend({
    conversations: [conversation({ _id: 9, status: 'completed' })],
    sourceState: { conv_id: 9, status: 'completed', timestamp: 1000 }
  })
  const channel = new Channel('browser:test', backend.api)
  channel.setSourceState({ conv_id: 5, status: 'completed', timestamp: 1000 })
  const output: Partial<AgentOutput> = {
    conversation: 5,
    chat_history: [{ role: 'assistant', content: [{ type: 'Text', text: 'Recovered side reply' }] }]
  }
  await channel.restoreSubmission('receipt-1', output, 1000)
  await channel.restoreSubmission('receipt-1', output, 1000)
  expect(channel.conversationId).toBe(9)
  expect(channel.sideMessages.filter((m) => m.text === 'Recovered side reply')).toHaveLength(1)
  expect(backend.rpcCalls.some((call) => call.method === 'agent_run')).toBe(false)
  channel.destroy()
})

it('re-reads a snapshot invalidated while the first read was in flight', async () => {
  const backend = createBackend({
    conversations: [conversation({ status: 'completed' })],
    sourceState: { conv_id: 5, status: 'completed', timestamp: 1000 }
  })
  let revision = 0
  let firstRead = true
  let release!: () => void
  const barrier = new Promise<void>((resolve) => {
    release = resolve
  })
  const rpc = backend.api.rpc
  backend.api.stateRevision = () => revision
  backend.api.rpc = async <Result>(method: string, params: unknown[]): Promise<Result> => {
    const result = await rpc<Result>(method, params)
    if (firstRead && (params[0] as { args?: { type: string } })?.args?.type === 'GetConversation') {
      firstRead = false
      await barrier
    }
    return result
  }
  const channel = new Channel('browser:test', backend.api)
  const initial = channel.init()
  await vi.waitFor(() => expect(firstRead).toBe(false))
  backend.conversations.set(
    5,
    conversation({
      status: 'completed',
      messages: [{ role: 'assistant', content: [{ type: 'Text', text: 'Fresh snapshot' }] }]
    })
  )
  revision++
  release()
  await initial
  await vi.waitFor(() =>
    expect(
      channel.messageGroups.flatMap((g) => g.messages).some((m) => m.text === 'Fresh snapshot')
    ).toBe(true)
  )
  channel.destroy()
})

describe('mergePendingLocalMessages', () => {
  it('keeps a fresh optimistic duplicate instead of merging it into old history', () => {
    const group = messageGroup({
      messages: [
        chatMessage({ id: 'm-5-0', text: '继续' }),
        chatMessage({ id: 'm-5-1', role: 'assistant', text: '好的，已继续。' })
      ]
    })
    const local = chatMessage({ id: 'm-5-1700-1', text: '继续', pending: true, timestamp: 1700 })
    const existing = messageGroup({
      messages: [...group.messages, local]
    })

    mergePendingLocalMessages(group, [existing], knownServerMessageCount(existing, group))

    const last = group.messages[group.messages.length - 1]
    expect(group.messages).toHaveLength(3)
    expect(last?.id).toBe('m-5-1700-1')
    expect(last?.pending).toBe(true)
  })

  it('merges the optimistic message with a server message that arrives later', () => {
    const local = chatMessage({ id: 'm-5-1700-1', text: '继续', pending: true, timestamp: 1700 })
    const existing = messageGroup({
      messages: [chatMessage({ id: 'm-5-0', text: '继续' }), local]
    })
    const group = messageGroup({
      messages: [
        chatMessage({ id: 'm-5-0', text: '继续' }),
        chatMessage({ id: 'm-5-1', text: '继续', timestamp: 1800 })
      ]
    })

    mergePendingLocalMessages(group, [existing], knownServerMessageCount(existing, group))

    expect(group.messages).toHaveLength(2)
    expect(group.messages[1]?.pending).toBeUndefined()
  })

  it('still dedupes steer commands by their full prompt text', () => {
    const local = chatMessage({
      id: 'm-5-1700-1',
      text: '/steer focus on tests',
      pending: true
    })
    const existing = messageGroup({ messages: [chatMessage({ id: 'm-5-0' }), local] })
    const group = messageGroup({
      messages: [
        chatMessage({ id: 'm-5-0' }),
        chatMessage({ id: 'm-5-1', text: '/steer focus on tests' })
      ]
    })

    mergePendingLocalMessages(group, [existing], knownServerMessageCount(existing, group))

    expect(group.messages).toHaveLength(2)
    expect(group.messages.filter((message) => message.pending)).toHaveLength(0)
  })

  it('keeps an unmatched pending command before a later accepted local message', () => {
    const stop = chatMessage({
      id: 'm-5-1500-1',
      text: '/stop',
      pending: true,
      timestamp: 1500
    })
    const later = chatMessage({
      id: 'm-5-2000-2',
      text: '测试一下新上的建议卡片功能，你出个选择题让我答题',
      pending: true,
      timestamp: 2000
    })
    const existing = messageGroup({
      messages: [chatMessage({ id: 'm-5-0', text: 'hello', timestamp: 1000 }), stop, later]
    })
    const group = messageGroup({
      messages: [
        chatMessage({ id: 'm-5-0', text: 'hello', timestamp: 1000 }),
        chatMessage({
          id: 'm-5-1',
          text: '测试一下新上的建议卡片功能，你出个选择题让我答题',
          timestamp: 2000
        })
      ]
    })

    mergePendingLocalMessages(group, [existing], knownServerMessageCount(existing, group))

    expect(group.messages.map((message) => message.text)).toEqual([
      'hello',
      '/stop',
      '测试一下新上的建议卡片功能，你出个选择题让我答题'
    ])
    expect(group.messages[1]).toMatchObject({ id: 'm-5-1500-1', pending: true })
    expect(group.messages[2]?.pending).toBeUndefined()
  })

  it('uses timestamps to place an unmatched pending command before later server messages', () => {
    const stop = chatMessage({
      id: 'm-5-1500-1',
      text: '/stop',
      pending: true,
      timestamp: 1500
    })
    const existing = messageGroup({
      messages: [chatMessage({ id: 'm-5-0', text: 'hello', timestamp: 1000 }), stop]
    })
    const group = messageGroup({
      messages: [
        chatMessage({ id: 'm-5-0', text: 'hello', timestamp: 1000 }),
        chatMessage({
          id: 'm-5-1',
          role: 'assistant',
          text: 'later reply',
          timestamp: 2000
        })
      ]
    })

    mergePendingLocalMessages(group, [existing], knownServerMessageCount(existing, group))

    expect(group.messages.map((message) => message.text)).toEqual(['hello', '/stop', 'later reply'])
    expect(group.messages[1]).toMatchObject({ id: 'm-5-1500-1', pending: true })
  })
})

describe('preserveMessageTimestamps', () => {
  it('keeps first-seen timestamps for unchanged message ids', () => {
    const previous = messageGroup({
      messages: [chatMessage({ id: 'm-5-0', timestamp: 1000 })]
    })
    const group = messageGroup({
      messages: [
        chatMessage({ id: 'm-5-0', timestamp: 2000 }),
        chatMessage({ id: 'm-5-1', timestamp: 2000 })
      ]
    })

    preserveMessageTimestamps(group, previous)

    expect(group.messages[0]?.timestamp).toBe(1000)
    expect(group.messages[1]?.timestamp).toBe(2000)
  })
})

describe('Channel source jumps', () => {
  it('loads an older independent conversation without replacing the active session', async () => {
    const backend = createBackend({
      conversations: [
        conversation({ _id: 5 }),
        conversation({
          _id: 3,
          status: 'completed',
          messages: [{ role: 'user', content: [{ type: 'Text', text: 'Original preference' }] }]
        })
      ],
      sourceState: { conv_id: 5, status: 'idle', timestamp: 1000 }
    })
    const channel = new Channel('browser:test', backend.api)
    await channel.init()

    try {
      expect(channel.messageGroups.map((group) => group._id)).toEqual([5])
      expect(await channel.loadConversationForJump(3)).toBe(true)
      expect(channel.messageGroups.map((group) => group._id)).toEqual([3, 5])
      expect(channel.messageGroups[0]?.messages[0]?.id).toBe('m-3-0')
      expect(channel.messageGroups[0]?.current).toBe(false)
      expect(channel.messageGroups[1]?.current).toBe(true)
      expect(channel.conversationId).toBe(5)
    } finally {
      channel.destroy()
    }
  })
})

describe('Channel.plan', () => {
  it('follows the plan of the running request through polled deltas', async () => {
    const now = Date.now()
    const started: PlanStep[] = [
      { content: 'Read the config', status: 'in_progress' },
      { content: 'Fix the bug', status: 'pending' }
    ]
    const advanced: PlanStep[] = [
      { content: 'Read the config', status: 'completed' },
      { content: 'Fix the bug', status: 'in_progress' }
    ]
    const running = conversation({
      status: 'working',
      plan: started,
      updated_at: now,
      created_at: now - 1000
    })
    const backend = createBackend({
      conversations: [running],
      sourceState: { conv_id: 5, status: 'working', timestamp: now }
    })
    const channel = new Channel('browser:test', backend.api)
    await channel.init()
    const wakeTimer = setInterval(() => channel.wakePolling(), 5)

    try {
      expect(channel.plan).toEqual(started)
      running.plan = advanced
      await vi.waitFor(() => expect(channel.plan).toEqual(advanced))
      // The next request cleared the plan.
      running.plan = undefined
      await vi.waitFor(() => expect(channel.plan).toBeUndefined())
    } finally {
      clearInterval(wakeTimer)
      channel.destroy()
    }
  })
})

describe('Channel live approval mode', () => {
  it.each(['request_approval', 'full_access'] as const)(
    'syncs %s by source while the initial history is still loading',
    async (mode) => {
      const backend = createBackend({
        conversations: [conversation({ status: 'completed' })],
        sourceState: { c: 5 }
      })
      const originalRpc = backend.api.rpc
      const update = vi.fn().mockResolvedValue({ applied: true })
      let release!: () => void
      backend.api.rpc = async <Result>(method: string, args: unknown[]): Promise<Result> => {
        if (method === 'set_approval_mode') return update(args[0])
        const input = args[0] as { args?: { type?: string } } | undefined
        if (method === 'tool_call' && input?.args?.type === 'GetConversation') {
          await new Promise<void>((resolve) => {
            release = resolve
          })
        }
        return originalRpc<Result>(method, args)
      }
      const channel = new Channel('browser:test', backend.api)
      const initializing = channel.init()
      try {
        await vi.waitFor(() => expect(release).toBeDefined())
        expect(channel.conversationId).toBe(0)
        await channel.setApprovalMode(mode)
        expect(update).toHaveBeenCalledExactlyOnceWith({
          source: 'browser:test',
          conversation: 0,
          mode
        })
        expect(backend.rpcCalls.some((call) => call.method === 'agent_run')).toBe(false)
      } finally {
        release?.()
        await initializing
        channel.destroy()
      }
    }
  )

  it('updates the displayed session directly and serializes rapid changes', async () => {
    const backend = createBackend({
      conversations: [conversation({ status: 'completed' })],
      sourceState: { c: 5 }
    })
    const originalRpc = backend.api.rpc
    const updates: unknown[] = []
    let release!: () => void
    backend.api.rpc = async <Result>(method: string, args: unknown[]): Promise<Result> => {
      if (method !== 'set_approval_mode') return originalRpc<Result>(method, args)
      updates.push(args[0])
      if (updates.length === 1)
        await new Promise<void>((resolve) => {
          release = resolve
        })
      return { applied: true } as Result
    }
    const channel = new Channel('browser:test', backend.api)
    try {
      await channel.init()
      const first = channel.setApprovalMode('full_access')
      await vi.waitFor(() => expect(updates).toHaveLength(1))
      const last = channel.setApprovalMode('request_approval')
      expect(updates).toEqual([{ source: 'browser:test', conversation: 5, mode: 'full_access' }])
      release()
      await Promise.all([first, last])
      expect(updates.at(-1)).toEqual({
        source: 'browser:test',
        conversation: 5,
        mode: 'request_approval'
      })
      expect(backend.rpcCalls.some((call) => call.method === 'agent_run')).toBe(false)
      expect(channel.messageGroups[0]?.messages).toHaveLength(2)
    } finally {
      channel.destroy()
    }
  })

  it('reapplies a change after an in-flight submission creates the session', async () => {
    let accepted!: (output: AgentOutput) => void
    const agentRun = vi.fn(
      (_input: AgentInput) =>
        new Promise<AgentOutput>((resolve) => {
          accepted = resolve
        })
    )
    const backend = createBackend({
      conversations: [conversation({ status: 'completed' })],
      agentRun
    })
    const originalRpc = backend.api.rpc
    const updates: unknown[] = []
    backend.api.rpc = async <Result>(method: string, args: unknown[]): Promise<Result> => {
      if (method !== 'set_approval_mode') return originalRpc<Result>(method, args)
      updates.push(args[0])
      return { applied: updates.length > 1 } as Result
    }
    const channel = new Channel('browser:test', backend.api)
    try {
      const sending = channel.sendPrompt('hello', [])
      await vi.waitFor(() => expect(agentRun).toHaveBeenCalledTimes(1))
      await channel.setApprovalMode('full_access')
      expect(updates).toEqual([{ source: 'browser:test', conversation: 0, mode: 'full_access' }])
      accepted({ content: '', usage: conversation().usage, conversation: 5 })
      await sending
      expect(updates.at(-1)).toEqual({
        source: 'browser:test',
        conversation: 5,
        mode: 'full_access'
      })
      expect(agentRun).toHaveBeenCalledTimes(1)
    } finally {
      channel.destroy()
    }
  })

  it('retains the latest selection for retry after an RPC failure', async () => {
    const backend = createBackend({
      conversations: [conversation({ status: 'completed' })],
      sourceState: { c: 5 }
    })
    const originalRpc = backend.api.rpc
    const update = vi
      .fn()
      .mockRejectedValueOnce(new Error('offline'))
      .mockResolvedValue({ applied: true })
    backend.api.rpc = async <Result>(method: string, args: unknown[]): Promise<Result> =>
      method === 'set_approval_mode' ? update(args[0]) : originalRpc<Result>(method, args)
    const channel = new Channel('browser:test', backend.api)
    try {
      await channel.init()
      await expect(channel.setApprovalMode('full_access')).rejects.toThrow('offline')
      await channel.setApprovalMode('request_approval')
      expect(update).toHaveBeenLastCalledWith({
        source: 'browser:test',
        conversation: 5,
        mode: 'request_approval'
      })
    } finally {
      channel.destroy()
    }
  })

  it.each([false, true])(
    'discards a superseded approval update (RPC failure: %s)',
    async (fails) => {
      const old = conversation({ status: 'completed' })
      let accepted!: (output: AgentOutput) => void
      const agentRun = vi
        .fn<(input: AgentInput) => Promise<AgentOutput>>()
        .mockImplementationOnce(
          () =>
            new Promise<AgentOutput>((resolve) => {
              accepted = resolve
            })
        )
        .mockResolvedValue({ content: '', usage: old.usage, conversation: old._id })
      const backend = createBackend({ conversations: [old], agentRun })
      const finish = vi.fn(async (_applied: boolean) => {})
      backend.api.agentRun = async (input) => ({
        output: await backend.agentRun(input),
        ...(input.prompt === '/new first' ? { id: 'first-submission', finish } : {})
      })
      const originalRpc = backend.api.rpc
      const updates: unknown[] = []
      let release!: () => void
      backend.api.rpc = async <Result>(method: string, args: unknown[]): Promise<Result> => {
        if (method !== 'set_approval_mode') return originalRpc<Result>(method, args)
        updates.push(args[0])
        if (updates.length === 2) {
          await new Promise<void>((resolve) => {
            release = resolve
          })
          if (fails) throw new Error('obsolete update failed')
        }
        return { applied: true } as Result
      }
      const channel = new Channel('browser:test', backend.api)
      try {
        const first = channel.sendPrompt('/new first', [])
        await vi.waitFor(() => expect(agentRun).toHaveBeenCalledTimes(1))
        await channel.setApprovalMode('request_approval')
        accepted({ content: '', usage: old.usage, conversation: old._id })
        await vi.waitFor(() => expect(updates).toHaveLength(2))

        await channel.sendPrompt('/new', [])
        expect(channel.canChangeMemoryMode).toBe(true)
        channel.setMemoryMode('off')
        expect(channel.memoryMode).toBe('off')
        release()
        await first

        expect(channel.conversationId).toBe(0)
        expect(channel.messageGroups).toEqual([])
        expect(channel.memoryMode).toBe('off')
        expect(channel.canChangeMemoryMode).toBe(true)
        expect(backend.statusUpdates).not.toContain('approval mode update failed')
        expect(finish).toHaveBeenCalledWith(true)
      } finally {
        release?.()
        channel.destroy()
      }
    }
  )

  it('does not overwrite preferences changed in another chat with a cached local selection', async () => {
    const agentRun = vi.fn(async (_input: AgentInput) => ({
      content: '',
      usage: conversation().usage,
      conversation: 5
    }))
    const backend = createBackend({
      conversations: [conversation({ status: 'completed' })],
      sourceState: { c: 5 },
      agentRun
    })
    const originalRpc = backend.api.rpc
    const update = vi.fn().mockResolvedValue({ applied: true })
    backend.api.rpc = async <Result>(method: string, args: unknown[]): Promise<Result> =>
      method === 'set_approval_mode' ? update(args[0]) : originalRpc<Result>(method, args)
    const channel = new Channel('browser:test', backend.api)
    try {
      await channel.init()
      await channel.setApprovalMode('full_access')
      backend.api.requestExtra = async () => ({ approval_mode: 'request_approval' })
      await channel.sendPrompt('new message after changing preferences elsewhere', [])
      expect(agentRun).toHaveBeenCalledWith(
        expect.objectContaining({
          meta: expect.objectContaining({ approval_mode: 'request_approval' })
        })
      )
      expect(update).toHaveBeenCalledTimes(1)
    } finally {
      channel.destroy()
    }
  })
})

it('uses the reply id for one spoken submission only', async () => {
  const agentRun = vi.fn(async (_input: AgentInput) => ({
    content: '',
    usage: conversation().usage,
    conversation: 5
  }))
  const backend = createBackend({
    conversations: [conversation({ status: 'completed' })],
    sourceState: { c: 5 },
    agentRun
  })
  const channel = new Channel('browser:test', backend.api)
  try {
    await channel.init()
    ;(await channel.sendPrompt('speak', [], 'reply-id'))?.close()
    ;(await channel.sendPrompt('silent', []))?.close()
    expect(agentRun.mock.calls[0][0].meta).toMatchObject({
      source: 'browser:test',
      voice_reply: true,
      voice_stream: 'reply-id'
    })
    expect(agentRun.mock.calls[1][0].meta).not.toHaveProperty('voice_stream')
    expect(agentRun.mock.calls[1][0].meta).not.toHaveProperty('voice_reply')
  } finally {
    channel.destroy()
  }
})

describe('Channel memory mode', () => {
  it.each(
    (['off', 'no_store'] as const).flatMap((mode) =>
      ['continue', '/stop', '/cancel'].map((prompt) => ({ mode, prompt }))
    )
  )(
    'preserves the server $mode policy for $prompt before history restoration finishes',
    async ({ mode, prompt }) => {
      const saved = conversation({ status: 'completed', extra: { memory_policy: { mode } } })
      const agentRun = vi.fn(async (input: AgentInput) => {
        if (input.meta?.memory_mode && input.meta.memory_mode !== mode)
          throw new Error('Change memory mode in a new conversation with /new')
        return { content: '', usage: saved.usage, conversation: saved._id }
      })
      const backend = createBackend({
        conversations: [saved],
        sourceState: { c: saved._id },
        agentRun
      })
      const originalRpc = backend.api.rpc
      let release!: () => void
      let restoring = false
      backend.api.rpc = async <Result>(method: string, args: unknown[]): Promise<Result> => {
        const input = args[0] as { args?: { type?: string } } | undefined
        if (method === 'tool_call' && input?.args?.type === 'GetConversation' && !restoring) {
          restoring = true
          await new Promise<void>((resolve) => {
            release = resolve
          })
        }
        return originalRpc<Result>(method, args)
      }
      const channel = new Channel('browser:test', backend.api)
      const initializing = channel.init()
      try {
        await vi.waitFor(() => expect(restoring).toBe(true))
        expect(channel.conversationId).toBe(0)
        expect(channel.canChangeMemoryMode).toBe(false)
        await channel.sendPrompt(prompt, [])
        expect(agentRun).toHaveBeenCalledWith(expect.objectContaining({ prompt }))
        expect(channel.memoryMode).toBe(mode)
      } finally {
        release?.()
        await initializing
        channel.destroy()
      }
    }
  )

  it('defaults to enabled, lets a fresh chat toggle without /new, and leaves implicit creation to the daemon', async () => {
    const agentRun = vi.fn(async () => ({ content: '', usage: conversation().usage }))
    const backend = createBackend({ agentRun })
    const channel = new Channel('browser:test', backend.api)
    try {
      expect(channel.memoryMode).toBe('standard')
      expect(channel.canChangeMemoryMode).toBe(true)
      // Toggling off and back on in a fresh chat leaves no implicit /new prefix or override.
      channel.setMemoryMode('off')
      channel.setMemoryMode('standard')
      await channel.sendPrompt('hello', [])
      expect(agentRun).toHaveBeenCalledWith(
        expect.objectContaining({
          prompt: 'hello',
          meta: expect.not.objectContaining({ memory_mode: expect.anything() })
        })
      )
    } finally {
      channel.destroy()
    }
  })

  it.each(['standard', 'no_store', 'off'] as const)(
    'restores the persisted %s policy, locks the switch, and never prepends /new on follow-ups',
    async (mode) => {
      const saved = conversation({ status: 'completed', extra: { memory_policy: { mode } } })
      const agentRun = vi.fn(async (_input: AgentInput) => ({
        content: '',
        usage: saved.usage,
        conversation: saved._id
      }))
      const backend = createBackend({
        conversations: [saved],
        sourceState: { c: saved._id },
        agentRun
      })
      const channel = new Channel('browser:test', backend.api)
      try {
        await channel.init()
        expect(channel.memoryMode).toBe(mode)
        expect(channel.canChangeMemoryMode).toBe(false)
        channel.setMemoryMode(mode === 'off' ? 'standard' : 'off')
        expect(channel.memoryMode).toBe(mode)
        await channel.sendPrompt('continue', [])
        const input = agentRun.mock.calls[0]?.[0] as AgentInput | undefined
        expect(input?.prompt).toBe('continue')
        expect(input?.meta?.memory_mode).toBeUndefined()
        expect(channel.memoryMode).toBe(mode)
      } finally {
        channel.destroy()
      }
    }
  )

  it.each([false, true])(
    'applies memory mode in a fresh chat and after bare /new without prepending /new (native transport: %s)',
    async (native) => {
      const inputs: AgentInput[] = []
      let nextId = 5
      const backend = createBackend({})
      backend.agentRun = async (input) => {
        inputs.push(input)
        if (input.prompt.trim() === '/new') {
          const detachedId = nextId - 1
          backend.sourceState = { c: detachedId, s: 'cancelled', f: true }
          return { content: '', usage: conversation().usage, conversation: detachedId }
        }
        const id = nextId++
        const mode = input.meta?.memory_mode || 'standard'
        backend.conversations.set(
          id,
          conversation({
            _id: id,
            status: 'completed',
            extra: { memory_policy: { mode } }
          })
        )
        backend.sourceState = { c: id, s: 'completed' }
        return { content: '', usage: conversation().usage, conversation: id }
      }
      if (native)
        backend.api.agentRun = async (input) => ({ output: await backend.agentRun(input) })
      const channel = new Channel('browser:test', backend.api)
      try {
        expect(channel.canChangeMemoryMode).toBe(true)
        channel.setMemoryMode('off')
        await channel.sendPrompt('private first message', [])
        expect(inputs.at(-1)).toMatchObject({
          prompt: 'private first message',
          meta: { memory_mode: 'off', source: 'browser:test' }
        })
        expect(channel.memoryMode).toBe('off')
        expect(channel.canChangeMemoryMode).toBe(false)

        // Existing conversation locks the switch; manual bare /new unlocks it.
        channel.setMemoryMode('standard')
        expect(channel.memoryMode).toBe('off')
        await channel.sendPrompt('/new', [])
        expect(channel.conversationId).toBe(0)
        expect(channel.canChangeMemoryMode).toBe(true)
        // Re-syncing while the source is marked fresh keeps the chat empty and unlocked.
        await channel.init({ force: true })
        expect(channel.conversationId).toBe(0)
        expect(channel.canChangeMemoryMode).toBe(true)

        channel.setMemoryMode('standard')
        await channel.sendPrompt('back to standard', [])
        expect(inputs.at(-1)?.prompt).toBe('back to standard')
        expect(inputs.at(-1)?.meta?.memory_mode).toBeUndefined()
        expect(channel.memoryMode).toBe('standard')
        expect(channel.canChangeMemoryMode).toBe(false)
      } finally {
        channel.destroy()
      }
    }
  )

  it('keeps an off memory selection across failed delivery and bare /new without prepending /new', async () => {
    const old = conversation({ status: 'completed', extra: { memory_policy: { mode: 'off' } } })
    const next = conversation({
      _id: 6,
      status: 'completed',
      extra: { memory_policy: { mode: 'off' } }
    })
    const agentRun = vi
      .fn<(input: AgentInput) => Promise<AgentOutput>>()
      .mockRejectedValueOnce(new Error('daemon unreachable'))
      .mockResolvedValueOnce({ content: '', usage: old.usage, conversation: old._id })
      .mockResolvedValueOnce({ content: '', usage: next.usage, conversation: next._id })
    const backend = createBackend({
      conversations: [old, next],
      sourceState: { c: 0 },
      agentRun
    })
    const channel = new Channel('browser:test', backend.api)
    try {
      channel.setMemoryMode('off')
      await expect(channel.sendPrompt('private message', [])).rejects.toThrow('daemon unreachable')
      expect(channel.memoryMode).toBe('off')
      expect(channel.canChangeMemoryMode).toBe(true)
      await channel.sendPrompt('/new', [])
      expect(channel.canChangeMemoryMode).toBe(true)
      expect(channel.conversationId).toBe(0)
      const attachment = {
        id: 'file',
        name: 'note.txt',
        resource: { name: 'note.txt', tags: ['text'] }
      }
      await channel.sendPrompt('', [attachment])
      expect(agentRun.mock.calls[2]?.[0]).toMatchObject({
        prompt: '',
        resources: [attachment.resource],
        meta: { memory_mode: 'off' }
      })
      expect(channel.memoryMode).toBe('off')
      expect(channel.canChangeMemoryMode).toBe(false)
    } finally {
      channel.destroy()
    }
  })

  it.each(['cancelled', 'failed'] as const)(
    'never prepends /new when continuing after a %s conversation',
    async (interruptedStatus) => {
      const interrupted = conversation({
        status: interruptedStatus,
        failed_reason: interruptedStatus === 'failed' ? 'interrupted' : undefined,
        extra: { memory_policy: { mode: 'off' } }
      })
      const agentRun = vi.fn(async (_input: AgentInput) => ({
        content: '',
        usage: interrupted.usage,
        conversation: interrupted._id
      }))
      const backend = createBackend({
        conversations: [interrupted],
        sourceState: { c: interrupted._id, s: interruptedStatus },
        agentRun
      })
      const channel = new Channel('browser:test', backend.api)
      try {
        await channel.init()
        expect(channel.canChangeMemoryMode).toBe(false)
        await channel.sendPrompt('继续', [])
        expect(agentRun).toHaveBeenCalledWith(
          expect.objectContaining({
            prompt: '继续',
            meta: expect.objectContaining({ conversation: interrupted._id })
          })
        )
        expect(agentRun.mock.calls[0]?.[0]?.meta?.memory_mode).toBeUndefined()
      } finally {
        channel.destroy()
      }
    }
  )

  it('keeps session controls on the current conversation without sending memory_mode', async () => {
    const saved = conversation({ status: 'working' })
    const agentRun = vi.fn(async (_input: AgentInput) => ({
      content: '',
      usage: saved.usage,
      conversation: saved._id
    }))
    const backend = createBackend({
      conversations: [saved],
      sourceState: { c: saved._id, s: 'working' },
      agentRun
    })
    const channel = new Channel('browser:test', backend.api)
    try {
      await channel.init()
      for (const command of ['/stop', '/cancel']) {
        await channel.sendPrompt(command, [])
        expect(agentRun).toHaveBeenLastCalledWith(
          expect.objectContaining({
            prompt: command,
            meta: expect.objectContaining({ conversation: saved._id })
          })
        )
        expect(agentRun.mock.calls.at(-1)?.[0]?.meta?.memory_mode).toBeUndefined()
      }
    } finally {
      channel.destroy()
    }
  })

  it.each([
    '/goal plan',
    '/skill example run',
    '$example use this skill',
    '/tmp/project please inspect this folder',
    '/loop check the build every hour'
  ])('sends slash and skill prompts verbatim when memory is off in a fresh chat: %s', async (prompt) => {
    const agentRun = vi.fn(async (_input: AgentInput) => ({
      content: '',
      usage: conversation().usage
    }))
    const channel = new Channel('browser:test', createBackend({ agentRun }).api)
    try {
      channel.setMemoryMode('off')
      await channel.sendPrompt(prompt, [])
      expect(agentRun).toHaveBeenCalledWith(
        expect.objectContaining({
          prompt,
          meta: expect.objectContaining({ memory_mode: 'off' })
        })
      )
    } finally {
      channel.destroy()
    }
  })

  it('does not send a concurrent ordinary message while the first is in flight', async () => {
    let finish!: (output: AgentOutput) => void
    const agentRun = vi.fn(
      (_input: AgentInput) =>
        new Promise<AgentOutput>((resolve) => {
          finish = resolve
        })
    )
    const channel = new Channel('browser:test', createBackend({ agentRun }).api)
    try {
      channel.setMemoryMode('off')
      const first = channel.sendPrompt('first', [])
      await vi.waitFor(() => expect(agentRun).toHaveBeenCalledTimes(1))
      expect(agentRun.mock.calls[0]?.[0]?.prompt).toBe('first')
      expect(await channel.sendPrompt('second', [])).toBeNull()
      expect(agentRun).toHaveBeenCalledTimes(1)
      finish({ content: '', usage: conversation().usage })
      await first
    } finally {
      channel.destroy()
    }
  })
})

describe('Channel.sendPrompt', () => {
  it('keeps a duplicate follow-up visible in an idle conversation', async () => {
    const backend = createBackend({
      conversations: [conversation()],
      sourceState: { conv_id: 5, status: 'idle', timestamp: 1000 },
      agentRun: async () => ({
        content: '',
        usage: { input_tokens: 0, output_tokens: 0, cached_tokens: 0, requests: 1 },
        conversation: 5,
        session: 'sess-1'
      })
    })
    const channel = new Channel('browser:test', backend.api)
    await channel.init()

    try {
      await channel.sendPrompt('继续', [])

      const group = channel.messageGroups.find((existing) => existing._id === 5)
      const last = group?.messages[group.messages.length - 1]
      expect(last?.text).toBe('继续')
      expect(last?.role).toBe('user')
      expect(last?.pending).toBe(true)
      // The old history copy is still in place.
      expect(group?.messages.filter((message) => message.text === '继续')).toHaveLength(2)
    } finally {
      channel.destroy()
    }
  })

  it('does not resurrect the old conversation after a bare /new', async () => {
    const backend = createBackend({
      conversations: [conversation()],
      sourceState: { conv_id: 5, status: 'idle', timestamp: 1000 },
      agentRun: async () => ({
        content: '',
        usage: { input_tokens: 0, output_tokens: 0, cached_tokens: 0, requests: 1 },
        // The daemon answers a bare /new with the detached conversation id.
        conversation: 5
      })
    })
    const channel = new Channel('browser:test', backend.api)
    await channel.init()
    expect(channel.messageGroups).toHaveLength(1)

    try {
      await channel.sendPrompt('/new', [])

      expect(channel.messageGroups).toHaveLength(0)
      expect(channel.conversationId).toBe(0)
      expect(backend.statusUpdates[backend.statusUpdates.length - 1]).toBe('ready')
    } finally {
      channel.destroy()
    }
  })

  it('removes optimistic messages and rethrows when delivery fails', async () => {
    const backend = createBackend({
      agentRun: async () => {
        throw new Error('daemon unreachable')
      }
    })
    const channel = new Channel('browser:test', backend.api)

    await expect(channel.sendPrompt('hello there', [])).rejects.toThrow('daemon unreachable')

    expect(channel.messageGroups).toHaveLength(0)
    expect(backend.statusUpdates[backend.statusUpdates.length - 1]).toBe('request failed')
  })

  it.each([
    ['extension RPC', 'cli:/tmp/project/', '/tmp/project', false],
    ['desktop CLI chat', 'cli:/tmp/project/', '/tmp/project', true],
    ['desktop folder chat', 'desktop:chat-1', '/tmp/desktop-project', true]
  ] as const)(
    'registers again after grants are lost in %s',
    async (_, source, workspace, native) => {
      const grants = new Set<string>()
      const events: string[] = []
      const backend = createBackend({
        registerWorkspace: async (path) => {
          // Registration must finish before the submission starts.
          await Promise.resolve()
          grants.add(path)
          events.push(`register ${path}`)
        },
        agentRun: async ({ prompt }) => {
          if (prompt !== '/stop' && prompt !== '/cancel') {
            expect(grants.has(workspace)).toBe(true)
          }
          events.push(`run ${prompt}`)
          return {
            content: '',
            usage: { input_tokens: 0, output_tokens: 0, cached_tokens: 0, requests: 1 }
          }
        }
      })
      if (source.startsWith('desktop:')) {
        backend.api.requestExtra = async () => ({ conversation: 0, workspace })
      }
      if (native) {
        backend.api.agentRun = vi.fn(async (input) => {
          expect(input.meta).toMatchObject({ source, workspace })
          return { output: await backend.agentRun(input) }
        })
      }
      const channel = new Channel(source, backend.api)

      try {
        await channel.sendPrompt('hello', [])
        // Restart/expiry drops the daemon's grants while the same chat stays open.
        grants.clear()
        await channel.sendPrompt('again', [])
        // Control commands must still reach the daemon without a live grant.
        grants.clear()
        await channel.sendPrompt('/stop', [])
        await channel.sendPrompt('/cancel', [])

        expect(backend.registered).toEqual([workspace, workspace])
        expect(events).toEqual([
          `register ${workspace}`,
          'run hello',
          `register ${workspace}`,
          'run again',
          'run /stop',
          'run /cancel'
        ])
        if (native) expect(backend.api.agentRun).toHaveBeenCalledTimes(4)
      } finally {
        channel.destroy()
      }
    }
  )

  it('keeps the prompt unsent when its folder cannot be registered', async () => {
    const backend = createBackend({
      agentRun: async () => {
        throw new Error('agent_run must not be reached')
      },
      registerWorkspace: async (workspace) => {
        throw new Error(`cannot resolve workspace ${workspace}`)
      }
    })
    const channel = new Channel('cli:/tmp/moved', backend.api)

    await expect(channel.sendPrompt('hello', [])).rejects.toThrow(
      'cannot resolve workspace /tmp/moved'
    )

    expect(backend.rpcCalls.some((call) => call.method === 'agent_run')).toBe(false)
    expect(channel.messageGroups).toHaveLength(0)
    channel.destroy()
  })

  it('delivers follow-up turn output to the voice poller of an already polled conversation', async () => {
    const now = Date.now()
    const idleConversation = conversation({ updated_at: now, created_at: now - 1000 })
    const turnUsage = { input_tokens: 0, output_tokens: 0, cached_tokens: 0, requests: 1 }
    const backend = createBackend({
      conversations: [idleConversation],
      sourceState: { conv_id: 5, status: 'idle', timestamp: now },
      agentRun: async () => ({
        content: '',
        usage: turnUsage,
        conversation: 5,
        session: 'sess-1'
      })
    })
    backend.deltaQueue.push(
      // First tick right after init: nothing new yet.
      { _id: 5, messages: [], artifacts: [], status: 'idle', usage: turnUsage, updated_at: now },
      // Next tick: the follow-up turn's messages have landed.
      {
        _id: 5,
        messages: [
          { role: 'user', content: [{ type: 'Text', text: '继续' }], timestamp: now + 1 },
          {
            role: 'assistant',
            content: [{ type: 'Text', text: '收到，继续处理。' }],
            timestamp: now + 2
          }
        ],
        artifacts: [],
        status: 'idle',
        usage: turnUsage,
        updated_at: now + 2
      }
    )
    const channel = new Channel('browser:test', backend.api)
    await channel.init()

    // Keep the poll loop from sleeping so the test stays fast and deterministic.
    const wakeTimer = setInterval(() => channel.wakePolling(), 5)
    try {
      const poller = await channel.sendPrompt('继续', [])
      expect(poller).not.toBeNull()

      const spoken: string[] = []
      for await (const message of poller!) {
        spoken.push(message.text)
      }
      // Only the assistant reply is delivered (no user echo), and the poller
      // finishes at the turn boundary instead of waiting for conversation end.
      expect(spoken).toEqual(['收到，继续处理。'])
    } finally {
      clearInterval(wakeTimer)
      channel.destroy()
    }
  })

  it('places /steer follow-ups into the submit group when no conversation is active', async () => {
    let resolveRun: ((output: AgentOutput) => void) | null = null
    const backend = createBackend({
      agentRun: () =>
        new Promise<AgentOutput>((resolve) => {
          resolveRun = resolve
        })
    })
    const channel = new Channel('browser:test', backend.api)

    try {
      const pending = channel.sendPrompt('/steer focus on tests', [])
      const submitGroup = channel.messageGroups.find(
        (group) => group._id === SubmitMessageConversationId
      )
      expect(submitGroup?.messages[0]?.text).toBe('/steer focus on tests')
      expect(submitGroup?.messages[0]?.pending).toBe(true)

      await vi.waitFor(() => expect(resolveRun).toBeTruthy())
      resolveRun!({
        content: '',
        usage: { input_tokens: 0, output_tokens: 0, cached_tokens: 0, requests: 1 }
      })
      await pending
    } finally {
      channel.destroy()
    }
  })
})
