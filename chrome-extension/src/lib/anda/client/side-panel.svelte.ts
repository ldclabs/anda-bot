import {
  browserSession,
  connectionKey,
  daemonStateChangedMessageType,
  daemonVoiceAsrDeltaMessageType,
  loadSettings,
  settingsKeys,
  defaultSettings,
  errorToMessage,
  normalizeApprovalMode,
  normalizeSettings,
  websocketUrl
} from '$lib/service-worker/settings'
import { SvelteMap } from 'svelte/reactivity'
import { BookmarksApi } from './bookmarks.svelte'
import { Channel, type API } from './channel.svelte'
import {
  daemonToolCall,
  emptyModelState,
  fetchDaemonModelState,
  respondDaemonAction,
  selectDaemonModel,
  type ActionResponseInput,
  type DaemonApi
} from './daemon'
import { QuickPrompts } from './quick-prompts.svelte'
import { SkillsApi, skillsRevisionStorageKey } from './skills'
import { McpApi } from './mcp'
import { ResourceCache } from './resources'
import { VoiceSession } from './voice-session.svelte'
import {
  normalizeAbsoluteWorkspace,
  normalizeWorkspaceChannelSource,
  workspaceFromCliSource
} from './workspace'
import { getChromeApi } from '$lib/service-worker/chrome'
import { isImmediatePromptCommand, parsePromptCommand } from './commands'
import { getMessage, normalizeUiLanguage, uiLanguageStorageKey } from '$lib/i18n'
import type {
  AppearanceTheme,
  ActionApiOutput,
  ApprovalMode,
  BookmarkedMessage,
  ChatAttachment,
  ChromeApi,
  ChromeRuntimeMessageListener,
  ChromeTabChangeInfo,
  ChromeTabInfo,
  ExtensionMessage,
  ExtensionResponse,
  ModelState,
  Resource,
  RpcOutput,
  SettingsState,
  SourceStateMap,
  ToolOutput,
  VoiceRecordingInput
} from './types'

const workspaceChannelSourcesStorageKey = 'workspaceChannelSources'
// Anda Desktop persists language switches on disk; the daemon serves them via
// the `ui_language` RPC, so a modest poll keeps an open panel in sync.
const uiLanguageSyncIntervalMs = 30_000

export class AndaSidePanelClient extends EventTarget implements DaemonApi {
  readonly chrome: ChromeApi

  settings: SettingsState = $state({ ...defaultSettings })
  tab: ChromeTabInfo | null = $state<ChromeTabInfo | null>(null)
  sending = $state(false)
  activeChannel = $state<Channel | null>(null)
  channels = new SvelteMap<string, Channel>()
  status = $state('starting')
  systemMessage = $state<{ kind: 'info' | 'error'; text: string } | null>(null)
  modelState = $state<ModelState>(emptyModelState())

  /** Saved composer prompts, most-recently-used first. */
  readonly quickPrompts: QuickPrompts
  /** Speech in and out, plus the page-capture bridge. */
  readonly voice: VoiceSession

  /** Skill library verbs, and the `skills-changed` event views listen on. */
  readonly skills = new SkillsApi(this, () => {
    void this.chrome.storage.local
      .set({ [skillsRevisionStorageKey]: crypto.randomUUID() })
      .catch(() => undefined)
  })
  /** The owner's MCP servers, and the `mcp-changed` event views listen on. */
  readonly mcp = new McpApi(this)
  /** Bookmark verbs plus the star state the transcript renders. */
  readonly bookmarks = new BookmarksApi(this, {
    activeSource: () => this.activeSource || '',
    bookmarkRequestMeta: (bookmark) => this.requestMetaForBookmark(bookmark),
    reportError: (error) => {
      this.systemMessage = { kind: 'error', text: errorToMessage(error) }
    }
  })

  #initPromise: Promise<void> | null = null
  #uiLanguageTimer: ReturnType<typeof setInterval> | null = null
  #resources = new ResourceCache(this)
  #connectionEpoch = 0
  #chatEnabled = false
  #chatPromise: Promise<void> | null = null
  #destroyed = false
  #storageListener?: (changes: Record<string, { newValue?: unknown }>, area: string) => void
  #visibilityListener = () => {
    if (!document.hidden) for (const channel of this.channels.values()) channel.wakePolling()
  }
  #localChannelSource = ''
  // Language changes reload every extension page, so one read per page lasts.
  #requestLanguage: Promise<string> | null = null
  #workspaceChannelSources = new Set<string>()
  #channelSwitchEpoch = 0
  #tabActivatedListener?: (activeInfo: { tabId: number; windowId: number }) => void
  #tabUpdatedListener?: (tabId: number, changeInfo: ChromeTabChangeInfo, tab: ChromeTabInfo) => void
  #runtimeMessageListener?: ChromeRuntimeMessageListener
  #channelRefreshTimer: ReturnType<typeof setTimeout> | null = null

  constructor() {
    super()
    this.chrome = getChromeApi()
    this.quickPrompts = new QuickPrompts(this.chrome.storage.local, (text) => {
      this.systemMessage = { kind: 'error', text }
    })
    this.voice = new VoiceSession(this, {
      send: (type, message) => this.serviceWorkerMessage(type, message)
    })
  }

  async init(options: { conversations?: boolean } = {}): Promise<void> {
    if (!this.#initPromise) {
      this.#initPromise = this.#init()
    }
    await this.#initPromise
    if (options.conversations !== false && !this.#destroyed) {
      this.#chatPromise ||= this.#initChat()
      await this.#chatPromise
    }
  }

  async #init(): Promise<void> {
    this.applySettings(await loadSettings(this.chrome))
    if (this.#destroyed) return
    this.bindChromeEvents()
    this.updateStatus('ready', null)
    this.syncServiceWorker().catch(() => undefined)
    this.syncUiLanguage().catch(() => undefined)
    this.#uiLanguageTimer = setInterval(() => {
      if (typeof document !== 'undefined' && document.hidden) return
      this.syncUiLanguage().catch(() => undefined)
    }, uiLanguageSyncIntervalMs)
  }

  async #initChat(): Promise<void> {
    this.#chatEnabled = true
    await this.quickPrompts.load()
    await this.loadWorkspaceChannels()
    this.#localChannelSource = await browserSession(this.chrome)
    if (this.#destroyed) return
    this.activeChannel = this.ensureChannel(this.#localChannelSource)
    await this.refreshActiveTab()
    await this.refreshConnectionData()
  }

  private async refreshConnectionData(): Promise<void> {
    if (!this.#chatEnabled || !this.settings.token || this.#destroyed) return
    await Promise.allSettled([
      this.refreshModelState(),
      this.voice.refreshCapabilities(),
      this.refreshChannels()
    ])
    await this.activeChannel?.init()
  }

  private applySettings(settings: SettingsState): boolean {
    const next = normalizeSettings(settings)
    const changed = connectionKey(next) !== connectionKey(this.settings)
    this.settings = next
    if (changed) {
      this.voice.stopSpeaking()
      this.#connectionEpoch++
      this.#channelSwitchEpoch++
      for (const channel of this.channels.values()) channel.destroy()
      this.channels.clear()
      this.activeChannel =
        this.#chatEnabled && this.#localChannelSource
          ? this.ensureChannel(this.#localChannelSource)
          : null
      this.bookmarks.clear()
      this.#resources.clear()
      this.modelState = emptyModelState()
      this.voice.capabilities = { transcription: [], daemonTts: [], chromeTts: false }
      this.sending = false
      this.skills.notifyChanged()
    }
    return changed
  }

  /**
   * Follows the language selected in Anda Desktop: persists it for
   * initI18n(). Every extension page watches the stored value (via
   * watchUiLanguage) and reloads itself so all rendered strings switch.
   */
  async syncUiLanguage(): Promise<void> {
    if (!this.settings.token) {
      return
    }
    const result = await this.rpc<{ language?: string | null }>('ui_language', [])
    const language = normalizeUiLanguage(result?.language)
    if (!language) {
      return
    }
    const saved = await this.chrome.storage.local.get([uiLanguageStorageKey])
    if (normalizeUiLanguage(saved?.[uiLanguageStorageKey]) === language) {
      return
    }
    await this.chrome.storage.local.set({ [uiLanguageStorageKey]: language })
  }

  get channelList(): Channel[] {
    return Array.from(this.channels.values()).sort((a, b) => {
      return b.latestActivityAt - a.latestActivityAt || a.source.localeCompare(b.source)
    })
  }

  get localSource(): string {
    return this.#localChannelSource
  }

  get activeSource(): string | null {
    return this.activeChannel?.source || null
  }

  destroy(): void {
    this.voice.dispose()
    this.#asrDeltaListeners.clear()
    this.#destroyed = true
    this.#connectionEpoch++
    this.#resources.clear()
    this.bookmarks.clear()
    if (this.#storageListener)
      this.chrome.storage.onChanged?.removeListener?.(this.#storageListener)
    if (typeof document !== 'undefined')
      document.removeEventListener('visibilitychange', this.#visibilityListener)
    if (this.#uiLanguageTimer) {
      clearInterval(this.#uiLanguageTimer)
      this.#uiLanguageTimer = null
    }
    if (this.chrome && this.#tabActivatedListener) {
      this.chrome.tabs.onActivated.removeListener(this.#tabActivatedListener)
    }
    if (this.chrome && this.#tabUpdatedListener) {
      this.chrome.tabs.onUpdated.removeListener(this.#tabUpdatedListener)
    }
    if (this.chrome && this.#runtimeMessageListener) {
      this.chrome.runtime.onMessage.removeListener(this.#runtimeMessageListener)
    }
    if (this.#channelRefreshTimer) {
      clearTimeout(this.#channelRefreshTimer)
      this.#channelRefreshTimer = null
    }
    for (const channel of this.channels.values()) {
      channel.destroy()
    }
  }

  // A running turn reports changes at every step; reading the list at most
  // twice a second keeps it current without a read per change.
  private scheduleChannelRefresh(): void {
    if (!this.#chatEnabled || this.#channelRefreshTimer) return
    this.#channelRefreshTimer = setTimeout(() => {
      this.#channelRefreshTimer = null
      if (!this.#destroyed) this.refreshChannels().catch(() => undefined)
    }, 500)
  }

  async refreshChannels(): Promise<void> {
    if (!this.settings.token) {
      return
    }

    const {
      output: { result: states }
    } = await this.toolCall<RpcOutput<SourceStateMap>>('conversations_api', {
      type: 'ListSourceState'
    })
    const sources = new Set<string>()
    if (this.#localChannelSource) {
      sources.add(this.#localChannelSource)
    }
    for (const source of this.#workspaceChannelSources) {
      sources.add(source)
    }
    for (const source of Object.keys(states || {})) {
      if (source.trim()) {
        sources.add(source)
      }
    }

    for (const source of sources) this.ensureChannel(source).setSourceState(states?.[source])
    // A channel deleted from another window or Anda Desktop drops out of the
    // list, unless it is the one being shown or is still sending here.
    for (const [source, channel] of Array.from(this.channels)) {
      if (!sources.has(source) && channel !== this.activeChannel && !channel.sending) {
        channel.destroy()
        this.channels.delete(source)
      }
    }
  }

  async switchChannel(source: string): Promise<void> {
    const nextSource = source.trim()
    if (!nextSource) {
      return
    }

    const epoch = ++this.#channelSwitchEpoch
    const workspace = workspaceFromCliSource(nextSource)
    if (workspace) {
      try {
        await this.rpc('register_workspace', [workspace])
      } catch (error) {
        if (epoch === this.#channelSwitchEpoch) {
          this.updateStatus('open folder failed', { kind: 'error', text: errorToMessage(error) })
        }
        return
      }
      if (epoch !== this.#channelSwitchEpoch) {
        return
      }
    }

    const channel = this.ensureChannel(nextSource)
    if (channel !== this.activeChannel) this.voice.stopSpeaking()
    this.activeChannel = channel
    this.updateStatus(channel.status, null)
    // A background channel polls at a slow cadence; skip the remaining sleep
    // so the just-activated channel refreshes immediately.
    channel.wakePolling()
    if (this.settings.token) {
      await channel.init().catch(() => undefined)
    }
  }

  async deleteChannel(source: string): Promise<void> {
    const sourceKey = source.trim()
    if (!sourceKey || this.sending) {
      return
    }

    if (!this.settings.token) {
      this.systemMessage = { kind: 'error', text: getMessage('pasteTokenFirst') }
      return
    }

    const channel = this.channels.get(sourceKey)
    if (channel?.sending) {
      return
    }

    try {
      await this.toolCall<RpcOutput<{ deleted: boolean }>>('conversations_api', {
        type: 'DeleteSourceState',
        source: sourceKey
      })
      await this.removeWorkspaceChannelSource(sourceKey)
      // A directory registration may still be in flight for this channel.
      ++this.#channelSwitchEpoch

      const wasActive = this.activeChannel?.source === sourceKey
      if (sourceKey === this.#localChannelSource) {
        const localChannel = this.ensureChannel(sourceKey)
        localChannel.clearConversation()
        if (wasActive) {
          this.activeChannel = localChannel
          this.updateStatus('ready', null)
        }
      } else {
        channel?.destroy()
        this.channels.delete(sourceKey)
        if (wasActive) {
          await this.switchToFallbackChannel()
        }
      }

      this.systemMessage = { kind: 'info', text: getMessage('channelDeleted') }
    } catch (error) {
      this.updateStatus('delete failed', { kind: 'error', text: errorToMessage(error) })
    }
  }

  async openWorkspaceChannel(): Promise<void> {
    if (this.sending) {
      return
    }

    if (!this.settings.token) {
      this.systemMessage = { kind: 'error', text: getMessage('pasteTokenFirst') }
      return
    }

    try {
      const result = await this.rpc<{ path?: string | null }>('pick_workspace', [])
      const workspace = normalizeAbsoluteWorkspace(result?.path)
      if (!workspace) {
        return
      }

      const source = `cli:${workspace}`
      await this.switchChannel(source)
      if (this.activeSource === source) {
        await this.saveWorkspaceChannelSource(source)
      }
    } catch (error) {
      this.updateStatus('open folder failed', { kind: 'error', text: errorToMessage(error) })
    }
  }

  async saveSettings(settings: SettingsState): Promise<void> {
    const next = normalizeSettings(settings)
    await this.chrome.storage.local.set(next)
    this.applySettings(next)
    this.systemMessage = { kind: 'info', text: getMessage('settingsSaved') }
    await this.syncServiceWorker().catch(() => undefined)
    if (this.#chatEnabled) await this.refreshConnectionData()
    else await this.refreshModelState().catch(() => undefined)
    this.syncUiLanguage().catch(() => undefined)
  }

  async saveAppearanceTheme(appearanceTheme: AppearanceTheme): Promise<void> {
    if (appearanceTheme === this.settings.appearanceTheme) return
    await this.chrome.storage.local.set({ appearanceTheme })
    this.settings = { ...this.settings, appearanceTheme }
    this.syncServiceWorker().catch(() => undefined)
  }

  async saveApprovalMode(approvalMode: ApprovalMode): Promise<void> {
    const normalized = normalizeApprovalMode(approvalMode)
    if ((this.settings.approvalMode || defaultSettings.approvalMode) === normalized) {
      if (this.authorized) await this.activeChannel?.setApprovalMode(normalized)
      return
    }
    this.settings = normalizeSettings({ ...this.settings, approvalMode: normalized })
    await Promise.all([
      this.chrome.storage.local.set({ approvalMode: this.settings.approvalMode }),
      this.authorized ? this.activeChannel?.setApprovalMode(normalized) : undefined
    ])
  }

  async testConnection(settings: SettingsState): Promise<void> {
    const draft = normalizeSettings(settings)
    if (!draft.token) throw new Error(getMessage('tokenMissing'))
    if (connectionKey(draft) === connectionKey(this.settings)) {
      await this.rpc('information', [])
      return
    }
    // Check the draft with the same read-only RPC, keeping the profile socket
    // and its registered browser session on the saved connection.
    await new Promise<void>((resolve, reject) => {
      const socket = new WebSocket(websocketUrl(draft))
      const finish = (connected: boolean) => {
        clearTimeout(timer)
        socket.onopen = socket.onmessage = socket.onerror = socket.onclose = null
        socket.close()
        if (connected) resolve()
        else reject(new Error(getMessage('connectionTestFailed')))
      }
      const timer = setTimeout(() => finish(false), 10_000)
      socket.onopen = () =>
        socket.send(JSON.stringify({ id: 1, method: 'information', params: [] }))
      socket.onmessage = (event) => {
        try {
          const reply = JSON.parse(event.data)
          if (reply.id === 1) finish(!reply.error && !!reply.result)
        } catch {
          finish(false)
        }
      }
      socket.onerror = socket.onclose = () => finish(false)
    })
  }

  async sendPrompt(text: string, attachments: ChatAttachment[] = []): Promise<void> {
    await this.sendPromptToChannel(this.activeChannel, text, attachments)
  }

  async sendPromptToSource(
    source: string,
    text: string,
    attachments: ChatAttachment[] = []
  ): Promise<void> {
    const channel =
      this.channels.get(source) ?? (source === this.activeSource ? this.activeChannel : null)
    await this.sendPromptToChannel(channel, text, attachments)
  }

  private async sendPromptToChannel(
    channel: Channel | null,
    text: string,
    attachments: ChatAttachment[] = []
  ): Promise<void> {
    const prompt = text.trim()
    const epoch = this.#connectionEpoch
    const command = parsePromptCommand(prompt)
    const immediate = isImmediatePromptCommand(command)
    const isActive = channel === this.activeChannel
    if (
      (!prompt && attachments.length === 0) ||
      (isActive && this.sending && !immediate) ||
      !channel
    ) {
      return
    }

    if (!this.settings.token) {
      this.systemMessage = { kind: 'error', text: getMessage('pasteTokenFirst') }
      // Throw so the composer restores the draft instead of dropping it.
      throw new Error(getMessage('pasteTokenFirst'))
    }

    // /side runs a detached subagent inline on the daemon and can take a long
    // time; it must not hold the global sending flag and block the composer.
    const ownsSendingFlag = isActive && !this.sending && command?.kind !== 'side'
    if (ownsSendingFlag) {
      this.sending = true
    }
    try {
      if (isActive) {
        await this.refreshActiveTab()
      }
      const poller = await channel.sendPrompt(prompt, attachments)
      // No consumer here; close so the polling loop does not buffer messages indefinitely.
      poller?.close()
    } catch (error) {
      this.updateStatus('send failed', { kind: 'error', text: errorToMessage(error) })
      // Propagate so the composer can restore the unsent draft.
      throw error
    } finally {
      if (ownsSendingFlag && epoch === this.#connectionEpoch) {
        this.sending = false
      }
    }
  }

  async stopActiveTask(): Promise<void> {
    this.voice.stopSpeaking()
    const channel = this.activeChannel
    if (!channel) {
      return
    }

    if (!this.settings.token) {
      this.systemMessage = { kind: 'error', text: getMessage('pasteTokenFirst') }
      return
    }

    try {
      const poller = await channel.sendPrompt('/stop', [])
      poller?.close()
    } catch (error) {
      this.updateStatus('stop failed', { kind: 'error', text: errorToMessage(error) })
    }
  }

  async respondAction(input: ActionResponseInput): Promise<ActionApiOutput> {
    if (!this.settings.token) {
      this.systemMessage = { kind: 'error', text: getMessage('pasteTokenFirst') }
      throw new Error(getMessage('pasteTokenFirst'))
    }

    const channel = this.activeChannel
    const output = await respondDaemonAction(this, input)
    channel?.applyActionResponse(output)
    channel?.wakePolling()
    return output
  }

  async sendVoiceTurn(recording: VoiceRecordingInput): Promise<void> {
    const channel = this.activeChannel
    const epoch = this.#connectionEpoch
    if (this.sending || !channel) {
      return
    }

    if (!this.settings.token) {
      this.systemMessage = { kind: 'error', text: getMessage('pasteTokenFirst') }
      return
    }

    const turn = this.voice.beginTurn()
    this.sending = true
    try {
      const prompt = await this.voiceTurnPrompt(recording)
      if (recording.signal?.aborted || epoch !== this.#connectionEpoch) return
      if (!prompt) {
        this.updateStatus('idle', { kind: 'error', text: getMessage('noVoiceCaptured') })
        return
      }

      const provider = recording.voiceProvider || 'chrome'
      const onPlaybackError = () => {
        const service =
          recording.voiceProvider === 'anda'
            ? getMessage('andaVoiceService')
            : getMessage('browserVoiceService')
        this.updateStatus('playback failed', {
          kind: 'error',
          text: getMessage('playbackUnavailable') + `: ${service}`
        })
      }
      const [, reply] = await Promise.all([
        this.refreshActiveTab(),
        recording.ttsEnabled ? this.voice.prepareReply(turn, provider) : Promise.resolve(false)
      ])
      if (recording.signal?.aborted || epoch !== this.#connectionEpoch) return
      if (typeof reply === 'string') {
        this.voice.startPreparedReply(turn, onPlaybackError)
      }
      const wirePrompt =
        ['working', 'submitted', 'sending'].includes(channel.status) && !prompt.startsWith('/')
          ? `/steer ${prompt}`
          : prompt
      const poller = await channel.sendPrompt(wirePrompt, [], reply)
      if (!poller) return
      if (!recording.ttsEnabled) return poller.close()
      // A turn owns its reply subscription. Release the composer as soon as
      // submission succeeds, including while the speaker is still playing.
      void this.voice.followReplies(poller, turn, provider, onPlaybackError)
    } catch (error) {
      this.updateStatus('voice failed', { kind: 'error', text: errorToMessage(error) })
    } finally {
      this.voice.discardPrepared(turn)
      if (epoch !== this.#connectionEpoch) return
      this.sending = false
      if (this.status === 'transcribing') {
        this.updateStatus('idle', null)
      }
    }
  }

  async refreshModelState(options: { reload?: boolean } = {}): Promise<ModelState> {
    if (!this.settings.token) {
      this.modelState = emptyModelState()
      return this.modelState
    }

    this.modelState = await fetchDaemonModelState(this, Boolean(options.reload))
    return this.modelState
  }

  loadResource(resource: Resource): Promise<Resource | null> {
    return this.#resources.load(resource)
  }

  async setActiveModel(modelName: string): Promise<ModelState> {
    const nextModel = modelName.trim()
    if (!nextModel) {
      return this.modelState
    }

    if (!this.settings.token) {
      this.systemMessage = { kind: 'error', text: getMessage('pasteTokenFirst') }
      return this.modelState
    }

    try {
      this.modelState = await selectDaemonModel(this, nextModel)
      this.systemMessage = { kind: 'info', text: getMessage('modelUpdated') }
      return this.modelState
    } catch (error) {
      this.systemMessage = { kind: 'error', text: errorToMessage(error) }
      throw error
    }
  }

  private async voiceTurnPrompt(recording: VoiceRecordingInput): Promise<string> {
    const transcript = recording.transcript?.trim()
    if (transcript) {
      this.updateStatus('idle', null)
      return transcript
    }

    this.updateStatus('transcribing', null)
    const transcription = await this.voice.transcribe(recording)
    return transcription.text.trim()
  }

  private bindChromeEvents(): void {
    this.#storageListener = (changes, area) => {
      if (area !== 'local') return
      if (changes[skillsRevisionStorageKey]) this.skills.notifyChanged()
      if (settingsKeys.some((key) => key in changes)) {
        const next = { ...this.settings }
        for (const key of settingsKeys) {
          if (key in changes)
            Object.assign(next, { [key]: changes[key].newValue ?? defaultSettings[key] })
        }
        if (this.applySettings(next)) {
          void this.syncServiceWorker()
            .then(() => this.refreshConnectionData())
            .catch(() => undefined)
        }
      }
    }
    this.chrome.storage.onChanged?.addListener?.(this.#storageListener)
    // The worker relays the daemon's changes. Channels that are not loaded
    // show the status from the channel list, so read it again. Content
    // scripts (senders with a tab) cannot trigger the read.
    this.#runtimeMessageListener = (message, sender) => {
      if (sender.tab) return false
      if (message.type === daemonStateChangedMessageType) {
        this.activeChannel?.wakePolling()
        this.scheduleChannelRefresh()
      } else if (message.type === daemonVoiceAsrDeltaMessageType) {
        const delta = message.delta
        if (typeof delta?.id === 'string' && typeof delta?.text === 'string') {
          for (const listener of this.#asrDeltaListeners) listener(delta.id, delta.text)
        }
      }
      return false
    }
    this.chrome.runtime.onMessage.addListener(this.#runtimeMessageListener)
    if (typeof document !== 'undefined')
      document.addEventListener('visibilitychange', this.#visibilityListener)
    this.#tabActivatedListener = () => {
      if (!this.#chatEnabled) return
      this.refreshActiveTab().catch(() => undefined)
    }
    // The service worker re-registers the browser session on the same events;
    // the panel only keeps its request metadata current.
    this.#tabUpdatedListener = (tabId, changeInfo, tab) => {
      if (!this.tab || tabId !== this.tab.id || (!changeInfo.title && !changeInfo.url)) {
        return
      }

      this.tab = { ...this.tab, ...tab }
    }
    this.chrome.tabs.onActivated.addListener(this.#tabActivatedListener)
    this.chrome.tabs.onUpdated.addListener(this.#tabUpdatedListener)
  }

  private ensureChannel(source: string): Channel {
    let channel = this.channels.get(source)
    if (!channel) {
      channel = new Channel(source, this.channelApi(source))
      this.channels.set(source, channel)
    }
    return channel
  }

  private async switchToFallbackChannel(): Promise<void> {
    ++this.#channelSwitchEpoch
    const next =
      this.channelList[0] ||
      (this.#localChannelSource ? this.ensureChannel(this.#localChannelSource) : null)
    if (!next) {
      this.activeChannel = null
      this.updateStatus('ready', null)
      return
    }

    this.activeChannel = next
    this.updateStatus(next.status, null)
    if (this.settings.token) {
      await next.init().catch(() => undefined)
    }
  }

  private channelApi(source: string): API {
    const epoch = this.#connectionEpoch
    return {
      activeChannel: () =>
        typeof document !== 'undefined' && document.hidden ? null : this.activeSource,
      requestExtra: () => this.requestExtra(),
      rpc: <Result>(method: string, tupleArgs: unknown[]) => {
        if (epoch !== this.#connectionEpoch)
          return Promise.reject(new Error('Connection settings changed'))
        return this.rpc<Result>(method, tupleArgs)
      },
      updateStatus: (status, message) => {
        if (epoch === this.#connectionEpoch && this.activeChannel?.source === source) {
          this.updateStatus(status, message)
        }
      }
    }
  }

  private async loadWorkspaceChannels(): Promise<void> {
    const saved = await this.chrome.storage.local.get([workspaceChannelSourcesStorageKey])
    const sources = normalizeWorkspaceChannelSources(saved.workspaceChannelSources)
    this.#workspaceChannelSources = new Set(sources)
    for (const source of sources) {
      this.ensureChannel(source)
    }
  }

  private async saveWorkspaceChannelSource(source: string): Promise<void> {
    const normalized = normalizeWorkspaceChannelSource(source)
    if (!normalized || this.#workspaceChannelSources.has(normalized)) {
      return
    }

    this.#workspaceChannelSources.add(normalized)
    this.ensureChannel(normalized)
    await this.persistWorkspaceChannelSources()
  }

  private async removeWorkspaceChannelSource(source: string): Promise<void> {
    const normalized = normalizeWorkspaceChannelSource(source)
    if (!normalized || !this.#workspaceChannelSources.delete(normalized)) {
      return
    }
    await this.persistWorkspaceChannelSources()
  }

  private async persistWorkspaceChannelSources(): Promise<void> {
    await this.chrome.storage.local.set({
      workspaceChannelSources: Array.from(this.#workspaceChannelSources).sort((left, right) =>
        left.localeCompare(right)
      )
    })
  }

  private async refreshActiveTab(): Promise<ChromeTabInfo | null> {
    const [tab] = await this.chrome.tabs.query({ active: true, lastFocusedWindow: true })
    this.tab = tab || null
    return tab || null
  }

  /** True once a daemon token is configured; see `DaemonApi`. */
  get authorized(): boolean {
    return Boolean(this.settings.token)
  }

  toolCall<Result>(
    name: string,
    args: Record<string, unknown>,
    resources: Resource[] = [],
    meta?: Record<string, unknown>
  ): Promise<ToolOutput<Result>> {
    return daemonToolCall<Result>((m, p) => this.rpc(m, p), name, args, resources, meta)
  }

  private async syncServiceWorker(): Promise<void> {
    await this.serviceWorkerMessage('anda_settings_changed')
  }

  private async serviceWorkerMessage<Result = unknown>(
    type: string,
    message: Partial<ExtensionMessage> = {}
  ): Promise<Extract<ExtensionResponse<Result>, { ok: true }>> {
    const epoch = this.#connectionEpoch
    const response = await this.chrome.runtime.sendMessage<Result>({
      type,
      settings: this.settings,
      ...message
    })
    if (epoch !== this.#connectionEpoch || this.#destroyed)
      throw new Error('Connection settings changed')
    if (!response?.ok) {
      throw new Error(response?.error || getMessage('extensionError'))
    }
    return response
  }

  /**
   * Metadata for every daemon request, including each conversation poll. It
   * uses the tab the listeners keep current instead of querying Chrome per
   * request; sending a prompt refreshes the tab first.
   */
  async requestExtra(): Promise<Record<string, unknown>> {
    const tab = this.tab || (await this.refreshActiveTab())
    const extra: Record<string, unknown> = {
      conversation: 0,
      browser_client: 'chrome_extension',
      approval_mode: this.settings.approvalMode || defaultSettings.approvalMode
    }
    this.#requestLanguage ||= this.requestLanguage()
    const language = await this.#requestLanguage
    if (language) {
      extra.language = language
    }

    if (tab) {
      extra.tab = {
        id: tab.id,
        url: tab.url,
        title: tab.title,
        incognito: tab.incognito,
        window: tab.windowId
      }
    }

    return extra
  }

  private async requestLanguage(): Promise<string> {
    try {
      const saved = await this.chrome.storage.local.get([uiLanguageStorageKey])
      const storedLanguage = normalizeUiLanguage(saved?.[uiLanguageStorageKey])
      if (storedLanguage) {
        return storedLanguage
      }
    } catch {
      // Keep request metadata available when extension storage is temporarily unavailable.
    }

    const navigatorLanguage = globalThis.navigator?.language?.trim()
    if (navigatorLanguage) {
      return navigatorLanguage
    }

    try {
      return normalizeUiLanguage(this.chrome.i18n.getUILanguage?.())
    } catch {
      return ''
    }
  }

  async requestMetaForBookmark(bookmark: BookmarkedMessage): Promise<Record<string, unknown>> {
    const extra = await this.requestExtra()
    extra.source = bookmark.source
    const workspace = workspaceFromCliSource(bookmark.source)
    if (workspace) {
      extra.workspace = workspace
    }
    extra.conversation = bookmark.conversation
    return extra
  }

  #asrDeltaListeners = new Set<(id: string, text: string) => void>()

  onVoiceAsrDelta(listener: (id: string, text: string) => void): () => void {
    this.#asrDeltaListeners.add(listener)
    return () => {
      this.#asrDeltaListeners.delete(listener)
    }
  }

  async rpc<Result>(method: string, tupleArgs: unknown[]): Promise<Result> {
    if (!this.settings.token) {
      throw new Error(getMessage('tokenMissing'))
    }
    const response = await this.serviceWorkerMessage<Result>('anda_rpc', {
      method,
      params: tupleArgs
    })
    return response.result as Result
  }

  updateStatus(status: string, message: { kind: 'info' | 'error'; text: string } | null): void {
    this.status = status
    this.systemMessage = message
  }
}

function normalizeWorkspaceChannelSources(value: unknown): string[] {
  if (!Array.isArray(value)) {
    return []
  }

  const sources = new Set<string>()
  for (const item of value) {
    const source = normalizeWorkspaceChannelSource(String(item || ''))
    if (source) {
      sources.add(source)
    }
  }
  return Array.from(sources)
}

export const andaClient = new AndaSidePanelClient()
