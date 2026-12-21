import {
  errorToError,
  errorToMessage,
  isTransientWebSocketError
} from '$lib/service-worker/settings'
import { isImmediatePromptCommand, parsePromptCommand } from './commands'
import {
  applyActionResponseToGroups,
  conversationToGroup,
  conversationNoticeKind,
  mergeKnownActionState,
  type NormalizedMessageCache,
  normalizeMessages
} from './conversations'
import { PollConversation } from './poll-conversation'
import { workspaceFromCliSource } from './workspace'
import type {
  AgentInput,
  AgentOutput,
  ApprovalMode,
  ActionApiOutput,
  ChatAttachment,
  ChatMessage,
  ContextUsage,
  Conversation,
  ConversationDelta,
  ConversationStatus,
  MessageGroup,
  MemoryMode,
  PlanStep,
  RequestMeta,
  RpcOutput,
  SourceState,
  ToolInput,
  ToolOutput,
  Usage
} from './types'
import { SubmitMessageConversationId } from './types'

const pollingIntervalMs = 3000
// An idle session only changes on outside events (a scheduled follow-up, a
// background subagent's result), so unchanged idle ticks back off to this.
const maxIdlePollingIntervalMs = 30_000
// A subscriber waiting for a turn that never visibly starts (no working status,
// no assistant message) is released after this many idle poll ticks.
const maxIdlePollTicksForTurn = 10
// Mirrors the daemon's MAX_CONVERSATION_CHAIN. Following `child` skips the poll
// sleep, so a malformed chain must not turn polling into an unbounded loop.
const maxConversationChain = 64

// A consumer of one prompt turn's assistant output (e.g. voice TTS). The poll
// loop is shared per conversation; each sendPrompt registers its own
// subscriber, which finishes at the turn boundary instead of conversation end.
interface PollSubscriber {
  poller: PollConversation
  conversationId: number
  sawWorking: boolean
  deliveredAssistant: boolean
  idleTicks: number
  nextOffset: number
}

// Outcome of one poll tick. `next` carries the child conversation the session
// was continued in, which the loop follows instead of stopping.
interface PollTick {
  continue: boolean
  changed?: boolean
  next?: Conversation
}

export interface AgentSubmission {
  output: AgentOutput
  id?: string
  /** Release the delivery after the channel has applied (or deliberately discarded) it. */
  finish?(applied: boolean): Promise<void>
}

export interface API {
  /** Present only while a caller-scoped invalidation subscription is live. */
  stateRevision?(): number | undefined
  activeChannel(): string | null
  requestExtra(): Promise<Record<string, unknown>>
  agentRun?(input: AgentInput): Promise<AgentSubmission>
  rpc<Result>(method: string, tupleArgs: unknown[]): Promise<Result>
  updateStatus(status: string, message: { kind: 'info' | 'error'; text: string } | null): void
}

export class Channel extends EventTarget {
  readonly source: string // client-side channel ID.
  // latest server-side session ID. A client-side channel will include one or more server-side sessions, and a conversation belongs to only one session.
  #session: string = $state('')
  // Daemon data is replaced, never mutated in place, so it is held raw: a deep
  // proxy would wrap every message and tool output the transcript renders.
  #sourceState: SourceState | undefined = $state.raw()
  #sourceStateAt = 0
  #messageCache: NormalizedMessageCache = new WeakMap()
  #restoreTimer: ReturnType<typeof setTimeout> | null = null
  #conversation: Conversation | null = $state.raw(null)
  #memoryMode: MemoryMode = $state('standard')
  // True when a non-standard memory mode was explicitly selected for this
  // fresh chat (or retained across a bare `/new`), so `init()` races on
  // existing chats never send the client's default `'standard'` mode.
  #memoryModeExplicit = false
  #approvalMode: ApprovalMode | undefined
  #approvalRevision = 0
  #approvalWrites: Promise<void> = Promise.resolve()
  #messageGroups: MessageGroup[] = $state.raw([])
  #sideMessages: ChatMessage[] = $state.raw([])
  #sending: boolean = $state(false)
  #loadingPrevious: boolean = $state(false)
  #pollingConversation: number = $state(0)
  #conversationAncestors: number[] = $state.raw([])
  #syncing: boolean = $state(false)
  #syncAt: number = 0
  #localMessageSeq: number = 0
  #sendEpoch: number = 0
  #pollWake: (() => void) | null = null
  #pollSubscribers = new Set<PollSubscriber>()
  #recoveredSubmissions = new Set<string>()
  #api: API

  constructor(source: string, api: API) {
    super()

    this.source = source
    this.#api = api
  }

  get hasPreviousConversations(): boolean {
    return this.#conversationAncestors.length > 0
  }

  get loadingPrevious(): boolean {
    return this.#loadingPrevious
  }

  get syncing(): boolean {
    return this.#syncing
  }

  get sending(): boolean {
    return this.#sending
  }

  get status(): string {
    if (this.#sending) {
      return 'sending'
    }
    if (this.#syncing) {
      return 'syncing'
    }

    const currentGroup = this.#messageGroups.find((group) => group.current)
    const lastGroup = this.#messageGroups[this.#messageGroups.length - 1]
    const sourceStatus =
      this.#sourceState?.f || this.#sourceState?.fresh
        ? 'ready'
        : this.#sourceState?.s || this.#sourceState?.status
    return (
      this.#conversation?.status ||
      currentGroup?.status ||
      lastGroup?.status ||
      sourceStatus ||
      'ready'
    )
  }

  /** Token usage of the latest conversation, which the daemon totals over its requests. */
  get usage(): Usage | undefined {
    return this.#conversation?.usage
  }

  /** The context the latest conversation's most recent model request filled. */
  get contextUsage(): ContextUsage | undefined {
    return this.#conversation?.context_usage
  }

  /** The steps of the request the agent is working on, if it keeps a plan. */
  get plan(): PlanStep[] | undefined {
    return this.#conversation?.plan
  }

  get conversationId(): number {
    if (this.#conversation?._id) return this.#conversation._id
    if (this.#sourceState?.f || this.#sourceState?.fresh) return 0
    return this.#sourceState?.c || this.#sourceState?.conv_id || 0
  }

  get hasConversation(): boolean {
    return Boolean(
      this.#conversation ||
        this.conversationId > 0 ||
        this.#messageGroups.some((group) => group._id > 0)
    )
  }

  get memoryMode(): MemoryMode {
    return this.#memoryMode
  }

  get canChangeMemoryMode(): boolean {
    return !this.#sending && !this.#syncing && !this.hasConversation
  }

  setMemoryMode(mode: MemoryMode): void {
    if (!this.canChangeMemoryMode || mode === this.#memoryMode) return
    this.#memoryMode = mode
    this.#memoryModeExplicit = mode !== 'standard'
  }

  async setApprovalMode(mode: ApprovalMode): Promise<void> {
    this.#approvalMode = mode
    this.#approvalRevision += 1
    // History may still be loading. With conversation 0 the daemon resolves
    // this source's live session; a fresh source simply has nothing to update.
    await this.syncApprovalMode()
  }

  private syncApprovalMode(conversation = this.conversationId): Promise<void> {
    // Serialize changes so a slow earlier request cannot undo the user's
    // latest selection. Reading the mode here also coalesces queued changes.
    const update = this.#approvalWrites
      .catch(() => {})
      .then(async () => {
        const mode = this.#approvalMode
        if (!mode) return
        await this.#api.rpc('set_approval_mode', [{ source: this.source, conversation, mode }])
        this.wakePolling()
      })
    this.#approvalWrites = update
    return update
  }

  get latestActivityAt(): number {
    let latest =
      this.#conversation?.updated_at || this.#sourceState?.t || this.#sourceState?.timestamp || 0
    for (const group of this.#messageGroups) {
      latest = Math.max(latest, group.updatedAt || group.createdAt || 0)
    }
    for (const message of this.#sideMessages) {
      latest = Math.max(latest, message.timestamp || 0)
    }
    return latest
  }

  get messageCount(): number {
    return this.#messageGroups.reduce((count, group) => count + group.messages.length, 0)
  }

  get messageGroups(): MessageGroup[] {
    return this.#messageGroups
  }

  get sideMessages(): ChatMessage[] {
    return this.#sideMessages
  }

  destroy(): void {
    this.clearConversationDisplay()
  }

  clearConversation(): void {
    this.clearConversationDisplay()
  }

  setSourceState(state: SourceState | undefined): void {
    this.#sourceState = state
    this.#sourceStateAt = Date.now()
  }

  async init(options: { force?: boolean } = {}): Promise<void> {
    if (this.#syncing) {
      return
    }
    const nowMs = Date.now()
    if (!options.force && nowMs - this.#syncAt < 60000) {
      return
    }

    this.#syncAt = nowMs
    this.#syncing = true
    const epoch = this.#sendEpoch
    const revision = this.#api.stateRevision?.()
    try {
      const state =
        (!options.force && nowMs - this.#sourceStateAt < 60000 ? this.#sourceState : undefined) ??
        (
          await this.toolCall<RpcOutput<SourceState>>({
            name: 'conversations_api',
            args: { type: 'GetSourceState' }
          })
        ).output.result
      if (epoch !== this.#sendEpoch) return
      const sourceConversationId = state.f || state.fresh ? 0 : state.c || state.conv_id || 0
      if (!sourceConversationId) {
        if (state.f || state.fresh) {
          this.setSourceState(state)
        }
        return
      }

      const conversations = await this.fetchConversationChain(sourceConversationId)
      if (conversations.length === 0 || epoch !== this.#sendEpoch) {
        return
      }

      const latest = conversations[conversations.length - 1]
      this.updateConversationChain(conversations)
      this.updateLatestConversation(latest)
      if (
        (latest.status === 'working' ||
          latest.status === 'submitted' ||
          latest.status === 'idle') &&
        latest.updated_at > Date.now() - 7 * 24 * 3600 * 1000
      ) {
        this.pollConversationLoop()
      }
      this.dispatchEvent(new CustomEvent('ChannelInitialized', { detail: { source: this.source } }))
    } catch (error) {
      if (epoch !== this.#sendEpoch) return
      this.#syncAt = 0
      this.#api.updateStatus('restore failed', { kind: 'error', text: errorToMessage(error) })
    } finally {
      if (epoch === this.#sendEpoch) {
        this.#syncing = false
        const latest = this.#api.stateRevision?.()
        if (latest !== undefined && latest !== revision) void this.init({ force: true })
      }
    }
  }

  async syncChangedState(): Promise<void> {
    if (this.#pollingConversation) {
      this.wakePolling()
      return
    }
    await this.init({ force: true })
  }

  async sendPrompt(
    prompt: string,
    attachments: ChatAttachment[],
    voiceReply: boolean | string = false
  ): Promise<PollConversation | null> {
    const command = parsePromptCommand(prompt)
    if (
      (this.#sending && !isImmediatePromptCommand(command)) ||
      (!prompt && attachments.length === 0)
    ) {
      return null
    }
    const sessionControl = command?.kind === 'stop' || command?.kind === 'cancel'
    const memoryMode = this.#memoryMode
    // Only send `memory_mode` for an explicit `/new` or an explicit non-default
    // selection on a fresh chat. Before history finishes loading, a zero local
    // ID can still resolve to an existing daemon session, and fresh sources
    // already default to `standard` on the daemon.
    const sendMemoryMode =
      !sessionControl &&
      (command?.kind === 'new' || (!this.hasConversation && this.#memoryModeExplicit))
    // A /side request runs a detached subagent and can take a long time; it
    // must not hold the sending flag and freeze the composer for other input.
    const ownsSendingFlag = (!this.#sending || command?.kind === 'new') && command?.kind !== 'side'
    if (ownsSendingFlag) {
      this.#sending = true
    }
    const resources = attachments.map((attachment) => attachment.resource)
    let sendEpoch = this.#sendEpoch
    const approvalRevision = this.#approvalRevision
    // A bare /new only detaches the current session; the daemon answers with
    // the old conversation id, which must not be re-fetched into the display
    // that was just cleared.
    const bareNew = command?.kind === 'new' && !command.prompt && attachments.length === 0
    const localMessageIds: string[] = []
    let delivered = false
    let submission: AgentSubmission | null = null
    let applied = false

    try {
      const poller = new PollConversation()
      if (command && command.kind === 'new') {
        // Keep a non-standard selection explicit after clearing the display so
        // a bare `/new` (or retry) preserves the displayed memory setting on
        // the next message without ever prepending `/new`.
        this.#memoryModeExplicit = memoryMode !== 'standard'
        this.clearConversationDisplay()
        sendEpoch = this.#sendEpoch
        if (ownsSendingFlag) {
          this.#sending = true
        }
        if (command.prompt || attachments.length) {
          localMessageIds.push(
            this.appendLocalMessage({
              role: 'user',
              text: command.prompt,
              conversation: SubmitMessageConversationId,
              attachments: attachments.length ? attachments : undefined
            })
          )
        }
      } else if (command && command.kind === 'side') {
        if (!command.prompt) {
          return null
        }

        const timestamp = Date.now()
        const sideId = this.nextLocalMessageId('m-side', SubmitMessageConversationId, timestamp)
        localMessageIds.push(sideId)
        this.#sideMessages = [
          ...this.#sideMessages,
          {
            id: sideId,
            role: 'user',
            text: command.prompt,
            conversation: SubmitMessageConversationId,
            attachments: attachments.length ? attachments : undefined,
            timestamp
          }
        ]
      } else if (
        command &&
        (command.kind === 'stop' || command.kind === 'cancel' || command.kind === 'steer')
      ) {
        // Anchor to the displayed conversation: these commands target the
        // session that the user is looking at, even when the local status is
        // stale. A failed delivery removes the message again below.
        localMessageIds.push(
          this.appendLocalMessage({
            role: 'user',
            text: command.prompt,
            conversation: this.#conversation?._id || SubmitMessageConversationId,
            attachments: attachments.length ? attachments : undefined
          })
        )
      } else {
        localMessageIds.push(
          this.appendLocalMessage({
            role: 'user',
            text: prompt,
            conversation: this.optimisticConversationId(),
            attachments: attachments.length ? attachments : undefined
          })
        )
      }

      this.#api.updateStatus('sending', null)

      const previousConversationId = this.#conversation?._id
      const previousMessageCount = this.#conversation?.messages?.length || 0
      const isRequestStale = () => sendEpoch !== this.#sendEpoch
      submission = await this.agentRun(
        {
          name: '',
          prompt,
          resources,
          ...(sendMemoryMode || voiceReply
            ? {
                meta: {
                  ...(sendMemoryMode ? { memory_mode: memoryMode } : {}),
                  ...(voiceReply ? { voice_reply: true } : {}),
                  ...(typeof voiceReply === 'string' ? { voice_stream: voiceReply } : {})
                }
              }
            : {})
        },
        isRequestStale
      )
      const output = submission?.output
      delivered = Boolean(output)
      if (!output || isRequestStale()) {
        applied = Boolean(output)
        poller.finish()
        return poller
      }

      this.#session = output.session || ''
      const conversationId = bareNew ? 0 : output.conversation || 0
      const hasConversation = conversationId > 0
      if (hasConversation) {
        if (this.#approvalRevision !== approvalRevision) {
          // A mode may have changed while this submission was creating or
          // joining the session with an older metadata snapshot.
          await this.syncApprovalMode(conversationId).catch((error) => {
            if (!isRequestStale()) {
              this.#api.updateStatus('approval mode update failed', {
                kind: 'error',
                text: errorToMessage(error)
              })
            }
          })
          // /new can supersede this submission while the control RPC waits.
          // Acknowledge its delivery without changing the new chat's state.
          if (isRequestStale()) {
            applied = true
            poller.finish()
            return poller
          }
        }
        if (sendMemoryMode && !output.failed_reason) {
          this.#memoryMode = memoryMode
          this.#memoryModeExplicit = false
        }
        this.subscribePoll(
          conversationId,
          poller,
          previousConversationId === conversationId ? previousMessageCount : 0
        )
        await this.restoreAcceptedConversation(conversationId, sendEpoch)
      }

      if (output.failed_reason) {
        this.appendSystemMessage(output.failed_reason)
        this.#api.updateStatus('failed', null)
        poller.finish()
      } else if (output.chat_history && output.chat_history.length > 0) {
        // side messages
        const timestamp = Date.now()
        const messages = output.chat_history.flatMap((message, index) =>
          normalizeMessages(message, {
            conversation: 0,
            index,
            fallbackTimestamp: timestamp
          })
        )

        const sideMessages = []
        for (const msg of this.#sideMessages) {
          if (msg.id.startsWith('m-side-') && messages.some((m) => sameMessageContent(m, msg))) {
            continue
          }
          sideMessages.push(msg)
        }
        this.#sideMessages = [...sideMessages, ...messages]
        poller.push(...messages.filter((message) => message.role === 'assistant'))
        this.#api.updateStatus('completed', null)
        poller.finish()
      } else if (!hasConversation) {
        this.#api.updateStatus(bareNew ? 'ready' : 'idle', null)
        poller.finish()
      }

      applied = true
      return poller
    } catch (error) {
      this.#api.updateStatus('request failed', { kind: 'error', text: errorToMessage(error) })
      if (!delivered) {
        // The prompt never reached the daemon: drop the optimistic messages
        // and rethrow so the composer can restore the draft for a retry.
        this.removeLocalMessages(localMessageIds)
        throw error
      }
      // Hard errors after acceptance are shown without resubmitting the prompt.
      return null
    } finally {
      if (ownsSendingFlag && sendEpoch === this.#sendEpoch) {
        this.#sending = false
      }
      if (applied && submission?.id) this.#recoveredSubmissions.add(submission.id)
      try {
        await submission?.finish?.(applied)
      } catch (error) {
        this.#api.updateStatus('receipt failed', { kind: 'error', text: errorToMessage(error) })
      }
    }
  }

  private async restoreAcceptedConversation(id: number, epoch: number): Promise<void> {
    try {
      const conversation = await this.fetchConversation(id)
      if (epoch !== this.#sendEpoch) return
      this.updateLatestConversation(conversation)
      this.broadcastPolledMessages(conversation)
      void this.pollConversationLoop()
      this.wakePolling()
    } catch (error) {
      if (epoch !== this.#sendEpoch) return
      if (!isTransientWebSocketError(error)) {
        this.finishPollSubscribers(id)
        throw error
      }
      this.#api.updateStatus('reconnecting', null)
      if (this.#restoreTimer) clearTimeout(this.#restoreTimer)
      this.#restoreTimer = setTimeout(() => {
        this.#restoreTimer = null
        if (epoch === this.#sendEpoch)
          void this.restoreAcceptedConversation(id, epoch).catch((error) => {
            this.#api.updateStatus('restore failed', { kind: 'error', text: errorToMessage(error) })
          })
      }, pollingIntervalMs)
    }
  }

  private async pollConversationLoop(): Promise<void> {
    const epoch = this.#sendEpoch
    let conversation = this.#conversation ? { ...this.#conversation } : null
    if (!conversation || this.#pollingConversation === conversation._id) {
      // A loop is already polling this conversation; it serves the
      // subscribers registered by follow-up prompts.
      return
    }

    this.#pollingConversation = conversation._id
    // Conversations this loop already walked. The chain is followed without
    // sleeping, so a cycle would otherwise spin into an unbounded request loop.
    const polled = new Set<number>([conversation._id])
    let quietIdleTicks = 0
    while (this.#pollingConversation === conversation._id && epoch === this.#sendEpoch) {
      const revision = this.#api.stateRevision?.()
      const tick = await this.pollConversationOnce(conversation, epoch, polled)
      if (tick.next) {
        // Ownership can change while a tick is in flight (a /new cleared the
        // display, or a newer prompt claimed the loop); never fork a second
        // loop onto the same conversation.
        if (this.#pollingConversation !== conversation._id || epoch !== this.#sendEpoch) {
          break
        }
        const previousId = conversation._id
        conversation = tick.next
        polled.add(conversation._id)
        this.#pollingConversation = conversation._id
        // The turn continues in the child, so its subscribers move along with
        // it instead of ending at the parent's terminal status.
        this.movePollSubscribers(previousId, conversation._id)
        this.updateLatestConversation({ ...conversation })
        continue
      }
      if (!tick.continue) {
        break
      }
      if (revision !== this.#api.stateRevision?.()) continue
      quietIdleTicks = conversation.status === 'idle' && !tick.changed ? quietIdleTicks + 1 : 0
      const baseMs =
        this.#api.activeChannel() === this.source ? pollingIntervalMs : pollingIntervalMs * 10
      const ms =
        revision !== undefined
          ? Infinity
          : Math.min(maxIdlePollingIntervalMs, baseMs * 2 ** Math.min(quietIdleTicks, 4))
      await this.pollIdle(ms)
    }

    // Release the lock so the same conversation can be polled again later
    // (e.g. when a follow-up prompt re-activates it after a terminal status).
    if (this.#pollingConversation === conversation._id) {
      this.#pollingConversation = 0
    }
    // Finish after the final refresh so consumers observe the settled state.
    this.finishPollSubscribers(conversation._id)
  }

  private subscribePoll(
    conversationId: number,
    poller: PollConversation,
    nextOffset: number
  ): void {
    this.#pollSubscribers.add({
      poller,
      conversationId,
      nextOffset,
      sawWorking: false,
      deliveredAssistant: false,
      idleTicks: 0
    })
  }

  // A compacted session keeps serving the same turn in its child conversation;
  // move that turn's subscribers so they end at the real turn boundary.
  private movePollSubscribers(from: number, to: number): void {
    for (const subscriber of this.#pollSubscribers) {
      if (subscriber.conversationId === from) {
        subscriber.conversationId = to
        subscriber.nextOffset = 0
      }
    }
  }

  private finishPollSubscribers(conversationId?: number): void {
    for (const subscriber of [...this.#pollSubscribers]) {
      if (conversationId !== undefined && subscriber.conversationId !== conversationId) {
        continue
      }
      subscriber.poller.finish()
      this.#pollSubscribers.delete(subscriber)
    }
  }

  // Fan polled messages out to every turn subscriber and finish those whose
  // turn has reached its boundary: the conversation went back to idle after
  // visibly working or after delivering assistant output. Terminal statuses
  // are left to the loop exit, which runs after the final full refresh.
  private broadcastPolledMessages(conversation: Conversation): void {
    const conversationId = conversation._id
    const status = conversation.status
    const terminal = isTerminalConversationStatus(status)
    for (const subscriber of [...this.#pollSubscribers]) {
      if (subscriber.conversationId !== conversationId) {
        continue
      }
      if (subscriber.poller.done) {
        this.#pollSubscribers.delete(subscriber)
        continue
      }
      const offset = subscriber.nextOffset
      const assistantMessages = (conversation.messages || [])
        .slice(offset)
        .flatMap((message, index) =>
          normalizeMessages(message, {
            conversation: conversationId,
            index: offset + index,
            fallbackTimestamp: conversation.updated_at,
            noticeKind: conversationNoticeKind(conversation, offset + index)
          })
        )
        .filter((message) => message.role === 'assistant')
      subscriber.nextOffset = Math.max(subscriber.nextOffset, conversation.messages?.length || 0)
      if (assistantMessages.length) {
        subscriber.poller.push(...assistantMessages)
        subscriber.deliveredAssistant = true
      }
      if (status === 'working' || status === 'submitted') {
        subscriber.sawWorking = true
        continue
      }
      if (terminal) {
        continue
      }
      subscriber.idleTicks += 1
      if (
        subscriber.sawWorking ||
        subscriber.deliveredAssistant ||
        subscriber.idleTicks >= maxIdlePollTicksForTurn
      ) {
        subscriber.poller.finish()
        this.#pollSubscribers.delete(subscriber)
      }
    }
  }

  // Sleep between poll ticks, but allow wakePolling() to cut the wait short
  // (new prompt submitted, channel re-activated, display cleared).
  private pollIdle(ms: number): Promise<void> {
    return new Promise((resolve) => {
      const finish = () => {
        clearTimeout(timer)
        if (this.#pollWake === finish) {
          this.#pollWake = null
        }
        resolve()
      }
      const timer = Number.isFinite(ms) ? setTimeout(finish, ms) : undefined
      this.#pollWake = finish
    })
  }

  wakePolling(): void {
    this.#pollWake?.()
  }

  /** Deliver a durable response after its original transport was lost. */
  async restoreSubmission(
    id: string,
    output: Partial<AgentOutput>,
    timestamp: number
  ): Promise<void> {
    if (this.#recoveredSubmissions.has(id)) return
    // The source may have advanced (/new or compaction) while a side request
    // ran. Restore its current state rather than navigating to a stale ID.
    await this.init({ force: true })
    if (output.failed_reason) this.appendSystemMessage(output.failed_reason)
    else if (output.chat_history?.length) {
      const messages = output.chat_history.flatMap((message, index) =>
        normalizeMessages(message, { conversation: 0, index, fallbackTimestamp: timestamp })
      )
      this.#sideMessages = [
        ...this.#sideMessages,
        ...messages.map((message, index) => ({ ...message, id: `recovered-${id}-${index}` }))
      ]
    }
    this.#recoveredSubmissions.add(id)
  }

  applyActionResponse(output: ActionApiOutput): void {
    const nextGroups = applyActionResponseToGroups(this.#messageGroups, output)
    if (nextGroups !== this.#messageGroups) {
      this.#messageGroups = nextGroups
    }
  }

  private async pollConversationOnce(
    conversation: Conversation,
    epoch: number,
    polled: Set<number>
  ): Promise<PollTick> {
    try {
      const {
        output: { result }
      } = await this.toolCall<RpcOutput<ConversationDelta>>({
        name: 'conversations_api',
        args: {
          type: 'GetConversationDelta',
          _id: conversation._id,
          messages_offset: conversation.messages?.length || 0,
          artifacts_offset: conversation.artifacts?.length || 0
        }
      })
      if (epoch !== this.#sendEpoch) {
        // The display was cleared (/new) while this request was in flight;
        // applying the stale result would resurrect the old conversation.
        return { continue: false }
      }

      const changed =
        result.messages.length > 0 ||
        result.artifacts.length > 0 ||
        conversation.status !== result.status ||
        conversation.updated_at !== result.updated_at ||
        conversation.failed_reason !== result.failed_reason ||
        conversation.child !== result.child ||
        JSON.stringify(conversation.usage) !== JSON.stringify(result.usage) ||
        JSON.stringify(conversation.context_usage) !== JSON.stringify(result.context_usage) ||
        JSON.stringify(conversation.plan) !== JSON.stringify(result.plan)
      if (result.messages.length)
        conversation.messages = [...(conversation.messages || []), ...result.messages]
      if (result.artifacts.length)
        conversation.artifacts = [...(conversation.artifacts || []), ...result.artifacts]
      conversation.status = result.status
      conversation.usage = result.usage
      conversation.context_usage = result.context_usage
      conversation.plan = result.plan
      conversation.failed_reason = result.failed_reason
      conversation.updated_at = result.updated_at
      conversation.child = result.child

      if (changed) this.updateLatestConversation({ ...conversation })
      this.broadcastPolledMessages(conversation)

      const terminal = isTerminalConversationStatus(conversation.status)
      if (terminal || this.hasPendingLocalAttachments(conversation._id)) {
        const refreshed = await this.fetchConversation(conversation._id)
        if (epoch !== this.#sendEpoch) {
          return { continue: false }
        }
        conversation.messages = refreshed.messages || []
        conversation.artifacts = refreshed.artifacts || []
        conversation.status = refreshed.status
        conversation.usage = refreshed.usage
        conversation.context_usage = refreshed.context_usage
        conversation.plan = refreshed.plan
        conversation.failed_reason = refreshed.failed_reason
        conversation.updated_at = refreshed.updated_at
        conversation.child = refreshed.child
        this.updateLatestConversation(refreshed)
        this.broadcastPolledMessages(conversation)
      }

      // Compaction closes the conversation and continues the same session in a
      // child; follow it so a running session keeps streaming instead of
      // freezing on the parent's terminal status.
      const next = await this.fetchChainedConversation(conversation, epoch, polled)
      if (next) {
        return { continue: true, next }
      }

      if (
        terminal ||
        conversation.status === 'completed' ||
        conversation.status === 'cancelled' ||
        conversation.status === 'failed'
      ) {
        return { continue: false }
      }
      return { continue: true, changed }
    } catch (error) {
      if (epoch !== this.#sendEpoch) return { continue: false }
      if (isTransientWebSocketError(error)) {
        this.#api.updateStatus('reconnecting', null)
        return { continue: true }
      }

      this.#api.updateStatus('poll failed', { kind: 'error', text: errorToMessage(error) })
      return { continue: false }
    }
  }

  // The child conversation that continues this session, if any. Runs inside the
  // poll tick's try block so a failed fetch follows the same retry policy: a
  // transient error retries on the next tick, a hard one stops the loop.
  private async fetchChainedConversation(
    conversation: Conversation,
    epoch: number,
    polled: Set<number>
  ): Promise<Conversation | null> {
    const childId = conversation.child || 0
    if (!childId) {
      return null
    }
    if (polled.has(childId)) {
      console.warn(`conversation child chain contains a cycle at ${childId}`)
      return null
    }
    if (polled.size >= maxConversationChain) {
      console.warn(`conversation child chain is longer than ${maxConversationChain}`)
      return null
    }

    const child = await this.fetchConversation(childId)
    return epoch === this.#sendEpoch ? child : null
  }

  private async requestMeta(): Promise<RequestMeta> {
    const extra = await this.#api.requestExtra()
    extra.source = this.source
    const workspace = workspaceFromCliSource(this.source)
    if (workspace) {
      extra.workspace = workspace
    }
    extra.conversation = this.#conversation?._id || 0
    return extra as RequestMeta
  }

  private async fetchConversation(conversationId: number): Promise<Conversation> {
    const {
      output: { result }
    } = await this.toolCall<RpcOutput<Conversation>>({
      name: 'conversations_api',
      args: { type: 'GetConversation', _id: conversationId }
    })
    return result
  }

  private async fetchConversationChain(conversationId: number): Promise<Conversation[]> {
    const conversations: Conversation[] = []
    const seen = new Set<number>()
    let nextId: number = conversationId

    while (nextId > 0) {
      if (seen.has(nextId)) {
        break
      }
      seen.add(nextId)
      const conversation = await this.fetchConversation(nextId)
      conversations.push(conversation)
      nextId = conversation.child || 0
    }

    return conversations
  }

  async loadPreviousConversations(): Promise<boolean> {
    if (this.#loadingPrevious || this.#conversationAncestors.length === 0) {
      return false
    }

    this.#loadingPrevious = true
    const epoch = this.#sendEpoch
    try {
      const {
        output: { result }
      } = await this.toolCall<RpcOutput<Conversation[]>>({
        name: 'conversations_api',
        args: {
          type: 'BatchGetConversations',
          ids: this.#conversationAncestors
        }
      })
      if (epoch !== this.#sendEpoch) return false
      this.updateConversationChain(result)
      return result.length > 0
    } catch (error) {
      if (epoch !== this.#sendEpoch) return false
      this.#api.updateStatus('history failed', { kind: 'error', text: errorToMessage(error) })
      return false
    } finally {
      if (epoch === this.#sendEpoch) this.#loadingPrevious = false
    }
  }

  /** Load one older conversation for a source jump without changing the active session. */
  async loadConversationForJump(conversationId: number): Promise<boolean> {
    if (!Number.isSafeInteger(conversationId) || conversationId <= 0) return false
    if (this.#messageGroups.some((group) => group._id === conversationId)) return true

    const epoch = this.#sendEpoch
    const conversation = await this.fetchConversation(conversationId)
    if (epoch !== this.#sendEpoch) return false

    const group = conversationToGroup(conversation, this.#messageCache)
    if (!group.messages.length) return false
    group.current = this.#conversation?._id === conversationId
    const groups = this.#messageGroups
      .filter((existing) => existing._id !== conversationId)
      .map((existing) =>
        group.current && existing.current ? { ...existing, current: false } : existing
      )
    groups.push(group)
    groups.sort((a, b) => a._id - b._id)
    this.#messageGroups = groups
    return true
  }

  private async agentRun(
    input: AgentInput,
    isStale?: () => boolean
  ): Promise<AgentSubmission | null> {
    const meta = await this.requestMeta()
    if (isStale?.()) {
      return null
    }
    input.meta = { ...input.meta, ...meta }
    // The daemon keeps directory registrations in memory, so a restart or
    // their 24-hour lifetime ends them while this chat stays open. Register
    // the directory again for every turn; stop and cancel start none and must
    // get through even when it no longer resolves.
    const workspace = typeof meta.workspace === 'string' ? meta.workspace : ''
    const command = parsePromptCommand(input.prompt)?.kind
    if (workspace && command !== 'stop' && command !== 'cancel') {
      await this.#api.rpc('register_workspace', [workspace])
      if (isStale?.()) {
        return null
      }
    }
    if (this.#api.agentRun) return this.#api.agentRun(input)
    return { output: await this.#api.rpc<AgentOutput>('agent_run', [input]) }
  }

  private async toolCall<Result>(input: ToolInput): Promise<ToolOutput<Result>> {
    const meta = await this.requestMeta()
    input.meta = { ...input.meta, ...meta }
    const rt = await this.#api.rpc<ToolOutput<Result>>('tool_call', [input])
    const error = (rt.output as any).error
    if (error != null) {
      throw errorToError(error)
    }
    return rt
  }

  private updateLatestConversation(conversation: Conversation): void {
    // Two writers race here (the poll loop and sendPrompt's fetch); a slower
    // response carrying an older snapshot must not shrink the displayed group.
    const current = this.#conversation
    if (
      current &&
      current._id === conversation._id &&
      conversation.updated_at < current.updated_at &&
      (conversation.messages?.length || 0) <= (current.messages?.length || 0)
    ) {
      return
    }

    this.#conversation = conversation
    const policy = conversation.extra?.memory_policy
    const mode = policy && typeof policy === 'object' && 'mode' in policy ? policy.mode : undefined
    this.#memoryMode = mode === 'off' || mode === 'no_store' ? mode : 'standard'
    this.#memoryModeExplicit = false
    this.#api.updateStatus(conversation.status, null)
    const group = conversationToGroup(conversation, this.#messageCache)
    const existingGroup = this.#messageGroups.find((existing) => existing._id === conversation._id)
    const submitGroup = this.#messageGroups.find(
      (existing) => existing._id === SubmitMessageConversationId
    )
    mergeKnownActionState(group, existingGroup)
    mergePendingLocalMessages(
      group,
      [existingGroup, submitGroup],
      knownServerMessageCount(existingGroup, group)
    )
    preserveMessageTimestamps(group, existingGroup)

    const idx = this.#messageGroups.findIndex((existing) => existing._id >= conversation._id)
    // Only the newest conversation is the current session: a chained child
    // leaves its parent group in place, which must give the flag up.
    const earlier = (idx >= 0 ? this.#messageGroups.slice(0, idx) : this.#messageGroups).map(
      (existing) => (existing.current ? { ...existing, current: false } : existing)
    )

    group.current = true
    this.#messageGroups = submitGroup ? [...earlier, group, submitGroup] : [...earlier, group]
    if (submitGroup) {
      this.removeSubmittedMessage((msg) => group.messages.some((m) => sameMessageContent(m, msg)))
    }
    this.#conversationAncestors = this.#messageGroups[0]?.ancestors || []
  }

  private hasPendingLocalAttachments(conversationId: number): boolean {
    const group = this.#messageGroups.find((group) => group._id === conversationId)
    return Boolean(
      group?.messages.some((message) => message.pending && (message.attachments?.length || 0) > 0)
    )
  }

  private updateConversationChain(conversations: Conversation[]): void {
    if (!conversations.length) {
      return
    }

    const existing = this.#messageGroups
    const incoming = conversations.map((conversation) =>
      conversationToGroup(conversation, this.#messageCache)
    )
    let i = 0
    let j = 0
    const merged: MessageGroup[] = []

    while (i < existing.length && j < incoming.length) {
      const a = existing[i]!
      const b = incoming[j]!

      if (a._id === b._id) {
        mergeKnownActionState(b, a)
        mergePendingLocalMessages(b, [a], knownServerMessageCount(a, b))
        preserveMessageTimestamps(b, a)
        merged.push(b)
        i++
        j++
      } else if (a._id < b._id) {
        merged.push(a)
        i++
      } else {
        merged.push(b)
        j++
      }
    }

    while (i < existing.length) merged.push(existing[i++]!)
    while (j < incoming.length) {
      const conv = incoming[j++]!
      merged.push(conv)
    }

    this.#conversationAncestors = merged[0]?.ancestors || []
    this.#messageGroups = merged
  }

  private clearConversationDisplay(): void {
    this.#sendEpoch += 1
    if (this.#restoreTimer) clearTimeout(this.#restoreTimer)
    this.#restoreTimer = null
    this.#sourceState = undefined
    this.#messageCache = new WeakMap()
    this.#session = ''
    this.#conversation = null
    this.#messageGroups = []
    this.#sending = false
    this.#loadingPrevious = false
    this.#pollingConversation = 0
    this.#syncing = false
    this.#syncAt = 0
    this.#conversationAncestors = []
    this.finishPollSubscribers()
    // Let a sleeping poll loop notice the epoch change and exit right away.
    this.wakePolling()
  }

  private appendSystemMessage(text: string): void {
    this.appendLocalMessage({
      role: 'system',
      text,
      conversation: this.#conversation?._id || SubmitMessageConversationId
    })
  }

  private appendLocalMessage(message: Omit<ChatMessage, 'id'>): string {
    const conversationId =
      message.conversation || this.#conversation?._id || SubmitMessageConversationId
    const timestamp = Date.now()
    const id = this.nextLocalMessageId('m', conversationId, timestamp)
    this.updateMessageGroupWith(conversationId, (group) => ({
      ...group,
      messages: [
        ...group.messages,
        { ...message, id, conversation: group._id, pending: true, timestamp }
      ]
    }))
    return id
  }

  private removeLocalMessages(ids: string[]): void {
    if (!ids.length) {
      return
    }
    const idSet = new Set(ids)
    this.#messageGroups = this.#messageGroups
      .map((group) =>
        group.messages.some((message) => idSet.has(message.id))
          ? { ...group, messages: group.messages.filter((message) => !idSet.has(message.id)) }
          : group
      )
      .filter((group) => group.messages.length > 0 || group._id !== SubmitMessageConversationId)
    if (this.#sideMessages.some((message) => idSet.has(message.id))) {
      this.#sideMessages = this.#sideMessages.filter((message) => !idSet.has(message.id))
    }
  }

  private optimisticConversationId(): number {
    return this.#conversation &&
      ['idle', 'submitted', 'working'].includes(this.#conversation.status)
      ? this.#conversation._id
      : SubmitMessageConversationId
  }

  private nextLocalMessageId(prefix: string, conversation: number, timestamp = Date.now()): string {
    this.#localMessageSeq += 1
    return `${prefix}-${conversation}-${timestamp}-${this.#localMessageSeq}`
  }

  private removeSubmittedMessage(isSubmitted: (msg: ChatMessage) => boolean): void {
    this.updateMessageGroupWith(SubmitMessageConversationId, (group) => ({
      ...group,
      messages: group.messages.filter((message) => !isSubmitted(message))
    }))
  }

  private updateMessageGroupWith(_id: number, fn: (group: MessageGroup) => MessageGroup) {
    const idx = this.#messageGroups.findIndex((group) => group._id === _id)
    if (idx >= 0) {
      this.#messageGroups = this.#messageGroups.with(idx, fn(this.#messageGroups[idx]!))
    } else {
      const nowMs = Date.now()
      const group = fn({
        _id,
        status: 'submitted',
        ancestors: [],
        createdAt: nowMs,
        updatedAt: nowMs,
        messages: [],
        current: _id === this.#conversation?._id
      })
      this.#messageGroups = [...this.#messageGroups, group]
    }
  }
}

function sameMessageContent(a: ChatMessage, b: ChatMessage): boolean {
  return a.role === b.role && a.text.trim() === b.text.trim()
}

// Number of messages in `existing` that the server already knows about: every
// non-pending message plus pending ones that share an id with the incoming
// server group (a message merged earlier but still awaiting attachment
// confirmation keeps its server id and occupies a server slot).
export function knownServerMessageCount(
  existing: MessageGroup | undefined,
  incoming: MessageGroup
): number {
  if (!existing) {
    return 0
  }
  const serverIds = new Set(incoming.messages.map((message) => message.id))
  return existing.messages.reduce(
    (count, message) => count + (!message.pending || serverIds.has(message.id) ? 1 : 0),
    0
  )
}

export function mergePendingLocalMessages(
  group: MessageGroup,
  localGroups: Array<MessageGroup | undefined>,
  minMatchIndex = 0
): void {
  const localMessages = localGroups
    .flatMap((localGroup) => localGroup?.messages || [])
    .filter((message) => message.pending)
  if (!localMessages.length) {
    return
  }

  const matched = new Set<ChatMessage>()
  const matchTargets = new Map<ChatMessage, string>()
  group.messages = group.messages.map((message, index) => {
    // A pending message that already carries this server message's id was
    // merged on an earlier pass (e.g. waiting for attachment confirmation);
    // always re-merge it so refreshed server data can settle it.
    let merged = message
    const sameIdLocal = localMessages.find(
      (local) => !matched.has(local) && local.id === message.id
    )
    if (sameIdLocal) {
      matched.add(sameIdLocal)
      matchTargets.set(sameIdLocal, message.id)
      merged = mergeServerAndLocalMessage(merged, sameIdLocal)
    }

    // Content-based matching is only allowed against server messages that
    // arrived after the local message was created. Matching older history
    // makes a freshly sent duplicate ("继续", "test", …) merge into an old
    // bubble and vanish from the bottom of the chat until the real server
    // copy lands seconds later.
    if (index < minMatchIndex) {
      return merged
    }
    const acceptedLocalMessages = findAcceptedLocalMessages(merged, localMessages, matched)
    if (!acceptedLocalMessages.length) {
      return merged
    }

    for (const local of acceptedLocalMessages) {
      matchTargets.set(local, merged.id)
    }
    return acceptedLocalMessages.reduce(mergeServerAndLocalMessage, merged)
  })

  const unmatched = localMessages.filter((message) => !matched.has(message))
  if (!unmatched.length) {
    return
  }

  group.messages = insertUnmatchedLocalMessages(
    group.messages,
    localMessages,
    unmatched,
    matchTargets
  )
  group.updatedAt = Math.max(group.updatedAt, ...unmatched.map((message) => message.timestamp || 0))
}

function insertUnmatchedLocalMessages(
  messages: ChatMessage[],
  localMessages: ChatMessage[],
  unmatched: ChatMessage[],
  matchTargets: Map<ChatMessage, string>
): ChatMessage[] {
  const merged = [...messages]
  for (const local of unmatched) {
    const anchorId = nextMatchedLocalTarget(localMessages, local, matchTargets)
    const anchorIndex = anchorId ? merged.findIndex((message) => message.id === anchorId) : -1
    const timestampIndex =
      anchorIndex < 0 ? firstMessageAfterTimestamp(merged, local.timestamp) : -1
    const insertIndex = anchorIndex >= 0 ? anchorIndex : timestampIndex
    if (insertIndex < 0) {
      merged.push(local)
    } else {
      merged.splice(insertIndex, 0, local)
    }
  }
  return merged
}

function nextMatchedLocalTarget(
  localMessages: ChatMessage[],
  local: ChatMessage,
  matchTargets: Map<ChatMessage, string>
): string {
  const index = localMessages.indexOf(local)
  for (let next = index + 1; next < localMessages.length; next += 1) {
    const target = matchTargets.get(localMessages[next]!)
    if (target) {
      return target
    }
  }
  return ''
}

function firstMessageAfterTimestamp(
  messages: ChatMessage[],
  timestamp: number | undefined
): number {
  if (!timestamp) {
    return -1
  }
  return messages.findIndex((message) =>
    Boolean(message.timestamp && message.timestamp > timestamp)
  )
}

// Messages without their own timestamp fall back to `conversation.updated_at`,
// which moves on every delta; keep the first-seen timestamp so rendered time
// labels do not drift across poll ticks.
export function preserveMessageTimestamps(
  group: MessageGroup,
  previous: MessageGroup | undefined
): void {
  if (!previous) {
    return
  }
  const seen = new Map<string, number | undefined>()
  for (const message of previous.messages) {
    seen.set(message.id, message.timestamp)
  }
  group.messages = group.messages.map((message) => {
    const timestamp = seen.get(message.id)
    return timestamp && timestamp !== message.timestamp ? { ...message, timestamp } : message
  })
}

function findAcceptedLocalMessages(
  server: ChatMessage,
  localMessages: ChatMessage[],
  matched: Set<ChatMessage>
): ChatMessage[] {
  const accepted: ChatMessage[] = []
  let remainingServerText = normalizedMessageText(server.text)
  let acceptedEmptyExact = false

  for (const local of localMessages) {
    if (matched.has(local) || local.role !== server.role) {
      continue
    }

    const localText = normalizedMessageText(local.text)
    if (sameMessageContent(server, local)) {
      if (!localText) {
        if (acceptedEmptyExact) {
          continue
        }
        acceptedEmptyExact = true
      } else {
        const index = remainingServerText.indexOf(localText)
        if (index < 0) {
          continue
        }
        remainingServerText =
          remainingServerText.slice(0, index) + remainingServerText.slice(index + localText.length)
      }
      matched.add(local)
      accepted.push(local)
      continue
    }

    if (server.role !== 'user' || !localText) {
      continue
    }

    const index = remainingServerText.indexOf(localText)
    if (index < 0) {
      continue
    }
    remainingServerText =
      remainingServerText.slice(0, index) + remainingServerText.slice(index + localText.length)
    matched.add(local)
    accepted.push(local)
  }

  return accepted
}

function normalizedMessageText(text: string): string {
  return text.trim().replace(/\s+/g, ' ')
}

function mergeServerAndLocalMessage(server: ChatMessage, local: ChatMessage): ChatMessage {
  const attachments = mergeAttachments(server.attachments || [], local.attachments || [])
  const missingLocalAttachments = (local.attachments || []).some(
    (attachment) => !hasMatchingAttachment(server.attachments || [], attachment)
  )

  return {
    ...server,
    attachments: attachments.length ? attachments : undefined,
    pending: missingLocalAttachments || undefined
  }
}

function mergeAttachments(server: ChatAttachment[], local: ChatAttachment[]): ChatAttachment[] {
  const merged = [...server]
  for (const localAttachment of local) {
    const idx = merged.findIndex((attachment) => sameAttachment(attachment, localAttachment))
    if (idx >= 0) {
      merged[idx] = mergeAttachment(merged[idx]!, localAttachment)
    } else {
      merged.push(localAttachment)
    }
  }
  return merged
}

function mergeAttachment(server: ChatAttachment, local: ChatAttachment): ChatAttachment {
  const resource = {
    ...local.resource,
    ...server.resource,
    tags: mergeTags(local.resource.tags, server.resource.tags),
    metadata: {
      ...(local.resource.metadata || {}),
      ...(server.resource.metadata || {})
    },
    blob: server.resource.blob || local.resource.blob,
    description: server.resource.description || local.resource.description
  }

  return {
    ...local,
    ...server,
    id: resource._id ? `resource-${resource._id}` : server.id || local.id,
    name: server.name || local.name,
    type: server.type || local.type,
    size: server.size || local.size,
    resource
  }
}

function hasMatchingAttachment(attachments: ChatAttachment[], target: ChatAttachment): boolean {
  return attachments.some((attachment) => sameAttachment(attachment, target))
}

function sameAttachment(a: ChatAttachment, b: ChatAttachment): boolean {
  if (a.id && b.id && a.id === b.id) {
    return true
  }
  if (a.resource._id && b.resource._id && a.resource._id === b.resource._id) {
    return true
  }
  if (a.resource.hash && b.resource.hash && a.resource.hash === b.resource.hash) {
    return true
  }
  if (a.resource.uri && b.resource.uri && a.resource.uri === b.resource.uri) {
    return true
  }

  const aType = a.type || a.resource.mime_type || ''
  const bType = b.type || b.resource.mime_type || ''
  const sizeMatches = a.size == null || b.size == null || a.size === b.size
  return a.name === b.name && sizeMatches && aType === bType
}

function mergeTags(a: string[] = [], b: string[] = []): string[] {
  return Array.from(new Set([...a, ...b].filter(Boolean)))
}

function isTerminalConversationStatus(status: Conversation['status']): boolean {
  return status === 'completed' || status === 'cancelled' || status === 'failed'
}
