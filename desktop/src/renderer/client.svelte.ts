import { SvelteMap } from 'svelte/reactivity'
import { Channel, type AgentSubmission } from '$lib/anda/client/channel.svelte'
import { SkillsApi } from '$lib/anda/client/skills'
import { McpApi } from '$lib/anda/client/mcp'
import { BookmarksApi } from '$lib/anda/client/bookmarks.svelte'
import { QuickPrompts } from '$lib/anda/client/quick-prompts.svelte'
import { ResourceCache } from '$lib/anda/client/resources'
import { VoiceSession } from '$lib/anda/client/voice-session.svelte'
import { IslandVoiceController } from './island-voice.svelte'
import { computerPillCopy } from '../shared/computer-pill-i18n'
import { parsePromptCommand } from '$lib/anda/client/commands'
import type { ComposerQuote } from '$lib/anda/chat/quotes'
import { workspaceFromCliSource } from '$lib/anda/client/workspace'
import { normalizeSettings } from '$lib/service-worker/settings'
import { setClientPlatform } from '$lib/anda/client/platform'
import { normalizeUiLanguage } from '$lib/i18n'
import {
  daemonToolCall,
  emptyModelState,
  fetchDaemonModelState,
  respondDaemonAction,
  selectDaemonModel,
  type ActionResponseInput,
  type DaemonApi
} from '$lib/anda/client/daemon'
import type {
  ActionApiOutput,
  AgentInput,
  AgentOutput,
  ChatAttachment,
  Resource,
  RpcOutput,
  SettingsState,
  SourceStateMap,
  ToolOutput,
  ModelState,
  VoiceRecordingInput
} from '$lib/anda/client/types'
import {
  defaultPreferences,
  type Preferences,
  type DaemonView,
  type PendingSubmission,
  type UpdateStatus,
  type UpdateOffer,
  type ChatEntry
} from '../shared/contract'
import { needsModelSetup } from '../shared/model-setup'
import type { PanelTab, PanelWindowEvent } from '../shared/panels'
import { loadMessages } from './messages'

export class DesktopClient extends EventTarget implements DaemonApi {
  preferences = $state<Preferences>(structuredClone(defaultPreferences))
  connection = $state<DaemonView>({
    connected: false,
    home: '',
    baseUrl: '',
    binary: null
  })
  pending = $state<PendingSubmission[]>([])
  platform = $state('darwin')
  ready = $state(false)
  sending = $state(false)
  status = $state('connecting')
  systemMessage = $state<{ kind: 'info' | 'error'; text: string } | null>(null)
  updateStatus = $state<UpdateStatus | null>(null)
  /** The download or restart the status bar offers. */
  updateOffer = $state<UpdateOffer | null>(null)
  updateDialogOpen = $state(false)
  modelSetupOpen = $state(false)
  modelSetupAcknowledged = $state(false)
  activeChannel = $state<Channel | null>(null)
  modelState = $state<ModelState>(emptyModelState())
  view = $state('chat')
  /** Workbench panels open in windows of their own. */
  panelWindows = $state<PanelTab[]>([])
  /** A server an `anda://mcp/install` link offered, waiting for the MCP page to show it. */
  mcpInstall = $state<{ name: string; config: string } | null>(null)
  jumpMessage = $state('')
  incomingDraft = $state<{
    id: string
    text: string
    createdAt: number
  } | null>(null)
  readonly channels = new SvelteMap<string, Channel>()
  readonly skills = new SkillsApi(this)
  readonly mcp = new McpApi(this)
  readonly resources = new ResourceCache(this)
  readonly voice = new VoiceSession(this, {
    send: async () => ({ result: { available: false } as never })
  })
  readonly islandVoice: IslandVoiceController
  /** The voice turn the island started last, so it shows only its own replies. */
  private islandTurn = -1
  voiceConfigRequested = $state(0)
  readonly quickPrompts = new QuickPrompts(
    {
      get: (keys) => window.anda.storageGet(keys),
      set: (items) => window.anda.storageSet($state.snapshot(items))
    },
    (text) => this.fail(text)
  )
  readonly bookmarks = new BookmarksApi(this, {
    activeSource: () => this.activeSource,
    bookmarkRequestMeta: async (bookmark) => ({
      ...this.requestExtra(bookmark.source),
      source: bookmark.source,
      conversation: bookmark.conversation
    }),
    reportError: (error) => this.fail(error)
  })
  private refreshTimer?: ReturnType<typeof setInterval>
  private eventRevision = 0
  private eventRefresh?: ReturnType<typeof setTimeout>
  private unsubscribe?: () => void
  private asrDeltaListeners = new Set<(id: string, text: string) => void>()
  private prefWrites: Promise<unknown> = Promise.resolve()
  private seenStatuses = new Map<string, string>()

  constructor() {
    super()
    this.islandVoice = new IslandVoiceController({
      authorized: () => this.authorized,
      capabilities: () => this.voice.capabilities,
      speaking: () => this.voice.speaking && this.voice.isCurrent(this.islandTurn),
      refreshCapabilities: () => this.voice.refreshCapabilities(),
      openSpeechInput: (signal, caption) => this.voice.openTranscription(signal, caption),
      warmSpeechInput: () => this.voice.warmTranscription(),
      stopSpeaking: () => this.voice.stopSpeaking(),
      duckSpeaking: () => this.voice.duckSpeaking(),
      unduckSpeaking: () => this.voice.unduckSpeaking(),
      playCommitCue: () => this.voice.playCommitCue(),
      sendVoiceTurn: (recording) => {
        // An IM chat keeps its original sender and reply route: speak to a new chat instead.
        if (this.readOnly) this.newChat()
        this.islandTurn = this.voice.beginTurn()
        return this.sendVoiceTurn(recording, this.islandTurn)
      },
      report: (state) => {
        void window.anda?.reportIslandVoice?.(state).catch(() => {})
      },
      unavailableMessage: () => {
        const copy = computerPillCopy(this.preferences.language)
        return this.authorized ? copy.voiceUnavailable : copy.voiceOffline
      }
    })
  }
  private receiptRecovery: Promise<void> = Promise.resolve()
  private activeSubmissions = new Set<string>()
  private channelSwitchEpoch = 0
  private ephemeralWorkspace = $state<string | undefined>()
  private draftTimer?: ReturnType<typeof setTimeout>
  private drafts = new Map<
    string,
    { text: string; attachments: ChatAttachment[]; quotes?: ComposerQuote[] }
  >()
  getDraft(source: string): {
    text: string
    attachments: ChatAttachment[]
    quotes?: ComposerQuote[]
  } {
    return (
      this.drafts.get(source) || {
        text: this.preferences.drafts[source] || '',
        attachments: [],
        quotes: []
      }
    )
  }
  saveDraft(
    source: string,
    draft: { text: string; attachments: ChatAttachment[]; quotes?: ComposerQuote[] }
  ): void {
    const previous = this.drafts.get(source)
    if (
      previous?.text === draft.text &&
      previous.attachments === draft.attachments &&
      previous.quotes === draft.quotes
    )
      return
    this.drafts.set(source, draft)
    if (draft.text) this.preferences.drafts[source] = draft.text
    else delete this.preferences.drafts[source]
    clearTimeout(this.draftTimer)
    this.draftTimer = setTimeout(() => {
      void this.savePreferences({
        drafts: { ...this.preferences.drafts }
      }).catch((error) => this.fail(error))
    }, 350)
  }
  get authorized(): boolean {
    return this.connection.connected
  }
  get needsModelSetup(): boolean {
    return needsModelSetup(this.connection)
  }
  private get modelSetupStorageKey(): string {
    return `andaModelSetupAcknowledged:${this.connection.home}`
  }
  async dismissModelSetup(): Promise<void> {
    this.modelSetupAcknowledged = true
    try {
      // A first message can be drafted before a chat has ever been submitted.
      // Keep that source reachable and flush its draft before leaving setup.
      if (this.preferences.drafts[this.activeSource]) {
        clearTimeout(this.draftTimer)
        await this.savePreferences({
          activeSource: this.activeSource,
          drafts: { ...this.preferences.drafts }
        })
      }
      await window.anda.storageSet({ [this.modelSetupStorageKey]: true })
    } finally {
      this.modelSetupOpen = false
    }
  }
  get activeSource(): string {
    return this.activeChannel?.source || ''
  }
  get readOnly(): boolean {
    return this.activeSource.includes(':reply_target:')
  }
  get workspace(): string | undefined {
    return (
      this.preferences.chats.find((c) => c.source === this.activeSource)?.workspace ||
      workspaceFromCliSource(this.activeSource) ||
      this.ephemeralWorkspace
    )
  }
  get settings(): SettingsState {
    // A capability marker for shared views; the actual bearer never leaves Main.
    return normalizeSettings({
      baseUrl: this.connection.baseUrl || 'http://127.0.0.1:8042',
      token: this.authorized || this.connection.needsSetup ? 'native-session' : '',
      appearanceTheme: this.preferences.theme,
      submitKeyMode: this.preferences.submitKeyMode,
      approvalMode: this.preferences.approvalMode
    })
  }
  private initPromise?: Promise<void>
  init(_options?: { conversations?: boolean }): Promise<void> {
    return (this.initPromise ||= this.initialize())
  }
  private async initialize(): Promise<void> {
    const bootstrap = await window.anda.bootstrap()
    this.preferences = bootstrap.preferences
    this.platform = bootstrap.platform
    document.documentElement.dataset.platform = bootstrap.platform
    document.documentElement.toggleAttribute('data-fullscreen', bootstrap.fullScreen)
    this.connection = bootstrap.daemon
    const setupStorage = await window.anda.storageGet([this.modelSetupStorageKey])
    this.modelSetupAcknowledged = setupStorage[this.modelSetupStorageKey] === true
    this.pending = bootstrap.pending
    this.updateStatus = bootstrap.update
    this.updateOffer = bootstrap.updateOffer
    this.updateDialogOpen = bootstrap.updateRequested || bootstrap.update?.phase === 'running'
    this.panelWindows = bootstrap.panelWindows
    const language = normalizeUiLanguage(this.preferences.language || navigator.language) || 'en'
    this.preferences.language = language
    await loadMessages(language)
    setClientPlatform({
      chatgpt: (request) => window.anda.chatgpt(request),
      openExternal: (url) => window.anda.openExternal(url),
      settings: async () => this.settings,
      saveSettings: async (settings) => {
        await this.savePreferences({
          theme: settings.appearanceTheme,
          approvalMode: settings.approvalMode || 'on_risk',
          submitKeyMode: settings.submitKeyMode
        })
      },
      rpc: (method, params) => this.rpc(method, params),
      config: (method, content, revision) => window.anda.config(method, content, revision),
      storage: {
        get: (keys) => window.anda.storageGet(keys),
        set: (items) => window.anda.storageSet($state.snapshot(items))
      },
      printHtml: (html) => window.anda.printHtml(html),
      openChat: () => this.consumeNavigation()
    })
    this.unsubscribe = window.anda.onEvent((event) => {
      if (event.type === 'connection') {
        const was = this.authorized
        const previousInstance = this.connection.instanceId
        this.connection = event.value as DaemonView
        this.eventRevision++
        for (const channel of this.channels.values()) channel.wakePolling()
        const daemonChanged =
          Boolean(this.connection.instanceId) &&
          Boolean(previousInstance) &&
          this.connection.instanceId !== previousInstance
        // Nothing can hear a microphone that stays open here.
        if (was && !this.authorized) void this.islandVoice.handleCommand('cancel')
        if (this.authorized && (!was || daemonChanged))
          void this.refresh().catch((error) => this.fail(error))
      } else if (event.type === 'update') {
        this.systemMessage = { kind: 'info', text: String(event.value) }
      } else if (event.type === 'update-status') {
        this.updateStatus = event.value as UpdateStatus
      } else if (event.type === 'update-offer') {
        this.updateOffer = event.value as UpdateOffer | null
      } else if (event.type === 'preferences') {
        // Another window changed these; this one keeps its own in-flight changes.
        this.preferences = { ...this.preferences, ...(event.value as Partial<Preferences>) }
      } else if (event.type === 'panel-window') {
        const { tab, open } = event.value as PanelWindowEvent
        this.panelWindows = open
          ? [...new Set([...this.panelWindows, tab])]
          : this.panelWindows.filter((shown) => shown !== tab)
      } else if (event.type === 'fullscreen') {
        document.documentElement.toggleAttribute('data-fullscreen', event.value === true)
      } else if (event.type === 'state') {
        this.eventRevision++
        for (const channel of this.channels.values()) channel.wakePolling()
        clearTimeout(this.eventRefresh)
        this.eventRefresh = setTimeout(() => {
          void this.refreshChannels()
            .then(() => this.activeChannel?.syncChangedState())
            .catch((error) => this.fail(error))
        }, 80)
      } else if (event.type === 'voice-asr-delta') {
        const delta = event.value as { id?: unknown; text?: unknown } | undefined
        if (typeof delta?.id === 'string' && typeof delta?.text === 'string') {
          for (const listener of this.asrDeltaListeners) listener(delta.id, delta.text)
        }
      } else if (event.type === 'island-voice') {
        const cmd = (event.value as { command?: unknown } | undefined)?.command
        if (cmd === 'configure') {
          this.voiceConfigRequested++
        } else if (cmd === 'toggle' || cmd === 'continuous' || cmd === 'cancel') {
          void this.islandVoice.handleCommand(cmd)
        }
      } else if (event.type === 'submissions') {
        this.pending = event.value as PendingSubmission[]
        if (this.ready) void this.restoreReceipts()
      } else if (event.type === 'navigate' && typeof event.value === 'string')
        void this.switchChannel(event.value)
      else if (event.type === 'mcp-install' && event.value) {
        this.mcpInstall = event.value as { name: string; config: string }
        this.view = 'mcp'
      } else if (event.type === 'menu') {
        if (event.value === 'new-chat') this.newChat()
        if (event.value === 'settings') this.view = 'settings'
        if (event.value === 'updates') this.updateDialogOpen = true
      }
    })
    await this.quickPrompts.load()
    for (const chat of this.preferences.chats) this.ensureChannel(chat.source)
    if (this.preferences.activeSource) await this.switchChannel(this.preferences.activeSource)
    else this.newChat()
    if (this.authorized) await this.refresh()
    this.ready = true
    await this.restoreReceipts()
    this.refreshTimer = setInterval(() => {
      if (this.authorized && !this.connection.liveEvents)
        void this.refreshChannels().catch(() => {})
    }, 15_000)
    // Native menu actions may have created this window before its listener existed.
    await window.anda.ready()
  }
  private requestExtra(source = this.activeSource): Record<string, unknown> {
    const workspace =
      this.preferences.chats.find((c) => c.source === source)?.workspace ||
      workspaceFromCliSource(source) ||
      (source === this.activeSource ? this.ephemeralWorkspace : undefined)
    return {
      source,
      browser_client: 'anda_desktop',
      language: this.preferences.language,
      approval_mode: this.preferences.approvalMode,
      ...(workspace ? { workspace } : {})
    }
  }
  private restoreReceipts(): Promise<void> {
    const recovery = this.receiptRecovery.catch(() => {}).then(() => this.consumeReceipts())
    this.receiptRecovery = recovery
    return recovery
  }
  private async consumeReceipts(): Promise<void> {
    for (const pending of this.pending) {
      if (this.activeSubmissions.has(pending.id)) continue
      if (!['completed', 'failed'].includes(pending.state)) continue
      try {
        const receipt = await window.anda.readSubmission(pending.id)
        if (!receipt || !['completed', 'failed'].includes(receipt.state)) continue
        const output =
          receipt.state === 'failed'
            ? { failed_reason: receipt.error || 'Submission failed' }
            : (receipt.result as Partial<AgentOutput>)
        await this.ensureChannel(pending.source).restoreSubmission(
          pending.id,
          output || {},
          pending.time
        )
        await window.anda.acknowledgeSubmission(pending.id)
        this.pending = this.pending.filter((p) => p.id !== pending.id)
        if (this.systemMessage?.text.includes('SUBMISSION_UNKNOWN')) this.systemMessage = null
      } catch (error) {
        this.fail(error)
      }
    }
  }
  private async submit(input: AgentInput): Promise<AgentSubmission> {
    const id = crypto.randomUUID()
    this.activeSubmissions.add(id)
    const release = () => {
      this.activeSubmissions.delete(id)
      void this.restoreReceipts()
    }
    try {
      const output = await window.anda.rpc<AgentOutput>('agent_run', [$state.snapshot(input)], id)
      return {
        id,
        output,
        finish: async (applied) => {
          try {
            if (applied) {
              await window.anda.acknowledgeSubmission(id)
              // The main process's own list update may arrive after this.
              this.pending = this.pending.filter((p) => p.id !== id)
            }
          } finally {
            release()
          }
        }
      }
    } catch (error) {
      release()
      throw error
    }
  }
  private ensureChannel(source: string): Channel {
    let channel = this.channels.get(source)
    if (!channel) {
      channel = new Channel(source, {
        stateRevision: () =>
          this.authorized && this.connection.liveEvents ? this.eventRevision : undefined,
        activeChannel: () => (document.hidden ? null : this.activeSource),
        requestExtra: async () => this.requestExtra(source),
        agentRun: (input) => this.submit(input),
        rpc: (method, params) => this.rpc(method, params),
        updateStatus: (status, message) => {
          if (this.activeSource === source) {
            this.status = status
            if (message) this.systemMessage = message
          }
          this.trackStatus(source, status)
        }
      })
      this.channels.set(source, channel)
    }
    return channel
  }
  /**
   * Notices a task finishing, whether a poll or a source-state refresh saw it:
   * the chat moves up and reads as unread unless it is in front of the user.
   */
  private trackStatus(source: string, status: string): void {
    // A client-side sync or send says nothing about the task itself.
    if (status === 'syncing' || status === 'sending') return
    const previous = this.seenStatuses.get(source)
    this.seenStatuses.set(source, status)
    if (
      !previous ||
      !['working', 'submitted'].includes(previous) ||
      !['completed', 'failed', 'idle'].includes(status)
    )
      return
    void window.anda.notify(
      source,
      this.title(source),
      status === 'failed' ? 'Task needs attention' : 'Anda has a new response'
    )
    const entry = this.preferences.chats.find((c) => c.source === source)
    if (!entry) return
    const now = Date.now()
    const seen = this.activeSource === source && this.view === 'chat' && !document.hidden
    void this.updateChat(source, {
      updatedAt: now,
      readAt: seen ? now : (entry.readAt ?? entry.updatedAt)
    }).catch((error) => this.fail(error))
  }
  /** Records that the user has seen a chat; only writes when it was unread. */
  markRead(source: string): void {
    const entry = this.preferences.chats.find((c) => c.source === source)
    if (!entry || entry.readAt === undefined || entry.updatedAt <= entry.readAt) return
    void this.updateChat(source, { readAt: Date.now() }).catch((error) => this.fail(error))
  }
  /** Whether the open chat has never been sent, so its folder can still change. */
  get isNewChat(): boolean {
    return !this.preferences.chats.some((c) => c.source === this.activeSource)
  }
  /** Points a chat that has not been sent yet at another folder, keeping its draft. */
  setNewChatWorkspace(workspace: string | undefined): void {
    if (this.isNewChat) this.ephemeralWorkspace = workspace
    else this.newChat(workspace)
  }
  title(source: string): string {
    const title = this.preferences.chats.find((c) => c.source === source)?.title
    if (title) return title
    const workspace = workspaceFromCliSource(source)
    return workspace
      ? workspace.split(/[\\/]/).filter(Boolean).at(-1) || workspace
      : source.startsWith('desktop:')
        ? 'New chat'
        : source
  }
  newChat(workspace?: string): void {
    this.voice.stopSpeaking()
    this.channelSwitchEpoch++
    this.incomingDraft = null
    this.ephemeralWorkspace = workspace
    this.activeChannel = this.ensureChannel(`desktop:${crypto.randomUUID()}`)
    this.status = 'ready'
    this.view = 'chat'
    this.systemMessage = null
  }
  async switchChannel(source: string): Promise<void> {
    if (source !== this.activeSource) this.voice.stopSpeaking()
    const epoch = ++this.channelSwitchEpoch
    const channel = this.ensureChannel(source)
    this.incomingDraft = null
    this.ephemeralWorkspace = undefined
    this.view = 'chat'
    this.activeChannel = channel
    this.status = channel.status
    this.systemMessage = null
    const workspace =
      this.preferences.chats.find((c) => c.source === source)?.workspace ||
      workspaceFromCliSource(source)
    // A moved folder or a paused runtime must not hide the chat's history;
    // sending registers the workspace again and reports that error there.
    if (workspace && this.authorized)
      await this.rpc('register_workspace', [workspace]).catch((error) => {
        if (epoch === this.channelSwitchEpoch) this.fail(error)
      })
    if (epoch !== this.channelSwitchEpoch) return
    await this.savePreferences({ activeSource: source })
    if (this.authorized && epoch === this.channelSwitchEpoch) {
      await channel.init()
      channel.wakePolling()
    }
  }
  async refresh(): Promise<void> {
    await Promise.allSettled([
      this.refreshChannels(),
      this.refreshModelState(),
      this.voice.refreshCapabilities()
    ])
    await this.activeChannel?.init({ force: true })
  }
  async refreshChannels(): Promise<void> {
    const {
      output: { result: states }
    } = await this.toolCall<RpcOutput<SourceStateMap>>('conversations_api', {
      type: 'ListSourceState'
    })
    const added: ChatEntry[] = []
    for (const [source, state] of Object.entries(states || {})) {
      const channel = this.ensureChannel(source)
      channel.setSourceState(state)
      // Without live events a background chat is never polled; its state is all we see.
      if (source !== this.activeSource) this.trackStatus(source, channel.status)
      if (
        this.connection.liveEvents &&
        source !== this.activeSource &&
        ['working', 'submitted'].includes(state.s || state.status || '')
      )
        void channel.syncChangedState().catch(() => {})
      if (!this.preferences.chats.some((c) => c.source === source)) {
        const now = Date.now()
        added.push({ source, title: this.title(source), updatedAt: now, readAt: now })
      }
    }
    // Appended to the current list, which a task finishing above may have just updated.
    if (added.length) await this.savePreferences({ chats: [...this.preferences.chats, ...added] })
  }
  async savePreferences(patch: Partial<Preferences>): Promise<void> {
    const approvalChanged = patch.approvalMode !== undefined
    this.preferences = { ...this.preferences, ...patch }
    const snapshot = $state.snapshot(patch)
    const write = this.prefWrites.catch(() => {}).then(() => window.anda.preferences(snapshot))
    this.prefWrites = write
    await Promise.all([
      write,
      approvalChanged && this.authorized && !this.readOnly
        ? this.activeChannel?.setApprovalMode(this.preferences.approvalMode)
        : undefined
    ])
  }
  async updateChat(source: string, patch: Partial<ChatEntry>): Promise<void> {
    const chats = this.preferences.chats.map((c) => (c.source === source ? { ...c, ...patch } : c))
    await this.savePreferences({ chats })
  }
  sendPrompt(prompt: string, attachments: ChatAttachment[], speak = false): Promise<void> {
    return this.sendToChannel(this.activeChannel, this.workspace, prompt, attachments, speak)
  }
  sendPromptToSource(
    source: string,
    prompt: string,
    attachments: ChatAttachment[] = []
  ): Promise<void> {
    const channel =
      this.channels.get(source) ?? (source === this.activeSource ? this.activeChannel : null)
    const workspace =
      this.preferences.chats.find((c) => c.source === source)?.workspace ||
      workspaceFromCliSource(source) ||
      (source === this.activeSource ? this.ephemeralWorkspace : undefined)
    return this.sendToChannel(channel, workspace, prompt, attachments, false)
  }
  private async sendToChannel(
    channel: Channel | null,
    workspace: string | undefined,
    prompt: string,
    attachments: ChatAttachment[],
    speak: boolean,
    voiceTurn?: number,
    signal?: AbortSignal
  ): Promise<void> {
    if (!channel || !this.authorized) throw new Error('Connect to the local daemon before sending')
    const ownsSending =
      channel === this.activeChannel && !this.sending && parsePromptCommand(prompt)?.kind !== 'side'
    if (ownsSending) this.sending = true
    const turn = voiceTurn ?? (speak ? this.voice.beginTurn() : undefined)
    const onPlaybackError = () =>
      this.fail('Speech playback is unavailable. Configure a daemon TTS provider in Settings.')
    try {
      const saveChat = !this.preferences.chats.some((c) => c.source === channel.source)
        ? this.savePreferences({
            chats: [
              ...this.preferences.chats,
              {
                source: channel.source,
                title: prompt.replace(/^\/new\s+/, '').slice(0, 70) || 'New chat',
                workspace,
                updatedAt: Date.now(),
                readAt: Date.now()
              }
            ],
            ...(channel === this.activeChannel ? { activeSource: channel.source } : {})
          })
        : Promise.resolve()
      const [, reply] = await Promise.all([
        saveChat,
        speak && turn !== undefined ? this.voice.prepareReply(turn, 'anda') : Promise.resolve(false)
      ])
      if (signal?.aborted) return
      if (typeof reply === 'string' && turn !== undefined) {
        this.voice.startPreparedReply(turn, onPlaybackError)
      }
      const poll = await channel.sendPrompt(prompt, attachments, reply)
      if (speak && poll && turn !== undefined) {
        void this.voice.followReplies(poll, turn, 'anda', onPlaybackError)
      } else poll?.close()
      const now = Date.now()
      await this.updateChat(channel.source, {
        updatedAt: now,
        ...(this.activeSource === channel.source && !document.hidden ? { readAt: now } : {})
      })
    } catch (error) {
      this.fail(error)
      // Main has already pushed the unknown submission in a `submissions` event.
      if (String(error).includes('SUBMISSION_UNKNOWN')) {
        channel.clearConversation()
        await channel.init()
      }
      throw error
    } finally {
      if (turn !== undefined) this.voice.discardPrepared(turn)
      if (ownsSending) this.sending = false
    }
  }
  async stopActiveTask(): Promise<void> {
    this.voice.stopSpeaking()
    if (
      this.sending ||
      this.activeChannel?.sending ||
      ['working', 'submitted', 'sending'].includes(this.activeChannel?.status || '')
    )
      (await this.activeChannel?.sendPrompt('/stop', []))?.close()
  }
  async respondAction(input: ActionResponseInput): Promise<ActionApiOutput> {
    const output = await respondDaemonAction(this, input, {
      ...this.requestExtra(),
      conversation: this.activeChannel?.conversationId || 0
    })
    for (const channel of this.channels.values()) {
      channel.applyActionResponse(output)
      channel.wakePolling()
    }
    return output
  }
  loadResource(resource: Resource): Promise<Resource | null> {
    return this.resources.load(resource)
  }
  /** `reload` has the daemon re-read its configured models first, picking up
   * providers added or changed since it started. */
  async refreshModelState(reload = false): Promise<void> {
    this.modelState = await fetchDaemonModelState(this, reload)
  }
  async refreshAfterConfigChange(): Promise<void> {
    // Setup can become ready after saving. Offline edits must preserve a stopped daemon.
    if (this.connection.needsSetup) this.connection = await window.anda.connect()
    if (this.authorized) {
      await Promise.allSettled([this.refreshModelState(), this.voice.refreshCapabilities()])
    }
  }
  async setActiveModel(name: string): Promise<void> {
    this.modelState = await selectDaemonModel(this, name)
  }
  async sendVoiceTurn(
    recording: VoiceRecordingInput,
    turn = this.voice.beginTurn()
  ): Promise<void> {
    // A first voice turn can outlive the selection and its unsaved workspace.
    const channel = this.activeChannel
    const workspace = this.workspace
    const text =
      recording.transcript?.trim() || (await this.voice.transcribe(recording)).text.trim()
    if (text && !recording.signal?.aborted) {
      const wirePrompt =
        channel &&
        ['working', 'submitted', 'sending'].includes(channel.status) &&
        !text.startsWith('/')
          ? `/steer ${text}`
          : text
      await this.sendToChannel(
        channel,
        workspace,
        wirePrompt,
        [],
        recording.ttsEnabled,
        turn,
        recording.signal
      )
    }
  }
  toolCall<Result>(
    name: string,
    args: Record<string, unknown>,
    resources: Resource[] = [],
    meta?: Record<string, unknown>
  ): Promise<ToolOutput<Result>> {
    return daemonToolCall<Result>((m, p) => this.rpc(m, p), name, args, resources, meta)
  }
  onVoiceAsrDelta(listener: (id: string, text: string) => void): () => void {
    this.asrDeltaListeners.add(listener)
    return () => {
      this.asrDeltaListeners.delete(listener)
    }
  }
  rpc<Result>(method: string, params: unknown[]): Promise<Result> {
    return window.anda.rpc<Result>(method, $state.snapshot(params))
  }
  fail(error: unknown): void {
    this.systemMessage = {
      kind: 'error',
      text: error instanceof Error ? error.message : String(error)
    }
  }
  async consumeNavigation(): Promise<void> {
    const state = await window.anda.storageGet([
      'andaBookmarkJumpRequest',
      'andaPromptDraftRequest'
    ])
    this.view = 'chat'
    const request = state.andaBookmarkJumpRequest as
      | {
          bookmark?: {
            source: string
            message_id: string
            conversation: number
          }
          createdAt?: number
        }
      | undefined
    const bookmark = request?.bookmark
    if (bookmark && (request?.createdAt || 0) > Date.now() - 5 * 60_000) {
      await this.switchChannel(bookmark.source)
      await this.activeChannel?.loadConversationForJump(bookmark.conversation)
      this.jumpMessage = bookmark.message_id
    }
    const draft = state.andaPromptDraftRequest as
      { id: string; text: string; createdAt: number } | undefined
    if (draft && draft.createdAt > Date.now() - 5 * 60_000) this.incomingDraft = draft
    await window.anda.storageSet({ andaBookmarkJumpRequest: null, andaPromptDraftRequest: null })
  }
  dispose(): void {
    this.islandVoice.dispose()
    this.voice.dispose()
    this.asrDeltaListeners.clear()
    clearTimeout(this.eventRefresh)
    clearTimeout(this.draftTimer)
    clearInterval(this.refreshTimer)
    this.unsubscribe?.()
    for (const channel of this.channels.values()) channel.destroy()
  }
}
