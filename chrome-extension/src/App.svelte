<script lang="ts">
  import ChatGptUsage from '$lib/anda/chatgpt/ChatGptUsage.svelte'
  import { getMessage } from '$lib/i18n'
  import { connectionKey } from '$lib/service-worker/settings'
  import ChatChannelsSidebar from '$lib/anda/ChatChannelsSidebar.svelte'
  import ChatComposer, {
    type ComposerSubmitPayload,
    type ComposerVoicePayload
  } from '$lib/anda/ChatComposer.svelte'
  import ChatActivity from '$lib/anda/ChatActivity.svelte'
  import ChatTimeline from '$lib/anda/ChatTimeline.svelte'
  import ChatMessageItem from '$lib/anda/ChatMessageItem.svelte'
  import ChatSelectionToolbar from '$lib/anda/ChatSelectionToolbar.svelte'
  import ChatWorkingIndicator from '$lib/anda/ChatWorkingIndicator.svelte'
  import { createQuoteRequest, type ComposerQuoteRequest } from '$lib/anda/chat/quotes'
  import {
    canAutoDrainQueue,
    formatQueuedMessagePrompt,
    formatSteerQueuedMessage,
    type QueuedMessage
  } from '$lib/anda/composer/message-queue'
  import { MessageQueueStore } from '$lib/anda/composer/message-queue.svelte'
  import type { Channel } from '$lib/anda/client/channel.svelte'
  import AndaMark from '$lib/anda/AndaMark.svelte'
  import ActionDock from '$lib/anda/ActionDock.svelte'
  import ChatPlan from '$lib/anda/ChatPlan.svelte'
  import { actionPending } from '$lib/anda/chat/action-view'
  import { transcriptAnchor, chatTranscript, liveActivity } from '$lib/anda/chat/message-display'
  import { runningToolLabel } from '$lib/anda/chat/tool-view'
  import { ConversationMemoryActivity } from '$lib/anda/memory/activity-store.svelte'
  import ChatSettings from '$lib/anda/ChatSettings.svelte'
  import { andaClient } from '$lib/anda/client/side-panel.svelte'
  import { provideAndaClient } from '$lib/anda/client/context'
  provideAndaClient(andaClient)
  import { type ChatAttachment, type MessageGroup, type PromptSkill } from '$lib/anda/client/types'
  import {
    isPageElementAttachmentRequest,
    pageElementAttachmentRequestStorageKey,
    pageElementInfoToAttachment,
    type PageElementAttachmentRequest
  } from '$lib/anda/page-element'
  import {
    bookmarkJumpRequestMaxAgeMs,
    bookmarkJumpRequestStorageKey,
    isBookmarkJumpRequest,
    type BookmarkJumpRequest,
    type MessageLocation
  } from '$lib/anda/bookmark-jump'
  import {
    isPromptDraftRequest,
    promptDraftRequestMaxAgeMs,
    promptDraftRequestStorageKey,
    type PromptDraftRequest
  } from '$lib/anda/prompt-draft'
  import { statusLabel } from '$lib/anda/chat/status'
  import { applyAppearanceTheme } from '$lib/anda/theme'
  import { isImmediatePromptCommand, parsePromptCommand } from '$lib/anda/client/commands'
  import { badgeClass, buttonClass, separatorClass } from '$lib/anda/ui'
  import { scrollIntoView } from '$lib/utils/document'
  import { formatTimestamp } from '$lib/utils/format'
  import {
    Bot,
    ChevronDown,
    ChevronUp,
    CircleAlert,
    History,
    LayoutDashboard,
    LoaderCircle,
    Radio,
    Settings
  } from '@lucide/svelte'
  import { onMount, tick, untrack } from 'svelte'

  const memoryActivity = new ConversationMemoryActivity()
  let settingsOpen = $state(false)
  let setupGuideOpen = $state(false)
  let sideMessagesOpen = $state(false)
  let messagesElement = $state<HTMLElement | null>(null)
  let sideMessagesElement: HTMLElement | null = $state(null)
  let observedSideMessageCount = 0
  let lastBookmarkJumpRequestId = ''
  let sidePanelReadyForBookmarkJumps = false
  let queuedBookmarkJumpRequest: BookmarkJumpRequest | null = null
  let lastPageElementRequestId = ''
  let sidePanelReadyForPageElements = false
  let queuedPageElementRequest: PageElementAttachmentRequest | null = null
  let pageElementComposerAttachment: ChatAttachment | null = $state(null)
  let promptDraftRequest: PromptDraftRequest | null = $state(null)
  let quoteRequest: (ComposerQuoteRequest & { source: string }) | null = $state(null)
  const messageQueue = new MessageQueueStore()
  let lastPromptDraftRequestId = ''
  let skillsRevision = $state(0)
  let promptSkills = $state<PromptSkill[]>([])

  const status = $derived(andaClient.status)
  const syncing = $derived(andaClient.activeChannel?.syncing || false)
  const sending = $derived(andaClient.sending || andaClient.activeChannel?.sending || false)
  const stoppable = $derived(
    sending || ['sending', 'submitted', 'working'].includes(andaClient.status)
  )
  const isBusy = $derived(
    sending ||
      syncing ||
      ['sending', 'submitted', 'working', 'connecting', 'reconnecting'].includes(andaClient.status)
  )
  const statusIsWarning = $derived(
    andaClient.status.includes('failed') || andaClient.systemMessage?.kind === 'error'
  )
  const hasPreviousConversations = $derived(
    andaClient.activeChannel?.hasPreviousConversations || false
  )
  const loadingPrevious = $derived(andaClient.activeChannel?.loadingPrevious || false)
  const visibleMessageGroups = $derived(
    (andaClient.activeChannel?.messageGroups || [])
      .filter((group) => group.messages.length)
      .map((group) => ({ ...group, ...chatTranscript(group.messages) }))
  )
  const currentStep = $derived(
    stoppable ? runningToolLabel(visibleMessageGroups.at(-1)?.messages || []) : ''
  )
  // The transcript reads finished messages, then the plan, then the work in
  // progress, which the working line holds until a reply follows it.
  const liveRow = $derived(liveActivity(visibleMessageGroups, stoppable))
  const plan = $derived(andaClient.activeChannel?.plan || [])
  const sideMessages = $derived(andaClient.activeChannel?.sideMessages || [])
  const sideMessageCount = $derived(sideMessages.length)
  const sideTranscript = $derived(
    chatTranscript(
      sideMessages.map((message, index) => ({
        ...message,
        id: `side-${index}-${message.id}`
      }))
    )
  )
  const pendingActions = $derived(
    [
      ...(andaClient.activeChannel?.messageGroups || []).flatMap((group) => group.messages),
      ...sideMessages
    ].flatMap((message) => (message.actions || []).filter(actionPending))
  )
  const channels = $derived(andaClient.channelList)
  const activeSource = $derived(andaClient.activeSource)
  $effect(() => {
    void activeSource
    quoteRequest = null
  })

  function channelHasPendingActions(ch: Channel | undefined): boolean {
    if (!ch) return false
    return (
      ch.messageGroups.some((group) =>
        group.messages.some((message) => message.actions?.some(actionPending))
      ) || ch.sideMessages.some((message) => message.actions?.some(actionPending))
    )
  }

  $effect(() => {
    if (!andaClient.settings.token) return
    for (const source of messageQueue.sources()) {
      const items = messageQueue.items(source)
      if (!items.length) continue
      const ch =
        andaClient.channels.get(source) ??
        (source === activeSource ? (andaClient.activeChannel ?? undefined) : undefined)
      const chStatus = ch?.status || (source === activeSource ? status : '')
      const chSending = Boolean(ch?.sending) || (source === activeSource && andaClient.sending)
      // While a new prompt is in flight the channel still reports the previous
      // turn's final status; pausing then would undo the resume it just did.
      if (!chSending && (chStatus === 'failed' || chStatus === 'cancelled')) {
        untrack(() => messageQueue.pause(source))
        continue
      }
      const chWorking = ['working', 'submitted', 'sending'].includes(chStatus) || chSending
      if (
        canAutoDrainQueue({
          status: chStatus,
          working: chWorking,
          sending: chSending,
          syncing: Boolean(ch?.syncing),
          hasPendingActions: channelHasPendingActions(ch),
          paused: messageQueue.isPaused(source),
          queueLength: items.length
        })
      ) {
        untrack(() => {
          void messageQueue.drain(source, (item) =>
            andaClient.sendPromptToSource(source, formatQueuedMessagePrompt(item), item.attachments)
          )
        })
      }
    }
  })

  $effect(() => {
    const id = andaClient.activeChannel?.conversationId || 0
    memoryActivity.configure(
      andaClient.settings,
      Number.isSafeInteger(id) && id > 0 ? String(id) : '',
      sending || status === 'working' || status === 'submitted'
    )
  })
  onMount(() => {
    const changed = () => memoryActivity.visibilityChanged()
    document.addEventListener('visibilitychange', changed)
    return () => {
      memoryActivity.stop()
      document.removeEventListener('visibilitychange', changed)
    }
  })
  $effect(() => applyAppearanceTheme(andaClient.settings.appearanceTheme))

  let bookmarkConversationKey = ''
  $effect(() => {
    const conversations = visibleMessageGroups
      .map((group) => group._id)
      .filter((conversation) => conversation > 0)
    const nextKey = `${connectionKey(andaClient.settings)}:${conversations.join(',')}`
    if (conversations.length && nextKey !== bookmarkConversationKey) {
      bookmarkConversationKey = nextKey
      void andaClient.bookmarks.loadConversations(conversations)
    }
  })

  onMount(() => {
    const handleStorageChange = (
      changes: Record<string, { newValue?: unknown }>,
      areaName: string
    ) => {
      if (areaName === 'local') {
        consumeBookmarkJumpRequest(changes[bookmarkJumpRequestStorageKey]?.newValue)
        consumePromptDraftRequest(changes[promptDraftRequestStorageKey]?.newValue)
      }
      if (areaName === 'session') {
        consumePageElementAttachmentRequest(
          changes[pageElementAttachmentRequestStorageKey]?.newValue
        )
      }
    }
    chrome.storage.onChanged.addListener(handleStorageChange)
    const handleSkillsChanged = () => {
      skillsRevision += 1
      void refreshPromptSkills(true)
    }
    const handlePromptsUpdated = () => {
      promptSkills = andaClient.skills.cachedPrompts
    }
    andaClient.skills.addEventListener('skills-changed', handleSkillsChanged)
    andaClient.skills.addEventListener('prompts-updated', handlePromptsUpdated)

    andaClient
      .init()
      .then(() => {
        sidePanelReadyForBookmarkJumps = true
        sidePanelReadyForPageElements = true
        if (!andaClient.settings.token) {
          settingsOpen = true
          setupGuideOpen = true
        }
        flushQueuedBookmarkJumpRequest()
        flushQueuedPageElementRequest()
        void chrome.storage.local
          .get([bookmarkJumpRequestStorageKey])
          .then((stored) => consumeBookmarkJumpRequest(stored[bookmarkJumpRequestStorageKey]))
        void chrome.storage.local
          .get([promptDraftRequestStorageKey])
          .then((stored) => consumePromptDraftRequest(stored[promptDraftRequestStorageKey]))
        void chrome.storage.session
          ?.get([pageElementAttachmentRequestStorageKey])
          .then((stored) =>
            consumePageElementAttachmentRequest(stored[pageElementAttachmentRequestStorageKey])
          )
      })
      .catch((error) => {
        andaClient.status = 'extension unavailable'
        settingsOpen = true
        setupGuideOpen = true
        console.error('Failed to initialize Anda client', error)
      })

    return () => {
      chrome.storage.onChanged.removeListener(handleStorageChange)
      andaClient.skills.removeEventListener('skills-changed', handleSkillsChanged)
      andaClient.skills.removeEventListener('prompts-updated', handlePromptsUpdated)
      andaClient.destroy()
    }
  })

  async function refreshPromptSkills(force = false) {
    if (!andaClient.settings.token.trim()) {
      promptSkills = []
      return
    }
    try {
      promptSkills = await andaClient.skills.ensurePromptsLoaded(force)
    } catch {
      // Keep the last known list when the daemon is momentarily unreachable.
    }
  }

  $effect(() => {
    const token = andaClient.settings.token.trim()
    const baseUrl = andaClient.settings.baseUrl.trim()
    void baseUrl
    if (!token) {
      promptSkills = []
      return
    }
    untrack(() => void refreshPromptSkills())
  })

  $effect(() => {
    if (sideMessageCount > observedSideMessageCount) {
      sideMessagesOpen = true
      tick().then(scrollSideMessagesToEnd)
    }
    observedSideMessageCount = sideMessageCount
  })

  async function loadPreviousConversations() {
    const channel = andaClient.activeChannel
    const viewport = messagesElement
    if (!channel || !viewport || loadingPrevious || !hasPreviousConversations) {
      return
    }
    const bottomOffset = viewport.scrollHeight - viewport.scrollTop
    try {
      if (await channel.loadPreviousConversations()) {
        await tick()
        if (channel === andaClient.activeChannel && viewport === messagesElement) {
          viewport.scrollTop = viewport.scrollHeight - bottomOffset
        }
      }
    } catch (error) {
      console.error('Failed to load previous conversations', error)
    }
  }

  function toggleSettingsPanel() {
    settingsOpen = !settingsOpen
    if (settingsOpen) {
      setupGuideOpen = !andaClient.settings.token.trim()
    }
  }

  function openDashboardPage() {
    const url = new URL('dashboard.html#brain', window.location.href).toString()
    chrome.tabs.create({ url, active: true }).catch(() => {
      window.open(url, '_blank', 'noopener,noreferrer')
    })
  }

  function openSkillInDashboard(skill: PromptSkill) {
    const target = encodeURIComponent(skill.id || skill.name)
    const url = new URL(`dashboard.html#skills/${target}`, window.location.href).toString()
    chrome.tabs.create({ url, active: true }).catch(() => {
      window.open(url, '_blank', 'noopener,noreferrer')
    })
  }

  function toggleSideMessagesPanel() {
    sideMessagesOpen = !sideMessagesOpen
    if (sideMessagesOpen) {
      tick().then(scrollSideMessagesToEnd)
    }
  }

  function scrollSideMessagesToEnd() {
    if (sideMessagesElement) {
      sideMessagesElement.scrollTop = sideMessagesElement.scrollHeight
    }
  }

  function consumeBookmarkJumpRequest(value: unknown) {
    if (!isBookmarkJumpRequest(value) || value.id === lastBookmarkJumpRequestId) {
      return
    }

    if (Date.now() - value.createdAt > bookmarkJumpRequestMaxAgeMs) {
      void chrome.storage.local.remove(bookmarkJumpRequestStorageKey)
      return
    }

    lastBookmarkJumpRequestId = value.id
    void chrome.storage.local.remove(bookmarkJumpRequestStorageKey)

    if (!sidePanelReadyForBookmarkJumps) {
      queuedBookmarkJumpRequest = value
      return
    }

    void jumpToBookmark(value.bookmark)
  }

  function flushQueuedBookmarkJumpRequest() {
    const request = queuedBookmarkJumpRequest
    queuedBookmarkJumpRequest = null
    if (request) {
      void jumpToBookmark(request.bookmark)
    }
  }

  function consumePageElementAttachmentRequest(value: unknown) {
    if (!isPageElementAttachmentRequest(value) || value.id === lastPageElementRequestId) {
      return
    }

    lastPageElementRequestId = value.id
    void chrome.storage.session?.remove(pageElementAttachmentRequestStorageKey)

    if (!sidePanelReadyForPageElements) {
      queuedPageElementRequest = value
      return
    }

    attachPageElementRequest(value)
  }

  function flushQueuedPageElementRequest() {
    const request = queuedPageElementRequest
    queuedPageElementRequest = null
    if (request) {
      attachPageElementRequest(request)
    }
  }

  function consumePromptDraftRequest(value: unknown) {
    if (!isPromptDraftRequest(value) || value.id === lastPromptDraftRequestId) {
      return
    }

    if (Date.now() - value.createdAt > promptDraftRequestMaxAgeMs) {
      void chrome.storage.local.remove(promptDraftRequestStorageKey)
      return
    }

    lastPromptDraftRequestId = value.id
    promptDraftRequest = value
    void chrome.storage.local.remove(promptDraftRequestStorageKey)
  }

  function attachPageElementRequest(request: PageElementAttachmentRequest) {
    pageElementComposerAttachment = pageElementInfoToAttachment(request)
    andaClient.systemMessage = {
      kind: 'info',
      text: getMessage('pageElementAttached') || 'Content attached to the message.'
    }
  }

  async function jumpToBookmark(bookmark: MessageLocation) {
    if (bookmark.source && bookmark.source !== activeSource) {
      await andaClient.switchChannel(bookmark.source)
      if (andaClient.activeSource !== bookmark.source) {
        return
      }
    }

    await tick()
    if (scrollToBookmarkMessage(bookmark.message_id)) {
      return
    }

    // A verified memory source may be in an older, independent conversation.
    // Loading its exact ID only adds it to the display; sends still target the
    // channel's current conversation.
    if (Number.isSafeInteger(bookmark.conversation) && bookmark.conversation > 0) {
      try {
        if (await andaClient.activeChannel?.loadConversationForJump(bookmark.conversation)) {
          await tick()
          if (scrollToBookmarkMessage(bookmark.message_id)) return
        }
      } catch {
        // The existing ancestor walk can still locate a message if the direct
        // read is temporarily unavailable.
      }
    }

    for (let attempt = 0; attempt < 12; attempt += 1) {
      if (!andaClient.activeChannel?.hasPreviousConversations) {
        break
      }
      const loaded = await andaClient.activeChannel.loadPreviousConversations()
      await tick()
      if (scrollToBookmarkMessage(bookmark.message_id) || !loaded) {
        return
      }
    }

    andaClient.systemMessage = {
      kind: 'info',
      text: getMessage('bookmarkNotLocated')
    }
  }

  function scrollToBookmarkMessage(messageId: string): boolean {
    const element = document.getElementById(transcriptAnchor(visibleMessageGroups, messageId))
    if (!element) {
      return false
    }
    element.classList.remove('bookmark-jump-highlight')
    void element.getBoundingClientRect()
    element.classList.add('bookmark-jump-highlight')
    window.setTimeout(() => {
      element.classList.remove('bookmark-jump-highlight')
    }, 1800)
    scrollIntoView(element.id, 'smooth', 'center')
    return true
  }

  async function openFolderChannel() {
    if (!andaClient.settings.token) {
      settingsOpen = true
      setupGuideOpen = true
    }
    await andaClient.openWorkspaceChannel()
  }

  const toggleQuickPrompt = (text: string) => andaClient.quickPrompts.toggle(text)

  function queueQuote(text: string, mode: 'quote' | 'side' = 'quote') {
    if (!andaClient.settings.token) return
    quoteRequest = { ...createQuoteRequest(text, mode), source: activeSource || '' }
  }

  async function sendPrompt(payload: ComposerSubmitPayload) {
    const command = parsePromptCommand(payload.text)
    if (sending && !isImmediatePromptCommand(command)) {
      return
    }
    if (!andaClient.settings.token) {
      settingsOpen = true
    }
    if (activeSource) {
      if (command?.kind === 'stop' || command?.kind === 'cancel' || command?.kind === 'new') {
        messageQueue.pause(activeSource)
      } else if (command?.kind !== 'side') {
        messageQueue.resume(activeSource)
      }
    }
    await andaClient.sendPrompt(payload.text, payload.attachments)
  }

  async function stopActiveTask() {
    if (!andaClient.settings.token) {
      settingsOpen = true
      return
    }
    if (activeSource) {
      messageQueue.pause(activeSource)
    }
    await andaClient.stopActiveTask()
  }

  async function steerOrSendQueued(source: string, item: QueuedMessage) {
    if (!source) return
    if (!andaClient.settings.token) {
      settingsOpen = true
      return
    }
    const ch =
      andaClient.channels.get(source) ??
      (source === activeSource ? (andaClient.activeChannel ?? undefined) : undefined)
    const chStatus = ch?.status || (source === activeSource ? status : '')
    const chWorking =
      ['working', 'submitted', 'sending'].includes(chStatus) ||
      Boolean(ch?.sending) ||
      (source === activeSource && andaClient.sending)
    const prompt = chWorking ? formatSteerQueuedMessage(item) : formatQueuedMessagePrompt(item)
    if (!prompt && item.attachments.length === 0) return
    const removed = messageQueue.remove(source, item.id)
    if (!removed) return
    messageQueue.resume(source)
    try {
      await andaClient.sendPromptToSource(source, prompt, removed.attachments)
    } catch {
      messageQueue.prepend(source, removed)
      messageQueue.pause(source)
    }
  }

  async function sendVoiceTurn(payload: ComposerVoicePayload) {
    if (sending) return
    if (!andaClient.settings.token) {
      settingsOpen = true
    }
    await andaClient.sendVoiceTurn(payload)
  }

  function statusIconClass() {
    if (!andaClient.settings.token) return 'text-muted-foreground'
    if (['connected', 'ready', 'idle', 'completed'].includes(status)) {
      return 'text-emerald-700'
    }
    if (statusIsWarning) {
      return 'text-amber-700'
    }
    return 'text-stone-500'
  }

  function groupLabel(group: MessageGroup): string {
    const time = group.createdAt || group.updatedAt || group.messages[0]?.timestamp
    return (
      formatTimestamp(time, 'dateTime') ||
      (group.current ? getMessage('currentSession') : `#${group._id}`)
    )
  }
</script>

<svelte:head>
  <title>Anda Bot</title>
</svelte:head>

<div class="flex h-screen min-w-80 overflow-hidden bg-background text-foreground">
  <ChatChannelsSidebar
    {channels}
    localSource={andaClient.localSource}
    {activeSource}
    {sending}
    onSelect={(source) => andaClient.switchChannel(source)}
    onOpenFolder={openFolderChannel}
    onDelete={(source) => andaClient.deleteChannel(source)}
  />

  <div class="message-panel flex min-w-0 flex-1 flex-col overflow-hidden">
    <header class="message-header grid h-12 grid-cols-[1fr_auto] items-center gap-3 border-b px-3">
      <div class="min-w-0 text-center">
        <span
          class={badgeClass(
            'secondary',
            'message-status-badge mx-auto max-w-full gap-1.5 rounded-full text-xs'
          )}
        >
          {#if isBusy}
            <LoaderCircle class="size-3 shrink-0 animate-spin text-emerald-700" />
          {:else if statusIsWarning}
            <CircleAlert class={`size-3 shrink-0 ${statusIconClass()}`} />
          {:else}
            <Radio class={`size-3 shrink-0 ${statusIconClass()}`} />
          {/if}
          <span class="truncate">
            {andaClient.settings.token || status === 'starting'
              ? statusLabel(status)
              : getMessage('dashboardNoConnection')}
          </span>
        </span>
        {#if andaClient.systemMessage || (andaClient.settings.token && activeSource)}
          <p
            class="message-active-source truncate text-xs font-bold"
            title={andaClient.systemMessage?.text || activeSource}
          >
            {andaClient.systemMessage?.text ||
              (activeSource === andaClient.localSource
                ? getMessage('thisBrowserChat')
                : activeSource)}
          </p>
        {/if}
      </div>

      <div class="flex items-center gap-1">
        <button
          type="button"
          class={buttonClass('ghost', 'icon')}
          aria-label={getMessage('dashboardTitle')}
          title={getMessage('dashboardTitle')}
          onclick={openDashboardPage}
        >
          <LayoutDashboard class="size-4" />
        </button>
        <button
          type="button"
          class={buttonClass('ghost', 'icon')}
          aria-label={getMessage('settings')}
          title={getMessage('settings')}
          onclick={toggleSettingsPanel}
        >
          <Settings class="size-4" />
        </button>
      </div>
    </header>

    {#if settingsOpen}
      <ChatSettings bind:open={settingsOpen} bind:setupGuideOpen />
    {/if}

    <ChatTimeline
      source={activeSource || ''}
      messages={visibleMessageGroups.at(-1)?.messages || []}
      follow={plan}
      bind:viewport={messagesElement}
      scrollClass="message-scroll scrollbar-slim"
      contentClass="flex flex-col gap-3 px-3 py-4"
    >
      {#if !andaClient.activeChannel || andaClient.activeChannel.messageGroups.length === 0}
        <div class="message-empty m-auto grid max-w-64 place-items-center gap-2 text-center">
          <div class="message-empty-mark">
            <span class="message-empty-aura" aria-hidden="true"></span>
            <AndaMark track working={syncing} class="message-empty-panda" />
          </div>
          <div class="message-empty-title text-xs font-semibold">
            {#if !andaClient.settings.token && status !== 'starting'}
              <button class={buttonClass('outline', 'sm')} onclick={toggleSettingsPanel}>
                <Settings class="size-4" />{getMessage('dashboardConnectionSettings')}
              </button>
            {:else}
              {status === 'starting' || syncing ? getMessage('syncing') : statusLabel(status)}
            {/if}
          </div>
        </div>
      {:else}
        {#if hasPreviousConversations}
          <div class="flex justify-center">
            <button
              type="button"
              class={buttonClass('outline', 'xs', 'message-muted-button shadow-sm')}
              disabled={loadingPrevious}
              onclick={loadPreviousConversations}
            >
              {#if loadingPrevious}
                <LoaderCircle class="size-3 animate-spin" />
              {:else}
                <History class="size-3" />
              {/if}
              {getMessage('loadHistory')}
            </button>
          </div>
        {/if}

        {#each visibleMessageGroups as group (group._id)}
          <!-- Keeps a reading width when the chat fills a wide tab; the side panel is narrower. -->
          <section class="mx-auto grid w-full max-w-3xl gap-4">
            {#if visibleMessageGroups.length > 1}
              <div
                class="message-group-divider flex items-center justify-center gap-2 py-1 text-[10px] font-semibold"
              >
                <div
                  class={separatorClass('message-separator flex-1')}
                  data-orientation="horizontal"
                ></div>
                <span class="max-w-[70%] truncate">{groupLabel(group)}</span>
                <span
                  class={badgeClass(
                    'secondary',
                    'message-group-status rounded-full px-1.5 text-[10px]'
                  )}
                >
                  {statusLabel(group.status)}
                </span>
                <div
                  class={separatorClass('message-separator flex-1')}
                  data-orientation="horizontal"
                ></div>
              </div>
            {/if}

            {#each group.rows as row (row.id)}
              {#if row === liveRow}
                <!-- Shown on the working line, below the plan. -->
              {:else if row.kind === 'activity'}
                <ChatActivity {row} />
              {:else}
                <ChatMessageItem
                  message={row.message}
                  dockedActionId={pendingActions[0]?.id}
                  memoryActivity={memoryActivity.messages[row.message.id]}
                  quickPromptActive={andaClient.quickPrompts.has(row.message.text)}
                  {promptSkills}
                  onOpenSkill={openSkillInDashboard}
                  onToggleQuickPrompt={toggleQuickPrompt}
                  onQuote={andaClient.settings.token
                    ? (text) => queueQuote(text, 'quote')
                    : undefined}
                />
              {/if}
            {/each}
          </section>
        {/each}
        {#if plan.length}
          <div class="mx-auto w-full max-w-3xl">
            {#key activeSource + ':' + (visibleMessageGroups.findLast((group) => group.lastPromptId)?.lastPromptId || '')}
              <ChatPlan steps={plan} working={stoppable} />
            {/key}
          </div>
        {/if}
        {#if stoppable}
          <div class="mx-auto w-full max-w-3xl">
            <ChatWorkingIndicator
              label={getMessage('working')}
              step={currentStep}
              activity={liveRow}
            />
          </div>
        {/if}
      {/if}
    </ChatTimeline>

    {#if sideMessageCount > 0}
      <section class="message-side-tasks max-h-3/4 border-t backdrop-blur">
        <button
          type="button"
          class={buttonClass(
            'ghost',
            'default',
            'message-side-toggle flex h-10 w-full gap-2 px-3 text-left transition'
          )}
          aria-expanded={sideMessagesOpen}
          aria-label={getMessage(sideMessagesOpen ? 'collapseSideTasks' : 'expandSideTasks')}
          title={getMessage(sideMessagesOpen ? 'collapseSideTasks' : 'expandSideTasks')}
          onclick={toggleSideMessagesPanel}
        >
          <span
            class="message-side-icon grid size-6 shrink-0 place-items-center rounded-md border text-emerald-800 shadow-sm"
          >
            <Bot class="size-3.5" />
          </span>
          <span class="message-side-title min-w-0 flex-1 truncate text-xs font-bold">
            {getMessage('sideTasksLabel')}
          </span>
          <span
            class={badgeClass(
              'outline',
              'message-side-count rounded-full px-1.5 text-[10px] text-emerald-800'
            )}
          >
            {sideMessageCount}
          </span>
          {#if sideMessagesOpen}
            <ChevronDown class="message-side-chevron size-4 shrink-0" />
          {:else}
            <ChevronUp class="message-side-chevron size-4 shrink-0" />
          {/if}
        </button>

        {#if sideMessagesOpen}
          <div
            bind:this={sideMessagesElement}
            class="message-side-body scrollbar-slim overflow-y-auto border-t px-3 py-3"
          >
            <div class="grid gap-2">
              {#each sideTranscript.rows as row (row.id)}
                {#if row.kind === 'activity'}
                  <ChatActivity {row} />
                {:else}
                  <ChatMessageItem
                    message={row.message}
                    dockedActionId={pendingActions[0]?.id}
                    quickPromptActive={andaClient.quickPrompts.has(row.message.text)}
                    {promptSkills}
                    onOpenSkill={openSkillInDashboard}
                    onToggleQuickPrompt={toggleQuickPrompt}
                    onQuote={andaClient.settings.token
                      ? (text) => queueQuote(text, 'quote')
                      : undefined}
                  />
                {/if}
              {/each}
            </div>
          </div>
        {/if}
      </section>
    {/if}

    <ChatSelectionToolbar
      containers={[messagesElement, sideMessagesElement]}
      disabled={!andaClient.settings.token}
      onQuote={(text) => queueQuote(text, 'quote')}
      onSideQuestion={(text) => queueQuote(text, 'side')}
    />

    <footer class="message-footer border-t p-2.5 backdrop-blur">
      <ChatGptUsage model={andaClient.modelState.activeModel} />
      <ActionDock
        pending={pendingActions}
        onReply={(text) => sendPrompt({ text, attachments: [] })}
      />
      <ChatComposer
        placeholder={andaClient.settings.token
          ? getMessage('placeholderMessage')
          : getMessage('placeholderSettings')}
        {sending}
        working={isBusy}
        queueActive={stoppable}
        {stoppable}
        queuedMessages={messageQueue.items(activeSource || '')}
        queuePaused={messageQueue.isPaused(activeSource || '')}
        voiceAvailable={andaClient.voice.capabilities.transcription.length > 0}
        voiceCapabilities={andaClient.voice.capabilities}
        voiceSpeaking={andaClient.voice.speaking}
        voiceSource={andaClient.activeSource || undefined}
        onVoiceInterrupt={() => andaClient.voice.stopSpeaking()}
        onVoiceDuck={() => andaClient.voice.duckSpeaking()}
        onVoiceUnduck={() => andaClient.voice.unduckSpeaking()}
        onVoiceCommitCue={() => andaClient.voice.playCommitCue()}
        onRefreshVoiceCapabilities={() => andaClient.voice.refreshCapabilities().catch(() => {})}
        openSpeechInput={(signal, caption) => andaClient.voice.openTranscription(signal, caption)}
        warmSpeechInput={() => andaClient.voice.warmTranscription()}
        approvalMode={andaClient.settings.approvalMode || 'on_risk'}
        onApprovalModeChange={(mode) => andaClient.saveApprovalMode(mode)}
        memoryMode={andaClient.activeChannel?.memoryMode}
        memoryModeDisabled={!andaClient.activeChannel?.canChangeMemoryMode}
        onMemoryModeChange={andaClient.activeChannel
          ? (mode) => andaClient.activeChannel?.setMemoryMode(mode)
          : undefined}
        submitKeyMode={andaClient.settings.submitKeyMode}
        onSend={sendPrompt}
        onQueue={activeSource ? (draft) => messageQueue.enqueue(activeSource, draft) : undefined}
        onRemoveQueued={activeSource ? (id) => messageQueue.remove(activeSource, id) : undefined}
        onSteerQueued={activeSource
          ? (item) => void steerOrSendQueued(activeSource, item)
          : undefined}
        onClearQueue={activeSource ? () => messageQueue.clear(activeSource) : undefined}
        onStop={stopActiveTask}
        onVoiceSend={sendVoiceTurn}
        onBrowserSpeechStart={(language) => andaClient.voice.startSpeechRecognition(language)}
        onBrowserSpeechStop={() => andaClient.voice.stopSpeechRecognition()}
        onBrowserSpeechCancel={() => andaClient.voice.cancelSpeechRecognition()}
        onBrowserAudioStart={(mimeType) => andaClient.voice.startAudioCapture(mimeType)}
        onBrowserAudioStop={() => andaClient.voice.stopAudioCapture()}
        onBrowserAudioCancel={() => andaClient.voice.cancelAudioCapture()}
        onLoadSkills={() => andaClient.skills.listPrompts()}
        {promptSkills}
        mcpResources={andaClient.settings.token ? andaClient.mcp : undefined}
        {skillsRevision}
        quickPrompts={andaClient.quickPrompts.items}
        incomingAttachment={pageElementComposerAttachment}
        incomingDraft={promptDraftRequest}
        incomingQuote={quoteRequest?.source === (activeSource || '') ? quoteRequest : null}
        onUseQuickPrompt={(prompt) => andaClient.quickPrompts.use(prompt.text)}
        onRemoveQuickPrompt={(prompt) => andaClient.quickPrompts.remove(prompt.text)}
        onClearQuickPrompts={() => andaClient.quickPrompts.clear()}
      />
    </footer>
  </div>
</div>

<style>
  .message-panel {
    --message-bg: #ffffff;
    --message-user-bubble: #f4f4f4;
    --message-surface: #f7f7f7;
    --message-surface-strong: #f4f4f4;
    --message-surface-hover: #eeeeee;
    --message-border: #e6e6e6;
    --message-border-soft: #eeeeee;
    --message-text: #171717;
    --message-muted: #737373;
    --message-muted-soft: #a0a0a0;
    --chat-accent: #10b981;

    background: var(--message-bg);
    color: var(--message-text);
    color-scheme: light;
  }

  .message-header,
  .message-footer {
    border-color: var(--message-border);
    background: color-mix(in srgb, var(--message-bg) 94%, transparent);
  }

  :global(.message-scroll) {
    background: var(--message-bg);
    /* Text fades out under the header and into the footer instead of being cut. */
    mask-image: linear-gradient(
      to bottom,
      transparent,
      #000 12px,
      #000 calc(100% - 16px),
      transparent
    );
  }

  /* Anda waits on an empty chat: its eyes follow the pointer, a tap rolls it. */
  .message-empty-mark {
    position: relative;
    margin-bottom: 0.25rem;
    animation:
      message-empty-rise 700ms var(--anda-spring-soft) both,
      message-empty-float 6s ease-in-out 700ms infinite;
  }

  .message-empty-mark :global(.message-empty-panda) {
    position: relative;
    width: 3.25rem;
    height: auto;
  }

  .message-empty-aura {
    position: absolute;
    inset: -45% -60%;
    border-radius: 50%;
    background: conic-gradient(
      from var(--anda-comet-angle),
      #10b98166,
      #3b82f644,
      #f59e0b44,
      #10b98166
    );
    filter: blur(22px);
    opacity: 0.45;
    pointer-events: none;
    animation: message-empty-aura 14s linear infinite;
  }

  :global(.dark) .message-empty-aura {
    opacity: 0.3;
  }

  @keyframes message-empty-rise {
    from {
      opacity: 0;
      transform: translateY(10px);
      filter: blur(4px);
    }
  }

  @keyframes message-empty-float {
    50% {
      translate: 0 -4px;
    }
  }

  @keyframes message-empty-aura {
    to {
      --anda-comet-angle: 360deg;
    }
  }

  @media (prefers-reduced-motion: reduce) {
    .message-empty-mark,
    .message-empty-aura {
      animation: none;
    }
  }

  .message-status-badge,
  .message-group-status,
  .message-side-count {
    border-color: var(--message-border);
    background: var(--message-surface-strong);
    color: var(--message-muted);
  }

  .message-active-source,
  .message-empty-title,
  .message-side-title {
    color: var(--message-text);
  }

  .message-empty,
  .message-group-divider,
  .message-side-chevron {
    color: var(--message-muted);
  }

  .message-muted-button,
  .message-side-icon {
    border-color: var(--message-border);
    background: var(--message-surface-strong);
  }

  .message-muted-button {
    color: var(--message-muted);
  }

  .message-muted-button:hover,
  .message-side-toggle:hover {
    background: var(--message-surface-hover);
    color: var(--message-text);
  }

  .message-separator {
    background: var(--message-border-soft);
  }

  :global(.bookmark-jump-highlight) {
    border-radius: 0.75rem;
    animation: bookmark-jump-highlight 1800ms ease-out;
  }

  @keyframes bookmark-jump-highlight {
    0%,
    45% {
      background: color-mix(in srgb, #047857 14%, transparent);
      box-shadow: 0 0 0 3px color-mix(in srgb, #047857 18%, transparent);
    }
    100% {
      background: transparent;
      box-shadow: 0 0 0 0 transparent;
    }
  }

  .message-side-tasks {
    border-color: var(--message-border);
    background: color-mix(in srgb, var(--message-surface) 88%, transparent);
  }

  .message-side-body {
    border-color: var(--message-border);
  }

  :global(.dark) .message-panel {
    --message-bg: #2a2a2a;
    --message-user-bubble: #343434;
    --message-surface: #303030;
    --message-surface-strong: #343434;
    --message-surface-hover: #3a3a3a;
    --message-border: #424242;
    --message-border-soft: #3a3a3a;
    --message-text: #f4f4f4;
    --message-muted: #adadad;
    --message-muted-soft: #858585;
    --chat-accent: #34d399;

    color-scheme: dark;
  }
</style>
