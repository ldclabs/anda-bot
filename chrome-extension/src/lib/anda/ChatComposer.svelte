<script lang="ts" module>
  import { getMessage } from '$lib/i18n'
  import type {
    ChatAttachment,
    ApprovalMode,
    MemoryMode,
    PageAudioResult,
    PromptSkill,
    QuickPrompt,
    SubmitKeyMode,
    VoiceCapabilities,
    VoiceRecordingInput
  } from '$lib/anda/client/types'
  import type { PromptDraftRequest } from '$lib/anda/prompt-draft'
  import type { ComposerQuote, ComposerQuoteRequest } from '$lib/anda/chat/quotes'

  export interface ComposerSubmitPayload {
    text: string
    attachments: ChatAttachment[]
    quotes?: ComposerQuote[]
  }

  interface ApprovalModeOption {
    value: ApprovalMode
    icon: 'ask' | 'auto' | 'full' | 'custom'
  }

  const approvalModeOptions: ApprovalModeOption[] = [
    {
      value: 'request_approval',
      icon: 'ask'
    },
    {
      value: 'on_risk',
      icon: 'auto'
    },
    {
      value: 'full_access',
      icon: 'full'
    },
    {
      value: 'custom',
      icon: 'custom'
    }
  ]

  export type ComposerVoicePayload = VoiceRecordingInput
</script>

<script lang="ts">
  import AttachmentList from '$lib/anda/composer/AttachmentList.svelte'
  import QueuedMessages from '$lib/anda/composer/QueuedMessages.svelte'
  import QuoteList from '$lib/anda/composer/QuoteList.svelte'
  import {
    shouldQueuePrompt,
    type QueuedMessage,
    type QueuedMessageDraft
  } from '$lib/anda/composer/message-queue'
  import { applyQuoteToDraft, formatQuotedPrompt } from '$lib/anda/chat/quotes'
  import { prefersReducedMotion } from '$lib/anda/chat/entrance'
  import { fileToAttachment } from '$lib/anda/composer/attachments'
  import McpResourcePicker, {
    type McpResourceSource
  } from '$lib/anda/composer/McpResourcePicker.svelte'
  import DropdownMenu from '$lib/anda/DropdownMenu.svelte'
  import MemoryIcon from '$lib/anda/MemoryIcon.svelte'
  import { isImmediatePromptCommand, parsePromptCommand } from '$lib/anda/client/commands'
  import {
    buildPromptCommandSuggestions,
    firstEnabledPromptCommandIndex,
    promptSkillsCacheMs,
    readPromptCommandContext,
    scanPromptTokens,
    type PromptCommandSuggestion,
    type PromptTokenKind
  } from '$lib/anda/composer/prompt-commands'
  import PromptCommandPanel from '$lib/anda/composer/PromptCommandPanel.svelte'
  import Modal from '$lib/anda/Modal.svelte'
  import { isMacPlatform, speechRecognitionSupported } from '$lib/anda/composer/voice'
  import type { OpenSpeechInput } from '$lib/anda/client/live-transcription'
  import { VoiceRecorder } from '$lib/anda/composer/recorder.svelte'
  import VoicePanel from '$lib/anda/composer/VoicePanel.svelte'
  import {
    alertClass,
    alertDescriptionClass,
    buttonClass,
    textareaClass,
    tooltipArrowClass,
    tooltipContentClass
  } from '$lib/anda/ui'
  import {
    ArrowUp,
    AudioLines,
    CornerDownLeft,
    Keyboard,
    Check,
    LoaderCircle,
    Mic,
    Paperclip,
    Plus,
    Settings,
    Shield,
    ShieldAlert,
    ShieldCheck,
    Square,
    Trash2,
    Volume2,
    VolumeX,
    X
  } from '@lucide/svelte'
  import { DropdownMenu as Menu, Tooltip } from 'bits-ui'
  import { onDestroy, onMount, tick, untrack, type Snippet } from 'svelte'
  import { fade } from 'svelte/transition'

  let {
    disabled = false,
    connectAction,
    sending = false,
    placeholder = getMessage('placeholderMessage'),
    working = false,
    queueActive,
    stoppable = false,
    queuedMessages = [],
    queuePaused = false,
    voiceAvailable = false,
    voiceEnabled = true,
    browserSpeechEnabled = true,
    voiceCapabilities = { transcription: [], daemonTts: [], chromeTts: false },
    onSend,
    onQueue,
    onRemoveQueued,
    onSteerQueued,
    onClearQueue,
    onStop,
    onVoiceSend,
    onVoiceInterrupt,
    onVoiceDuck,
    onVoiceUnduck,
    onVoiceCommitCue,
    onConfigureVoice,
    onRefreshVoiceCapabilities,
    openSpeechInput,
    warmSpeechInput,
    voiceSpeaking = false,
    voiceSource,
    onBrowserSpeechStart,
    onBrowserSpeechStop,
    onBrowserSpeechCancel,
    onBrowserAudioStart,
    onBrowserAudioStop,
    onBrowserAudioCancel,
    onLoadSkills,
    promptSkills: externalPromptSkills,
    quickPrompts = [],
    onUseQuickPrompt,
    onRemoveQuickPrompt,
    onClearQuickPrompts,
    approvalMode = 'on_risk',
    approvalModeDisabled,
    onApprovalModeChange,
    memoryMode = 'standard',
    memoryModeDisabled = false,
    onMemoryModeChange,
    submitKeyMode = 'enter',
    incomingAttachment = null,
    incomingDraft = null,
    incomingQuote = null,
    initialDraft,
    onDraftChange,
    skillsRevision = 0,
    mcpResources,
    leadingActions,
    actions
  }: {
    disabled?: boolean
    connectAction?: { label: string; run: () => void }
    sending?: boolean
    placeholder?: string
    working?: boolean
    /** Overrides whether submitting enters queue mode (defaults to `working`). */
    queueActive?: boolean
    stoppable?: boolean
    queuedMessages?: QueuedMessage[]
    queuePaused?: boolean
    voiceAvailable?: boolean
    voiceEnabled?: boolean
    browserSpeechEnabled?: boolean
    voiceCapabilities?: VoiceCapabilities
    submitKeyMode?: SubmitKeyMode
    onSend: (payload: ComposerSubmitPayload) => Promise<void> | void
    onQueue?: (draft: QueuedMessageDraft) => void
    onRemoveQueued?: (id: string) => void
    onSteerQueued?: (item: QueuedMessage) => Promise<void> | void
    onClearQueue?: () => void
    onStop?: () => Promise<void> | void
    onVoiceInterrupt?: () => void
    onVoiceDuck?: () => void
    onVoiceUnduck?: () => void
    onVoiceCommitCue?: () => void
    onConfigureVoice?: () => void
    onRefreshVoiceCapabilities?: () => void | Promise<unknown>
    openSpeechInput?: OpenSpeechInput
    warmSpeechInput?: () => void
    voiceSpeaking?: boolean
    voiceSource?: string
    onVoiceSend?: (payload: ComposerVoicePayload) => Promise<void> | void
    onBrowserSpeechStart?: (language: string) => Promise<void>
    onBrowserSpeechStop?: () => Promise<string>
    onBrowserSpeechCancel?: () => Promise<void>
    onBrowserAudioStart?: (mimeType?: string) => Promise<void>
    onBrowserAudioStop?: () => Promise<PageAudioResult>
    onBrowserAudioCancel?: () => Promise<void>
    onLoadSkills?: () => Promise<PromptSkill[]>
    /** Optional externally managed skill catalog shared with the transcript. */
    promptSkills?: PromptSkill[]
    quickPrompts?: QuickPrompt[]
    onUseQuickPrompt?: (prompt: QuickPrompt) => Promise<void> | void
    onRemoveQuickPrompt?: (prompt: QuickPrompt) => Promise<void> | void
    onClearQuickPrompts?: () => Promise<void> | void
    approvalMode?: ApprovalMode
    approvalModeDisabled?: boolean
    onApprovalModeChange?: (mode: ApprovalMode) => Promise<void> | void
    memoryMode?: MemoryMode
    memoryModeDisabled?: boolean
    onMemoryModeChange?: (mode: MemoryMode) => void
    incomingAttachment?: ChatAttachment | null
    incomingDraft?: PromptDraftRequest | null
    incomingQuote?: ComposerQuoteRequest | null
    initialDraft?: ComposerSubmitPayload
    onDraftChange?: (draft: ComposerSubmitPayload) => void
    skillsRevision?: number
    /** The connected MCP servers' resources: with it, + also attaches one. */
    mcpResources?: McpResourceSource
    /** Extra controls at the end of the toolbar's left side, after approval
     * mode (the desktop puts its workspace folder picker here). */
    leadingActions?: Snippet
    /** Extra controls at the head of the toolbar's right side, before the
     * voice and send buttons (the desktop puts its model picker here). */
    actions?: Snippet
  } = $props()

  let text = $state(untrack(() => initialDraft?.text || ''))
  let attachments = $state<ChatAttachment[]>(untrack(() => initialDraft?.attachments || []))
  let quotes = $state<ComposerQuote[]>(untrack(() => initialDraft?.quotes || []))
  $effect(() => {
    const draft = { text, attachments, quotes }
    untrack(() => onDraftChange?.(draft))
  })
  let attachmentError = $state('')
  let stopPending = $state(false)
  let preparingAttachments = $state(false)
  let inputMode = $state<'text' | 'voice'>('text')
  let ttsEnabled = $state(false)
  let browserSpeechAvailable = $state(speechRecognitionSupported())

  // The four capture paths (page/local x speech/audio) live in VoiceRecorder;
  // this component only renders its state and forwards the two verbs.
  const recorder = new VoiceRecorder({
    capabilities: () => voiceCapabilities,
    ttsEnabled: () => ttsEnabled,
    interrupt: () => onVoiceInterrupt?.(),
    duck: () => onVoiceDuck?.(),
    unduck: () => onVoiceUnduck?.(),
    commitCue: () => onVoiceCommitCue?.(),
    openSpeechInput: (signal, caption) => openSpeechInput?.(signal, caption),
    warmSpeechInput: () => warmSpeechInput?.(),
    send: async (input) => {
      await onVoiceSend?.(input)
    },
    page: () => ({
      startSpeech: onBrowserSpeechStart,
      stopSpeech: onBrowserSpeechStop,
      cancelSpeech: onBrowserSpeechCancel,
      startAudio: onBrowserAudioStart,
      stopAudio: onBrowserAudioStop,
      cancelAudio: onBrowserAudioCancel
    })
  })
  let textareaElement: HTMLTextAreaElement | null = $state(null)
  let backdropElement: HTMLDivElement | null = $state(null)
  let fileInputElement: HTMLInputElement | null = $state(null)
  let textareaFocused = $state(false)
  let caretIndex = $state(0)
  let activePromptCommandIndex = $state(0)
  let promptCommandDismissedKey = $state('')
  let promptCommandSelectionKey = $state('')
  let promptSkills = $state<PromptSkill[]>([])
  let promptSkillsLoading = $state(false)
  let promptSkillsLoadedAt = $state(0)
  let promptSkillsError = $state('')
  let approvalModePending = $state(false)
  let approvalModeError = $state('')
  let clearQuickPromptsOpen = $state(false)
  let lastIncomingAttachmentId = ''
  let lastIncomingDraftId = ''
  let lastIncomingQuoteId = ''
  let shellElement: HTMLDivElement | null = $state(null)
  let sendButton: HTMLButtonElement | null = $state(null)
  // A sent draft lifts off the box while a ring spreads from the send button.
  interface Launch {
    id: number
    text: string
    textStyle: string
    ringX: number
    ringY: number
  }
  let launches = $state<Launch[]>([])
  let launchSeq = 0
  const launchTimers = new Set<number>()
  let dragDepth = 0
  let draggingFiles = $state(false)

  const composedText = $derived(formatQuotedPrompt(text, quotes))
  const hasDraft = $derived(
    Boolean(text.trim()) || attachments.length > 0 || quotes.length > 0
  )
  const memoryEnabled = $derived(memoryMode !== 'off')
  const memoryActionLabel = $derived(
    memoryEnabled ? getMessage('memoryModeDisable') : getMessage('memoryModeEnable')
  )
  const memoryTitle = $derived(
    memoryMode === 'off'
      ? getMessage('memoryModeOffDescription')
      : memoryMode === 'no_store'
        ? getMessage('memoryModeReadOnlyDescription')
        : getMessage('memoryModeOnDescription')
  )
  const memoryTooltip = $derived(
    memoryModeDisabled
      ? `${memoryTitle}\n${getMessage('memoryModeLockedHint')}`
      : `${memoryActionLabel}\n${memoryTitle}`
  )
  const draftCommand = $derived(parsePromptCommand(composedText))
  const draftBypassesSending = $derived(isImmediatePromptCommand(draftCommand))
  const isQueueActive = $derived(Boolean(onQueue) && (queueActive ?? working))
  const willQueue = $derived(isQueueActive && shouldQueuePrompt(composedText, true))
  const canSend = $derived(
    hasDraft && !disabled && !preparingAttachments && (willQueue || !sending || draftBypassesSending)
  )
  const submitTitle = $derived(
    willQueue
      ? submitKeyMode === 'modifier-enter'
        ? isMacPlatform()
          ? getMessage('queueWithCmdEnter')
          : getMessage('queueWithCtrlEnter')
        : getMessage('queueWithEnter')
      : submitKeyMode === 'modifier-enter'
        ? isMacPlatform()
          ? getMessage('sendWithCmdEnter')
          : getMessage('sendWithCtrlEnter')
        : getMessage('sendWithEnter')
  )
  const effectivePlaceholder = $derived(
    isQueueActive ? getMessage('queueMessagePlaceholder') : placeholder
  )
  const showQueueHint = $derived(
    isQueueActive && inputMode === 'text' && !hasDraft && !disabled && !connectAction
  )
  const showStopButton = $derived(Boolean(onStop) && stoppable && inputMode === 'text')
  const canUseBrowserSpeech = $derived(
    voiceEnabled &&
      browserSpeechEnabled &&
      (Boolean(onBrowserSpeechStart && onBrowserSpeechStop) || browserSpeechAvailable)
  )
  const canUseAndaVoice = $derived(
    voiceEnabled && (voiceAvailable || voiceCapabilities.transcription.length > 0)
  )
  const showLiveVoiceButton = $derived(
    inputMode === 'text' &&
      !connectAction &&
      !showStopButton &&
      !hasDraft &&
      canUseAndaVoice &&
      !disabled &&
      !sending &&
      !preparingAttachments
  )
  const showSubmitButton = $derived(
    inputMode === 'text' && !showLiveVoiceButton && (!showStopButton || hasDraft)
  )
  const stopTitle = $derived(
    getMessage(stopPending ? 'stoppingTask' : 'stopTask') ||
      (stopPending ? 'Stopping current task' : 'Stop current task')
  )
  const canUseSelectedVoiceProvider = $derived(
    recorder.provider === 'chrome' ? canUseBrowserSpeech : canUseAndaVoice
  )
  const selectedVoiceTtsAvailable = $derived(
    recorder.provider === 'chrome'
      ? voiceCapabilities.chromeTts
      : voiceCapabilities.daemonTts.length > 0
  )
  const canUseVoice = $derived(
    canUseBrowserSpeech || canUseAndaVoice || (voiceEnabled && Boolean(onConfigureVoice))
  )
  const canRecordVoice = $derived(
    canUseSelectedVoiceProvider &&
      !disabled &&
      !sending &&
      !preparingAttachments &&
      recorder.stage !== 'processing'
  )
  const voiceProviderLabel = $derived(
    recorder.provider === 'chrome' ? getMessage('browserVoiceProviderLabel') : 'Anda'
  )
  const voiceProviderTitle = $derived(
    recorder.provider === 'chrome' ? getMessage('useBrowserVoice') : getMessage('useAndaVoice')
  )
  const voiceStatus = $derived.by(() => {
    if (!canUseSelectedVoiceProvider) return getMessage('voiceNotConfigured')
    if (voiceSpeaking) return getMessage('voiceSpeaking')
    if (recorder.stage === 'recorded') return getMessage('voiceRecordingLimit')
    if (recorder.stage === 'recording') return getMessage('listening')
    return recorder.stage === 'processing' || sending ? getMessage('working') : getMessage('ready')
  })
  const voiceOrbStyle = $derived(`--voice-level: ${recorder.level.toFixed(3)}`)
  const availablePromptSkills = $derived(
    externalPromptSkills !== undefined ? externalPromptSkills : promptSkills
  )
  const knownSkillNames = $derived(new Set(availablePromptSkills.map((skill) => skill.name)))
  const composerHighlightSegments = $derived.by<
    Array<{ text: string; kind: PromptTokenKind | null }>
  >(() => {
    if (!text) return []
    const tokens = scanPromptTokens(text, knownSkillNames)
    if (!tokens.length) return []
    const segments: Array<{ text: string; kind: PromptTokenKind | null }> = []
    let cursor = 0
    for (const token of tokens) {
      if (token.start > cursor) {
        segments.push({ text: text.slice(cursor, token.start), kind: null })
      }
      segments.push({ text: text.slice(token.start, token.end), kind: token.kind })
      cursor = token.end
    }
    if (cursor < text.length) {
      segments.push({ text: text.slice(cursor), kind: null })
    }
    return segments
  })
  const hasPromptHighlights = $derived(composerHighlightSegments.length > 0)
  const promptCommandContext = $derived(readPromptCommandContext(text, caretIndex))
  const promptCommandSuggestions = $derived(
    buildPromptCommandSuggestions(
      promptCommandContext,
      availablePromptSkills,
      promptSkillsLoading,
      availablePromptSkills.length ? '' : promptSkillsError
    )
  )
  const promptCommandPanelOpen = $derived(
    textareaFocused &&
      inputMode === 'text' &&
      !disabled &&
      !sending &&
      promptCommandContext.open &&
      promptCommandContext.key !== promptCommandDismissedKey &&
      promptCommandSuggestions.length > 0
  )
  const promptCommandPanelTitle = $derived(
    promptCommandContext.mode === 'skill'
      ? getMessage('promptSkillsLabel')
      : getMessage('promptCommandsLabel')
  )
  const currentApprovalMode = $derived(
    approvalModeOptions.find((option) => option.value === approvalMode) || approvalModeOptions[1]
  )
  const CurrentApprovalIcon = $derived(approvalModeIcon(currentApprovalMode))

  let workingPersisted = $state(false)
  let workingTimeout: number | undefined

  $effect(() => {
    if (working || sending || recorder.stage === 'processing') {
      if (workingTimeout) {
        clearTimeout(workingTimeout)
        workingTimeout = undefined
      }
      workingPersisted = true
    } else if (workingPersisted) {
      workingTimeout = window.setTimeout(() => {
        workingPersisted = false
      }, 800)
    }
  })

  $effect(() => {
    if (!canUseVoice && inputMode === 'voice') {
      void recorder.cancel()
      inputMode = 'text'
    }
  })

  $effect(() => {
    const attachment = incomingAttachment
    if (!attachment || attachment.id === lastIncomingAttachmentId) {
      return
    }
    lastIncomingAttachmentId = attachment.id
    attachmentError = ''
    if (inputMode === 'voice') {
      void recorder.cancel()
      inputMode = 'text'
    }
    if (!attachments.some((item) => item.id === attachment.id)) {
      attachments = [...attachments, attachment]
    }
    void tick().then(() => {
      textareaElement?.focus()
      resizeTextarea()
    })
  })

  $effect(() => {
    const draft = incomingDraft
    if (!draft || draft.id === lastIncomingDraftId) {
      return
    }
    lastIncomingDraftId = draft.id
    text = draft.text
    attachments = []
    quotes = []
    attachmentError = ''
    promptCommandDismissedKey = ''
    caretIndex = text.length
    if (inputMode === 'voice') {
      void recorder.cancel()
      inputMode = 'text'
    }
    void tick().then(() => {
      resizeTextarea()
      textareaElement?.focus()
      textareaElement?.setSelectionRange(text.length, text.length)
      updateTextareaCaret()
    })
  })

  $effect(() => {
    const request = incomingQuote
    if (!request || request.id === lastIncomingQuoteId) {
      return
    }
    lastIncomingQuoteId = request.id
    const applied = applyQuoteToDraft(quotes, text, request)
    quotes = applied.quotes
    text = applied.text
    promptCommandDismissedKey = ''
    caretIndex = text.length
    if (inputMode === 'voice') {
      void recorder.cancel()
      inputMode = 'text'
    }
    void tick().then(() => {
      resizeTextarea()
      textareaElement?.focus()
      textareaElement?.setSelectionRange(text.length, text.length)
      updateTextareaCaret()
    })
  })

  $effect(() => {
    if (!promptCommandPanelOpen) {
      return
    }
    const nextSelectionKey = `${promptCommandContext.key}:${promptCommandSuggestions.map((suggestion) => suggestion.id).join('|')}`
    if (promptCommandSelectionKey !== nextSelectionKey) {
      promptCommandSelectionKey = nextSelectionKey
      activePromptCommandIndex = firstEnabledPromptCommandIndex(promptCommandSuggestions)
      return
    }
    if (activePromptCommandIndex >= promptCommandSuggestions.length) {
      activePromptCommandIndex = firstEnabledPromptCommandIndex(promptCommandSuggestions)
    }
  })

  $effect(() => {
    // A skills-changed event drops the cache so the next open refetches.
    // `ensurePromptSkillsLoaded` reads the very cache state it writes, so the
    // body stays untracked: tracking it makes this effect retrigger itself
    // after every load, which reloads forever and keeps the panel rerendering.
    skillsRevision
    untrack(() => {
      promptSkillsLoadedAt = 0
      if (promptCommandPanelOpen || (onLoadSkills && externalPromptSkills === undefined && /[$]/.test(text))) {
        void ensurePromptSkillsLoaded()
      }
    })
  })

  $effect(() => {
    // Skills surface in both `/` and `$` completion as well as inline
    // highlighting, so load them once when the panel opens or a `$` skill
    // reference appears in the draft (cached for promptSkillsCacheMs). An
    // externally managed list still refreshes through `onLoadSkills` when the
    // panel opens, so a failed first load (daemon not ready yet) recovers.
    const needsSkills =
      Boolean(onLoadSkills) &&
      (promptCommandPanelOpen ||
        (externalPromptSkills === undefined &&
          (text.includes('$') || /^\s*\/skill\b/i.test(text))))
    if (needsSkills) {
      untrack(() => void ensurePromptSkillsLoaded())
    }
  })

  $effect(() => {
    if (!hasPromptHighlights || !backdropElement || !textareaElement) {
      return
    }
    void text
    syncBackdropMetrics()
    if (typeof ResizeObserver === 'undefined') {
      return
    }
    const observer = new ResizeObserver(syncBackdropMetrics)
    observer.observe(textareaElement)
    return () => observer.disconnect()
  })

  $effect(() => {
    if (recorder.stage === 'idle') {
      if (!recorder.providerSelected && canUseAndaVoice && recorder.provider !== 'anda') {
        recorder.provider = 'anda'
      }
      if (recorder.provider === 'anda' && !canUseAndaVoice && canUseBrowserSpeech) {
        recorder.provider = 'chrome'
      }
      if (recorder.provider === 'chrome' && !canUseBrowserSpeech) {
        recorder.provider = 'anda'
      }
    }
    if (ttsEnabled && !selectedVoiceTtsAvailable) {
      ttsEnabled = false
    }
  })

  $effect(() => {
    if (recorder.continuous && (disabled || !canUseAndaVoice || inputMode !== 'voice'))
      void recorder.cancel()
  })

  // Never carry an open microphone across chats or hidden panels.
  $effect(() => {
    const source = voiceSource
    return () => {
      if (source && inputMode === 'voice') void recorder.cancel()
    }
  })

  onMount(() => {
    const hide = () => {
      if (document.hidden && recorder.continuous) void recorder.cancel()
    }
    document.addEventListener('visibilitychange', hide)
    browserSpeechAvailable = speechRecognitionSupported()
    return () => document.removeEventListener('visibilitychange', hide)
  })

  onDestroy(() => {
    clearTimeout(workingTimeout)
    for (const timer of launchTimers) clearTimeout(timer)
    void recorder.cancel()
  })

  function isSubmitEvent(event: KeyboardEvent): boolean {
    if (
      disabled ||
      (!willQueue && sending && !draftBypassesSending) ||
      preparingAttachments ||
      event.isComposing
    ) {
      return false
    }
    if (event.keyCode === 229) {
      return false
    }
    const isEnter = event.key === 'Enter' || event.code === 'Enter' || event.keyCode === 13
    if (!isEnter) {
      return false
    }
    const submitModifierPressed = isMacPlatform() ? event.metaKey : event.ctrlKey
    if (submitKeyMode === 'modifier-enter') {
      return submitModifierPressed && !event.shiftKey && !event.altKey
    }
    if (willQueue && submitModifierPressed && !event.shiftKey && !event.altKey) {
      return true
    }
    return !event.shiftKey && !event.metaKey && !event.ctrlKey && !event.altKey
  }

  function movePromptCommandSelection(delta: number) {
    if (promptCommandSuggestions.length === 0) {
      return
    }
    let nextIndex = activePromptCommandIndex
    for (let step = 0; step < promptCommandSuggestions.length; step += 1) {
      nextIndex =
        (nextIndex + delta + promptCommandSuggestions.length) % promptCommandSuggestions.length
      if (!promptCommandSuggestions[nextIndex]?.disabled) {
        activePromptCommandIndex = nextIndex
        return
      }
    }
  }

  async function ensurePromptSkillsLoaded() {
    const now = Date.now()
    if (
      promptSkillsLoading ||
      (promptSkillsLoadedAt > 0 && now - promptSkillsLoadedAt < promptSkillsCacheMs)
    ) {
      return
    }

    promptSkillsLoading = true
    promptSkillsError = ''
    try {
      promptSkills = onLoadSkills ? await onLoadSkills() : []
    } catch (error) {
      promptSkills = []
      promptSkillsError = error instanceof Error ? error.message : String(error)
    } finally {
      promptSkillsLoadedAt = Date.now()
      promptSkillsLoading = false
    }
  }

  async function applyPromptCommandSuggestion(suggestion: PromptCommandSuggestion | undefined) {
    if (!suggestion || suggestion.disabled || !promptCommandContext.open) {
      return
    }

    const prefix = text.slice(0, promptCommandContext.replaceStart)
    const suffix = text.slice(promptCommandContext.replaceEnd)
    const trimmedTrailingSpace = suggestion.insertText.endsWith(' ') && /^[ \t]/.test(suffix)
    const insertText = trimmedTrailingSpace
      ? suggestion.insertText.slice(0, -1)
      : suggestion.insertText
    text = `${prefix}${insertText}${suffix}`
    const nextCaret = prefix.length + insertText.length + (trimmedTrailingSpace ? 1 : 0)
    promptCommandDismissedKey = ''
    await tick()
    textareaElement?.focus()
    textareaElement?.setSelectionRange(nextCaret, nextCaret)
    textareaFocused = true
    caretIndex = nextCaret
    resizeTextarea()
  }

  async function applyQuickPrompt(prompt: QuickPrompt) {
    if (disabled || inputMode !== 'text') {
      return
    }
    text = prompt.text
    const nextCaret = text.length
    promptCommandDismissedKey = ''
    caretIndex = nextCaret
    await onUseQuickPrompt?.(prompt)
    await tick()
    textareaElement?.focus()
    textareaElement?.setSelectionRange(nextCaret, nextCaret)
    textareaFocused = true
    caretIndex = nextCaret
    resizeTextarea()
  }

  async function removeQuickPrompt(prompt: QuickPrompt) {
    await onRemoveQuickPrompt?.(prompt)
  }

  async function clearQuickPrompts() {
    clearQuickPromptsOpen = false
    await onClearQuickPrompts?.()
  }

  async function selectApprovalMode(mode: ApprovalMode) {
    approvalModeError = ''
    approvalModePending = true
    try {
      await onApprovalModeChange?.(mode)
    } catch (error) {
      approvalModeError = error instanceof Error ? error.message : String(error)
    } finally {
      approvalModePending = false
    }
  }

  function approvalModeLabel(option: ApprovalModeOption): string {
    switch (option.value) {
      case 'request_approval':
        return getMessage('approvalModeRequestApprovalLabel')
      case 'full_access':
        return getMessage('approvalModeFullAccessLabel')
      case 'custom':
        return getMessage('approvalModeCustomLabel')
      default:
        return getMessage('approvalModeOnRiskLabel')
    }
  }

  function approvalModeDescription(option: ApprovalModeOption): string {
    switch (option.value) {
      case 'request_approval':
        return getMessage('approvalModeRequestApprovalDescription')
      case 'full_access':
        return getMessage('approvalModeFullAccessDescription')
      case 'custom':
        return getMessage('approvalModeCustomDescription')
      default:
        return getMessage('approvalModeOnRiskDescription')
    }
  }

  function approvalModeIcon(option: ApprovalModeOption) {
    switch (option.icon) {
      case 'ask':
        return ShieldAlert
      case 'full':
        return ShieldCheck
      case 'custom':
        return Settings
      default:
        return Shield
    }
  }

  function handlePromptCommandKeydown(event: KeyboardEvent): boolean {
    if (
      !promptCommandPanelOpen ||
      event.metaKey ||
      event.ctrlKey ||
      event.altKey ||
      event.isComposing
    ) {
      return false
    }

    if (event.key === 'ArrowDown') {
      event.preventDefault()
      movePromptCommandSelection(1)
      return true
    }
    if (event.key === 'ArrowUp') {
      event.preventDefault()
      movePromptCommandSelection(-1)
      return true
    }
    if ((event.key === 'Enter' && !event.shiftKey) || event.key === 'Tab') {
      const suggestion = promptCommandSuggestions[activePromptCommandIndex]
      // A status row (loading, empty, error) has nothing to apply: let Enter
      // send the draft, so a mid-paragraph `$HOME` or `$100` never blocks it.
      if (event.key === 'Enter' && (!suggestion || suggestion.disabled)) {
        return false
      }
      event.preventDefault()
      void applyPromptCommandSuggestion(suggestion)
      return true
    }
    if (event.key === 'Escape') {
      event.preventDefault()
      promptCommandDismissedKey = promptCommandContext.key
      return true
    }
    return false
  }

  function updateTextareaCaret() {
    if (!textareaElement) {
      return
    }
    caretIndex = textareaElement.selectionStart ?? text.length
  }

  function syncBackdropMetrics() {
    if (!backdropElement || !textareaElement) {
      return
    }
    backdropElement.scrollTop = textareaElement.scrollTop
    backdropElement.scrollLeft = textareaElement.scrollLeft
    const clientWidth = textareaElement.clientWidth
    backdropElement.style.width = clientWidth > 0 ? `${clientWidth}px` : ''
  }

  function handleTextareaInput() {
    promptCommandDismissedKey = ''
    updateTextareaCaret()
    resizeTextarea()
    syncBackdropMetrics()
  }

  function handleTextareaFocus() {
    textareaFocused = true
    updateTextareaCaret()
  }

  function handleTextareaBlur() {
    window.setTimeout(() => {
      textareaFocused = false
    }, 80)
  }

  async function editQueuedItem(item: QueuedMessage) {
    if (!onRemoveQueued) return
    if (hasDraft && onQueue) {
      onQueue({ text, attachments, quotes })
    }
    onRemoveQueued(item.id)
    text = item.text
    attachments = [...item.attachments]
    quotes = [...item.quotes]
    attachmentError = ''
    promptCommandDismissedKey = ''
    caretIndex = text.length
    if (inputMode === 'voice') {
      void recorder.cancel()
      inputMode = 'text'
    }
    await tick()
    resizeTextarea()
    textareaElement?.focus()
    textareaElement?.setSelectionRange(text.length, text.length)
    updateTextareaCaret()
  }

  async function submitMessage() {
    if (connectAction && !disabled) {
      connectAction.run()
      return
    }
    if (!canSend) {
      return
    }
    if (willQueue && onQueue) {
      onQueue({ text, attachments, quotes })
      text = ''
      attachments = []
      quotes = []
      attachmentError = ''
      inputMode = 'text'
      promptCommandDismissedKey = ''
      caretIndex = 0
      await tick()
      resizeTextarea()
      textareaElement?.focus()
      return
    }
    const payload: ComposerSubmitPayload = {
      text: formatQuotedPrompt(text, quotes),
      attachments
    }
    launch(payload.text)
    // Clear optimistically: a send can take a while (e.g. /side runs inline on
    // the daemon) and the draft lingering in the box reads as "not sent".
    const draftText = text
    const draftAttachments = attachments
    const draftQuotes = quotes
    text = ''
    attachments = []
    quotes = []
    attachmentError = ''
    inputMode = 'text'
    promptCommandDismissedKey = ''
    caretIndex = 0
    await tick()
    resizeTextarea()
    try {
      await onSend(payload)
    } catch (_error) {
      // The send never reached the daemon; restore the draft for a retry
      // unless the user has already started typing something new.
      if (!text.trim() && attachments.length === 0 && quotes.length === 0) {
        text = draftText
        attachments = draftAttachments
        quotes = draftQuotes
        await tick()
        resizeTextarea()
      }
    }
  }

  function launch(draft: string) {
    if (!shellElement || prefersReducedMotion()) return
    const shell = shellElement.getBoundingClientRect()
    const button = sendButton?.getBoundingClientRect()
    let textStyle = ''
    if (textareaElement && draft) {
      const style = getComputedStyle(textareaElement)
      const box = textareaElement.getBoundingClientRect()
      textStyle = `left: ${box.left - shell.left}px; top: ${box.top - shell.top}px; width: ${box.width}px; height: ${box.height}px; font: ${style.font}; padding: ${style.padding}; letter-spacing: ${style.letterSpacing}`
    }
    const id = ++launchSeq
    launches = [
      ...launches,
      {
        id,
        text: draft,
        textStyle,
        ringX: button ? button.left + button.width / 2 - shell.left : shell.width - 24,
        ringY: button ? button.top + button.height / 2 - shell.top : shell.height - 24
      }
    ]
    const timer = window.setTimeout(() => {
      launchTimers.delete(timer)
      launches = launches.filter((item) => item.id !== id)
    }, 900)
    launchTimers.add(timer)
  }

  // The border lights up around the pointer.
  function trackPointer(event: PointerEvent) {
    const shell = event.currentTarget as HTMLElement
    const rect = shell.getBoundingClientRect()
    shell.style.setProperty('--spot-x', `${event.clientX - rect.left}px`)
    shell.style.setProperty('--spot-y', `${event.clientY - rect.top}px`)
  }

  // Clicking empty padding or toolbar space inside the card focuses the input.
  function handleShellClick(event: MouseEvent) {
    if (inputMode !== 'text' || disabled || !textareaElement) return
    if (window.getSelection()?.toString()) return
    const target = event.target as HTMLElement | null
    if (
      target?.closest(
        'button, a, input, textarea, select, [role="button"], [role="switch"], [role="menuitem"]'
      )
    ) {
      return
    }
    textareaElement.focus()
  }

  async function stopTask() {
    if (!onStop || stopPending) {
      return
    }
    stopPending = true
    try {
      await onStop()
    } finally {
      stopPending = false
    }
  }

  function handleKeydown(event: KeyboardEvent) {
    if (handlePromptCommandKeydown(event)) {
      return
    }
    if (
      event.key === 'Backspace' &&
      quotes.length > 0 &&
      !event.isComposing &&
      !event.metaKey &&
      !event.ctrlKey &&
      !event.altKey &&
      (!text ||
        (textareaElement &&
          textareaElement.selectionStart === 0 &&
          textareaElement.selectionEnd === 0))
    ) {
      event.preventDefault()
      quotes = quotes.slice(0, -1)
      return
    }
    if (isSubmitEvent(event)) {
      event.preventDefault()
      void submitMessage()
      return
    }
  }

  function resizeTextarea() {
    if (!textareaElement) {
      return
    }
    if (typeof CSS !== 'undefined' && CSS.supports?.('field-sizing', 'content')) {
      textareaElement.style.height = ''
      return
    }
    textareaElement.style.height = 'auto'
    textareaElement.style.height = `${Math.min(textareaElement.scrollHeight, 150)}px`
  }

  function openFileDialog() {
    if (disabled || preparingAttachments) {
      return
    }
    fileInputElement?.click()
  }

  async function handleFileInput(event: Event) {
    const input = event.currentTarget as HTMLInputElement
    await addFiles(input.files)
    input.value = ''
  }

  function handleDragenter(event: DragEvent) {
    if (disabled || !event.dataTransfer?.types.includes('Files')) {
      return
    }
    dragDepth += 1
    draggingFiles = true
  }

  function handleDragleave() {
    if (!draggingFiles) {
      return
    }
    dragDepth = Math.max(0, dragDepth - 1)
    draggingFiles = dragDepth > 0
  }

  async function handleDrop(event: DragEvent) {
    event.preventDefault()
    dragDepth = 0
    draggingFiles = false
    if (disabled) {
      return
    }
    await addFiles(event.dataTransfer?.files || null)
  }

  function handleDragover(event: DragEvent) {
    if (!disabled) {
      event.preventDefault()
    }
  }

  async function handlePaste(event: ClipboardEvent) {
    if (disabled) return
    const items = event.clipboardData?.items
    if (!items) return

    const files: File[] = []
    for (let i = 0; i < items.length; i++) {
      if (items[i].kind === 'file') {
        const file = items[i].getAsFile()
        if (file) files.push(file)
      }
    }

    if (files.length > 0) {
      event.preventDefault()
      await addFiles(files)
    }
  }

  async function addFiles(fileList: FileList | File[] | null) {
    if (!fileList || fileList.length === 0) {
      return
    }
    attachmentError = ''
    preparingAttachments = true
    // A file that cannot be attached (too large, unreadable) is reported
    // without dropping the others picked with it.
    const nextAttachments: ChatAttachment[] = []
    const errors: string[] = []
    for (const file of Array.from(fileList)) {
      try {
        nextAttachments.push(await fileToAttachment(file))
      } catch (error) {
        errors.push(error instanceof Error ? error.message : String(error))
      }
    }
    const existingIds = new Set(attachments.map((attachment) => attachment.id))
    attachments = [
      ...attachments,
      ...nextAttachments.filter((attachment) => !existingIds.has(attachment.id))
    ]
    attachmentError = errors.join('\n')
    preparingAttachments = false
  }

  function removeAttachment(id: string) {
    attachments = attachments.filter((attachment) => attachment.id !== id)
  }

  function removeQuote(id: string) {
    quotes = quotes.filter((quote) => quote.id !== id)
    void tick().then(() => textareaElement?.focus())
  }

  let resourcePickerOpen = $state(false)
  const attachMenuItems = [
    { value: 'files', label: getMessage('attachFiles') },
    { value: 'mcp', label: getMessage('attachMcpResource') }
  ] as const

  function attachFrom(choice: 'files' | 'mcp') {
    if (choice === 'mcp') {
      attachmentError = ''
      resourcePickerOpen = true
    } else {
      openFileDialog()
    }
  }

  function addAttachments(items: ChatAttachment[]) {
    const existingIds = new Set(attachments.map((attachment) => attachment.id))
    attachments = [...attachments, ...items.filter((item) => !existingIds.has(item.id))]
  }

  function refreshVoiceCapabilitiesIfNeeded() {
    if (
      voiceCapabilities.transcription.length === 0 ||
      voiceCapabilities.daemonTts.length === 0
    ) {
      return onRefreshVoiceCapabilities?.()
    }
  }

  function toggleContinuousVoice() {
    void recorder.toggleContinuous(async (signal) => {
      await refreshVoiceCapabilitiesIfNeeded()
      if (!signal.aborted && selectedVoiceTtsAvailable) ttsEnabled = true
    })
  }

  function startContinuousVoiceMode() {
    if (!showLiveVoiceButton) return
    inputMode = 'voice'
    recorder.error = ''
    if (recorder.provider !== 'anda') {
      recorder.selectProvider('anda')
    }
    if (!recorder.continuous) {
      toggleContinuousVoice()
    }
  }

  function toggleInputMode() {
    if (inputMode === 'voice') {
      void recorder.cancel()
      inputMode = 'text'
      void tick().then(() => textareaElement?.focus())
      return
    }
    if (canUseVoice) {
      inputMode = 'voice'
      recorder.error = ''
      void refreshVoiceCapabilitiesIfNeeded()
    }
  }
</script>

<form
  class="contents"
  onsubmit={(event) => {
    event.preventDefault()
    void submitMessage()
  }}
  onpaste={handlePaste}
  ondrop={handleDrop}
  ondragover={handleDragover}
  ondragenter={handleDragenter}
  ondragleave={handleDragleave}
>
  <input
    bind:this={fileInputElement}
    type="file"
    multiple
    class="hidden"
    onchange={handleFileInput}
  />
  {#if mcpResources}
    <McpResourcePicker
      bind:open={resourcePickerOpen}
      source={mcpResources}
      onAttach={addAttachments}
    />
  {/if}

  {#if queuedMessages.length}
    <QueuedMessages
      items={queuedMessages}
      working={isQueueActive}
      paused={queuePaused}
      {disabled}
      onEdit={onRemoveQueued ? editQueuedItem : undefined}
      onRemove={onRemoveQueued}
      onSteer={onSteerQueued}
      onClear={onClearQueue}
    />
  {/if}

  <!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_static_element_interactions -->
  <div
    bind:this={shellElement}
    class="composer-shell"
    class:composer-working={workingPersisted}
    class:composer-dragging={draggingFiles}
    aria-busy={workingPersisted}
    onpointermove={trackPointer}
    onclick={handleShellClick}
  >
    <span class="composer-spotlight" aria-hidden="true"></span>
    {#each launches as item (item.id)}
      <span
        class="composer-ring"
        style:left="{item.ringX}px"
        style:top="{item.ringY}px"
        aria-hidden="true"
      ></span>
      {#if item.text}
        <div class="composer-flight" style={item.textStyle} aria-hidden="true">{item.text}</div>
      {/if}
    {/each}
    {#if draggingFiles}
      <div class="composer-drop" aria-hidden="true" transition:fade={{ duration: 140 }}>
        <svg class="composer-drop-outline"><rect /></svg>
        <span class="composer-drop-label">
          <Paperclip class="size-4" />
          {getMessage('attachFiles')}
        </span>
      </div>
    {/if}
    <AttachmentList {attachments} onRemove={removeAttachment} />

    {#if attachmentError}
      <div
        role="alert"
        class={alertClass(
          'rounded-md border-amber-200 bg-amber-50 px-2 py-1 text-xs text-amber-800'
        )}
      >
        <div class={alertDescriptionClass('text-xs whitespace-pre-line text-amber-800')}>
          {attachmentError}
        </div>
      </div>
    {/if}

    {#if inputMode === 'voice'}
      <VoicePanel
        voiceStage={recorder.stage}
        {sending}
        {canRecordVoice}
        continuous={recorder.continuous}
        speaking={voiceSpeaking}
        onInterrupt={() => onVoiceInterrupt?.()}
        onContinuous={toggleContinuousVoice}
        {voiceOrbStyle}
        {voiceStatus}
        voiceProvider={recorder.provider}
        {canUseBrowserSpeech}
        {canUseAndaVoice}
        voiceTranscript={recorder.transcript}
        onToggleRecording={() => recorder.toggle()}
        onSelectVoiceProvider={(provider) => recorder.selectProvider(provider)}
        {onConfigureVoice}
      />
      {#if recorder.error}
        <div
          role="alert"
          class={alertClass(
            'rounded-md border-amber-200 bg-amber-50 px-2 py-1 text-xs text-amber-800'
          )}
        >
          <div class={alertDescriptionClass('text-xs text-amber-800')}>
            {recorder.error}
          </div>
        </div>
      {/if}
    {:else}
      {#if quickPrompts.length}
        <div class="quick-prompts-row" aria-label={getMessage('quickPromptsLabel')}>
          <div class="quick-prompts-scroll">
            {#each quickPrompts as prompt (prompt.id)}
              <span class="quick-prompt-chip">
                <button
                  type="button"
                  class="quick-prompt-main"
                  aria-label={getMessage('useQuickPrompt', prompt.text)}
                  title={getMessage('useQuickPrompt', prompt.text)}
                  {disabled}
                  onclick={() => applyQuickPrompt(prompt)}
                >
                  {prompt.text}
                </button>
                <button
                  type="button"
                  class="quick-prompt-remove"
                  disabled={disabled || !onRemoveQuickPrompt}
                  aria-label={getMessage('removeQuickPromptItem', prompt.text)}
                  title={getMessage('removeQuickPromptItem', prompt.text)}
                  onclick={() => removeQuickPrompt(prompt)}
                >
                  <X class="size-3" />
                </button>
              </span>
            {/each}
          </div>
          {#if onClearQuickPrompts && quickPrompts.length > 1}
            <button
              type="button"
              class={buttonClass('ghost', 'icon-xs', 'quick-prompts-clear composer-icon-button')}
              aria-label={getMessage('clearQuickPrompts')}
              title={getMessage('clearQuickPrompts')}
              onclick={() => (clearQuickPromptsOpen = true)}
            >
              <Trash2 class="size-3" />
            </button>
          {/if}
        </div>
      {/if}
      <div class="prompt-input-wrap">
        {#if promptCommandPanelOpen}
          <PromptCommandPanel
            title={promptCommandPanelTitle}
            suggestions={promptCommandSuggestions}
            activeIndex={activePromptCommandIndex}
            onApply={applyPromptCommandSuggestion}
          />
        {/if}
        <div class="composer-input-flow" class:has-quotes={quotes.length > 0}>
          <QuoteList {quotes} onRemove={removeQuote} />
          <div class="composer-editor-stack">
            {#if hasPromptHighlights}
              <div
                bind:this={backdropElement}
                dir="auto"
                aria-hidden="true"
                class="composer-highlight-backdrop px-1.5 py-1 text-base leading-5.5 md:text-sm"
              >{#each composerHighlightSegments as segment, index (index)}{#if segment.kind}<mark class="composer-prompt-mark composer-prompt-mark-{segment.kind}">{segment.text}</mark>{:else}{segment.text}{/if}{/each}{#if text.endsWith('\n')}{'\u200B'}{/if}</div>
            {/if}
            <textarea
              bind:this={textareaElement}
              bind:value={text}
              dir="auto"
              rows={1}
              placeholder={quotes.length > 0 ? '' : effectivePlaceholder}
              spellcheck="true"
              {disabled}
              aria-haspopup="listbox"
              class={textareaClass(
                `composer-textarea h-auto max-h-38 min-h-8 resize-none overflow-y-auto rounded-none border-0 bg-transparent px-1.5 py-1 leading-5.5 shadow-none focus-visible:ring-0 disabled:opacity-60 dark:bg-transparent ${
                  hasPromptHighlights ? 'composer-textarea-highlighted' : ''
                }`
              )}
              onkeydown={handleKeydown}
              oninput={handleTextareaInput}
              onscroll={syncBackdropMetrics}
              onfocus={handleTextareaFocus}
              onblur={handleTextareaBlur}
              onclick={updateTextareaCaret}
              onkeyup={updateTextareaCaret}
              onselect={updateTextareaCaret}></textarea>
          </div>
        </div>
        {#if showQueueHint}
          <span class="composer-queue-hint" aria-hidden="true">
            <span>{getMessage('queueMessage')}</span>
            {#if submitKeyMode === 'modifier-enter'}
              <kbd>{isMacPlatform() ? '⌘' : 'Ctrl'}</kbd><kbd>↵</kbd>
            {:else}
              <kbd>↵</kbd><span class="composer-queue-sep">/</span><kbd
                >{isMacPlatform() ? '⌘' : 'Ctrl'}</kbd
              ><kbd>↵</kbd>
            {/if}
          </span>
        {/if}
      </div>
    {/if}

    {#if approvalModeError}
      <div role="alert" class={alertClass('px-2 py-1 text-xs')}>
        <div class={alertDescriptionClass('text-xs')}>{approvalModeError}</div>
      </div>
    {/if}

    <div class="composer-toolbar">
      <div class="composer-toolbar-group">
        {#if mcpResources}
          <DropdownMenu
            class={buttonClass('ghost', 'icon-sm', 'composer-icon-button rounded-full')}
            items={attachMenuItems}
            onSelect={attachFrom}
            disabled={disabled || preparingAttachments}
            ariaLabel={getMessage('attachMenu')}
            title={getMessage('attachMenu')}
          >
            {#snippet trigger()}
              {#if preparingAttachments}
                <LoaderCircle class="size-4 animate-spin" />
              {:else}
                <Plus class="size-4.5" />
              {/if}
            {/snippet}
          </DropdownMenu>
        {:else}
          <button
            type="button"
            class={buttonClass('ghost', 'icon-sm', 'composer-icon-button rounded-full')}
            disabled={disabled || preparingAttachments}
            aria-label={getMessage('attachFiles')}
            title={getMessage('attachFiles')}
            onclick={openFileDialog}
          >
            {#if preparingAttachments}
              <LoaderCircle class="size-4 animate-spin" />
            {:else}
              <Plus class="size-4.5" />
            {/if}
          </button>
        {/if}

        {#if onMemoryModeChange}
          <span class="inline-flex shrink-0" title={memoryTooltip}>
            <button
              type="button"
              role="switch"
              aria-checked={memoryEnabled}
              aria-label={getMessage('memoryModeToggle')}
              class={buttonClass(
                'ghost',
                'sm',
                'composer-memory-toggle composer-icon-button h-8 gap-1.5 rounded-full px-2'
              )}
              disabled={disabled || memoryModeDisabled || sending || working || recorder.stage !== 'idle'}
              onclick={() => onMemoryModeChange?.(memoryEnabled ? 'off' : 'standard')}
            >
              <MemoryIcon class="composer-memory-icon size-4.5" />
              <span class="composer-memory-track" aria-hidden="true"></span>
            </button>
          </span>
        {/if}

        <Menu.Root dir={document.documentElement.dir === 'rtl' ? 'rtl' : 'ltr'}>
          <Menu.Trigger
            class={buttonClass(
              'ghost',
              'sm',
              'approval-mode-button composer-icon-button h-8 max-w-48 min-w-0 gap-1.5 rounded-full px-2.5 font-normal'
            )}
            disabled={(approvalModeDisabled ?? disabled) || approvalModePending}
            aria-label={`${getMessage('approvalModeMenuAria')}, ${approvalModeLabel(currentApprovalMode)}`}
            aria-busy={approvalModePending}
            title={approvalModeDescription(currentApprovalMode)}
          >
            {#if approvalModePending}<LoaderCircle
                class="size-4 animate-spin"
              />{:else}<CurrentApprovalIcon class="size-4" />{/if}
            <span class="truncate">{approvalModeLabel(currentApprovalMode)}</span>
          </Menu.Trigger>
          <Menu.Portal>
            <Menu.Content
              side="top"
              align="start"
              sideOffset={8}
              collisionPadding={8}
              data-slot="dropdown-menu-content"
              aria-label={getMessage('approvalModeMenuAria')}
              class="z-50 max-h-[var(--bits-dropdown-menu-content-available-height)] w-80 max-w-[var(--bits-dropdown-menu-content-available-width)] overflow-y-auto rounded-xl border bg-popover p-1.5 text-popover-foreground shadow-md"
            >
              <Menu.Group>
                <Menu.GroupHeading class="px-2 py-1 text-xs font-semibold text-muted-foreground"
                  >{getMessage('approvalModeMenuPrompt')}</Menu.GroupHeading
                >
                <Menu.RadioGroup value={approvalMode}>
                  {#each approvalModeOptions as option (option.value)}
                    {@const Icon = approvalModeIcon(option)}
                    <Menu.RadioItem
                      value={option.value}
                      onSelect={() => void selectApprovalMode(option.value)}
                      class="flex min-w-0 items-start gap-2 rounded-md px-2 py-2 text-start text-sm outline-none data-highlighted:bg-accent data-highlighted:text-accent-foreground"
                    >
                      <Icon class="mt-0.5 size-4 shrink-0" />
                      <span class="min-w-0 flex-1"
                        ><span class="block font-semibold">{approvalModeLabel(option)}</span>
                        <span class="block text-xs text-muted-foreground"
                          >{approvalModeDescription(option)}</span
                        ></span
                      >
                      {#if approvalMode === option.value}<Check
                          class="mt-0.5 size-4 shrink-0"
                        />{/if}
                    </Menu.RadioItem>
                  {/each}
                </Menu.RadioGroup>
              </Menu.Group>
            </Menu.Content>
          </Menu.Portal>
        </Menu.Root>

        {@render leadingActions?.()}
      </div>

      <div class="composer-toolbar-group">
        {@render actions?.()}

        {#if canUseVoice}
          <button
            type="button"
            class={buttonClass(
              inputMode === 'voice' ? 'secondary' : 'ghost',
              'icon-sm',
              'composer-icon-button rounded-full'
            )}
            disabled={disabled || sending}
            aria-label={inputMode === 'voice'
              ? getMessage('switchToKeyboard')
              : getMessage('switchToVoice')}
            title={inputMode === 'voice' ? getMessage('keyboardInput') : getMessage('voiceInput')}
            onclick={toggleInputMode}
          >
            {#if inputMode === 'voice'}
              <Keyboard class="size-4" />
            {:else}
              <Mic class="size-4" />
            {/if}
          </button>
        {/if}

        {#if inputMode === 'voice'}
          <button
            type="button"
            class={buttonClass(
              ttsEnabled ? 'secondary' : 'ghost',
              'icon-sm',
              'composer-icon-button rounded-full disabled:pointer-events-auto'
            )}
            disabled={disabled ||
              sending ||
              (recorder.stage === 'recording' && !recorder.continuous) ||
              !selectedVoiceTtsAvailable}
            aria-label={ttsEnabled ? getMessage('disablePlayback') : getMessage('enablePlayback')}
            title={selectedVoiceTtsAvailable
              ? `${voiceProviderLabel} ${ttsEnabled ? getMessage('playbackOn') : getMessage('playbackOff')}`
              : recorder.provider === 'anda'
                ? getMessage('voiceTtsSetupHint')
                : `${voiceProviderLabel} ${getMessage('playbackUnavailable')}`}
            onclick={() => {
              ttsEnabled = !ttsEnabled
              if (!ttsEnabled) onVoiceInterrupt?.()
            }}
          >
            {#if ttsEnabled}
              <Volume2 class="size-4" />
            {:else}
              <VolumeX class="size-4" />
            {/if}
          </button>
        {:else if connectAction}
          <button
            type="button"
            {disabled}
            class={buttonClass('default', 'sm', 'rounded-full')}
            onclick={connectAction.run}>{connectAction.label}</button
          >
        {:else}
          <Tooltip.Provider delayDuration={0}>
            {#if showStopButton}
              <Tooltip.Root>
                <Tooltip.Trigger>
                  {#snippet child({ props })}
                    <button
                      {...props}
                      type="button"
                      disabled={stopPending}
                      class={buttonClass(
                        showSubmitButton ? 'secondary' : 'default',
                        'icon-sm',
                        'composer-stop relative rounded-full'
                      )}
                      aria-label={stopTitle}
                      onclick={stopTask}
                    >
                      {#if stopPending}
                        <LoaderCircle class="size-4 animate-spin" />
                      {:else}
                        <Square class="size-3 fill-current" />
                      {/if}
                    </button>
                  {/snippet}
                </Tooltip.Trigger>
                <Tooltip.Portal>
                  <Tooltip.Content side="top" sideOffset={6} class={tooltipContentClass()}>
                    {stopTitle}
                    <Tooltip.Arrow>
                      {#snippet child({ props })}
                        <div class={tooltipArrowClass()} {...props}></div>
                      {/snippet}
                    </Tooltip.Arrow>
                  </Tooltip.Content>
                </Tooltip.Portal>
              </Tooltip.Root>
            {/if}
            {#if showLiveVoiceButton}
              <Tooltip.Root>
                <Tooltip.Trigger>
                  {#snippet child({ props })}
                    <button
                      {...props}
                      type="button"
                      class={buttonClass('default', 'icon-sm', 'composer-live-voice rounded-full')}
                      aria-label={getMessage('voiceStartContinuous')}
                      onclick={startContinuousVoiceMode}
                    >
                      <AudioLines class="size-4" />
                    </button>
                  {/snippet}
                </Tooltip.Trigger>
                <Tooltip.Portal>
                  <Tooltip.Content side="top" sideOffset={6} class={tooltipContentClass()}>
                    {getMessage('voiceStartContinuous')}
                    <Tooltip.Arrow>
                      {#snippet child({ props })}
                        <div class={tooltipArrowClass()} {...props}></div>
                      {/snippet}
                    </Tooltip.Arrow>
                  </Tooltip.Content>
                </Tooltip.Portal>
              </Tooltip.Root>
            {/if}
            {#if showSubmitButton}
              <Tooltip.Root>
                <Tooltip.Trigger>
                  {#snippet child({ props })}
                    <button
                      {...props}
                      bind:this={sendButton}
                      type="submit"
                      disabled={!canSend}
                      class={buttonClass(
                        'default',
                        'icon-sm',
                        'composer-send rounded-full disabled:opacity-30'
                      )}
                      aria-label={willQueue ? getMessage('queueMessage') : getMessage('send')}
                    >
                      {#if sending && !willQueue}
                        <LoaderCircle class="size-4 animate-spin" />
                      {:else if willQueue}
                        <CornerDownLeft class="size-4" />
                      {:else}
                        <ArrowUp class="size-4" />
                      {/if}
                    </button>
                  {/snippet}
                </Tooltip.Trigger>
                <Tooltip.Portal>
                  <Tooltip.Content side="top" sideOffset={6} class={tooltipContentClass()}>
                    {submitTitle}
                    <Tooltip.Arrow>
                      {#snippet child({ props })}
                        <div class={tooltipArrowClass()} {...props}></div>
                      {/snippet}
                    </Tooltip.Arrow>
                  </Tooltip.Content>
                </Tooltip.Portal>
              </Tooltip.Root>
            {/if}
          </Tooltip.Provider>
        {/if}
      </div>
    </div>
  </div>
</form>

{#snippet clearQuickPromptsActions()}
  <button
    type="button"
    class={buttonClass('outline', 'sm')}
    onclick={() => (clearQuickPromptsOpen = false)}
  >
    {getMessage('cancel')}
  </button>
  <button type="button" class={buttonClass('destructive', 'sm')} onclick={clearQuickPrompts}>
    {getMessage('clearQuickPrompts')}
  </button>
{/snippet}

<Modal
  alert
  bind:open={clearQuickPromptsOpen}
  title={getMessage('clearQuickPrompts')}
  contentClass="min-h-0 sm:max-w-sm"
  footer={clearQuickPromptsActions}
>
  <p class="text-sm leading-relaxed text-muted-foreground">
    {getMessage('clearQuickPromptsConfirm')}
  </p>
</Modal>

<style>
  /* One card: the text box on top, one toolbar row under it. */
  .composer-shell {
    --composer-accent: var(--chat-accent, #10b981);
    position: relative;
    isolation: isolate;
    display: flex;
    flex-direction: column;
    gap: 0.25rem;
    border: 1px solid var(--message-border, #e6e6e6);
    border-radius: 1.25rem;
    background: var(--message-bg, #ffffff);
    padding: 0.5rem 0.625rem;
    color: var(--message-text, #171717);
    box-shadow: 0 6px 24px rgba(0, 0, 0, 0.05);
    transition:
      border-color 220ms ease-out,
      box-shadow 320ms var(--anda-ease-out, ease-out);
  }

  .composer-shell:focus-within {
    border-color: color-mix(in srgb, var(--composer-accent) 42%, var(--message-border, #e6e6e6));
    box-shadow:
      0 0 0 4px color-mix(in srgb, var(--composer-accent) 11%, transparent),
      0 10px 32px rgba(0, 0, 0, 0.07);
  }

  /* While Anda works, a comet runs around the border with a soft glow. */
  .composer-shell::before,
  .composer-shell::after {
    position: absolute;
    inset: -1px;
    border-radius: inherit;
    content: '';
    pointer-events: none;
    opacity: 0;
    background:
      conic-gradient(
        from var(--anda-comet-angle),
        transparent 0deg 190deg,
        rgba(16, 185, 129, 0.15) 220deg,
        #10b981 290deg,
        #3b82f6 330deg,
        #f59e0b 352deg,
        transparent 360deg
      ),
      linear-gradient(
        90deg,
        rgba(16, 185, 129, 0.28),
        rgba(59, 130, 246, 0.28),
        rgba(245, 158, 11, 0.28)
      );
    mask:
      linear-gradient(#fff 0 0) content-box,
      linear-gradient(#fff 0 0);
    mask-composite: exclude;
    transition: opacity 360ms ease-in-out;
    z-index: 0;
  }

  .composer-shell::before {
    padding: 1.5px;
  }

  .composer-shell::after {
    padding: 3px;
    filter: blur(5px);
  }

  .composer-shell > :global(*) {
    position: relative;
    z-index: 1;
  }

  .composer-shell.composer-working {
    border-color: transparent;
  }

  .composer-shell.composer-working::before,
  .composer-shell.composer-working::after {
    opacity: 1;
    animation: composer-comet 3.4s linear infinite;
  }

  .composer-shell.composer-working::after {
    opacity: 0.75;
  }

  /* The pointer's light: a bright arc on the border nearest the pointer. */
  .composer-shell > .composer-spotlight {
    position: absolute;
    inset: -1px;
    z-index: 0;
    border-radius: inherit;
    padding: 1px;
    background: radial-gradient(
      150px circle at var(--spot-x, 50%) var(--spot-y, 50%),
      color-mix(in srgb, var(--composer-accent) 85%, transparent),
      transparent 70%
    );
    pointer-events: none;
    opacity: 0;
    mask:
      linear-gradient(#fff 0 0) content-box,
      linear-gradient(#fff 0 0);
    mask-composite: exclude;
    transition: opacity 280ms ease-out;
  }

  .composer-shell:hover > .composer-spotlight {
    opacity: 1;
  }

  .composer-shell.composer-working > .composer-spotlight {
    opacity: 0;
  }

  /* A sent draft lifts off toward the transcript, over anything above the box. */
  .composer-shell > .composer-flight {
    position: absolute;
    z-index: 3;
    overflow: hidden;
    color: var(--message-text, #171717);
    pointer-events: none;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
    animation: composer-flight 620ms cubic-bezier(0.3, 0.6, 0.2, 1) forwards;
  }

  .composer-shell > .composer-ring {
    position: absolute;
    z-index: 0;
    width: 2rem;
    height: 2rem;
    margin: -1rem 0 0 -1rem;
    border: 2px solid var(--composer-accent);
    border-radius: 999px;
    pointer-events: none;
    animation: composer-ring 720ms var(--anda-ease-out, ease-out) forwards;
  }

  /* Files held over the box: a marching outline and what dropping does. */
  .composer-shell.composer-dragging {
    border-color: transparent;
    background: color-mix(in srgb, var(--message-bg, #ffffff) 92%, var(--composer-accent));
  }

  .composer-shell > .composer-drop {
    position: absolute;
    inset: -1px;
    z-index: 4;
    display: grid;
    place-items: center;
    border-radius: inherit;
    background: color-mix(in srgb, var(--message-bg, #ffffff) 70%, transparent);
    backdrop-filter: blur(2px);
    pointer-events: none;
  }

  .composer-drop-outline {
    position: absolute;
    inset: 0;
    width: 100%;
    height: 100%;
    overflow: visible;
  }

  .composer-drop-outline rect {
    x: 1px;
    y: 1px;
    width: calc(100% - 2px);
    height: calc(100% - 2px);
    rx: 1.2rem;
    fill: none;
    stroke: var(--composer-accent);
    stroke-width: 1.5px;
    stroke-dasharray: 7 6;
    animation: composer-march 0.9s linear infinite;
  }

  .composer-drop-label {
    display: inline-flex;
    align-items: center;
    gap: 0.4rem;
    color: color-mix(in srgb, var(--composer-accent) 70%, var(--message-text, #171717));
    font-size: 0.8125rem;
    font-weight: 600;
    animation: composer-drop-bob 1.4s ease-in-out infinite;
  }

  /* Send springs in once there is something to send; stop wears a running ring. */
  .composer-toolbar :global(.composer-send:not(:disabled)) {
    animation: composer-send-ready 460ms var(--anda-spring, ease-out);
  }

  .composer-toolbar :global(.composer-send svg) {
    transition: translate 240ms var(--anda-spring, ease-out);
  }

  .composer-toolbar :global(.composer-send:hover:not(:disabled) svg) {
    translate: 0 -2px;
  }

  .composer-toolbar :global(.composer-stop)::before {
    position: absolute;
    inset: -3px;
    border-radius: 999px;
    background: conic-gradient(
      from 0deg,
      transparent 0 40%,
      color-mix(in srgb, var(--composer-accent) 90%, transparent)
    );
    content: '';
    mask: radial-gradient(farthest-side, transparent calc(100% - 2px), #000 calc(100% - 1.5px));
    animation: composer-spin 1.1s linear infinite;
  }

  .composer-toolbar :global(.composer-stop:hover svg) {
    scale: 1.15;
  }

  .composer-toolbar :global(.composer-stop svg) {
    transition: scale 200ms var(--anda-spring, ease-out);
  }

  .composer-toolbar {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 0.5rem;
  }

  .composer-toolbar-group {
    display: flex;
    min-width: 0;
    align-items: center;
    gap: 0.25rem;
  }

  /* The right-hand controls keep their size; the left group gives way. */
  .composer-toolbar-group:last-child {
    flex-shrink: 0;
  }

  .composer-memory-toggle {
    flex-shrink: 0;
  }

  .composer-memory-toggle[aria-checked='true'] :global(.composer-memory-icon) {
    color: color-mix(in srgb, var(--chat-accent, #10b981) 72%, var(--message-text, #171717));
  }

  .composer-memory-track {
    width: 1.25rem;
    height: 0.75rem;
    padding: 2px;
    border-radius: 999px;
    background: var(--message-muted-soft, #a0a0a0);
    transition: background-color 120ms ease-out;
  }

  .composer-memory-track::after {
    display: block;
    width: 0.5rem;
    height: 0.5rem;
    border-radius: 50%;
    background: #fff;
    content: '';
    transition: transform 160ms var(--anda-spring, ease-out);
  }

  .composer-memory-toggle[aria-checked='true'] .composer-memory-track {
    background: var(--chat-accent, #10b981);
  }

  .composer-memory-toggle[aria-checked='true'] .composer-memory-track::after {
    transform: translateX(0.5rem);
  }

  .prompt-input-wrap {
    position: relative;
    min-width: 0;
  }

  .composer-input-flow {
    display: block;
    min-width: 0;
  }

  .composer-input-flow.has-quotes {
    display: flex;
    flex-wrap: wrap;
    align-items: flex-start;
    gap: 0.2rem 0.25rem;
  }

  .composer-editor-stack {
    position: relative;
    min-width: 0;
  }

  .composer-input-flow.has-quotes > .composer-editor-stack {
    flex: 1 1 7.5rem;
    min-width: min(7.5rem, 100%);
  }

  .composer-highlight-backdrop {
    position: absolute;
    inset: 0;
    z-index: 0;
    box-sizing: border-box;
    overflow: hidden;
    pointer-events: none;
    user-select: none;
    white-space: pre-wrap;
    word-wrap: break-word;
    overflow-wrap: break-word;
    font-family: inherit;
    letter-spacing: inherit;
    tab-size: inherit;
    color: var(--message-text, #171717);
    scrollbar-width: none;
  }

  /* Keep exact glyph advance width so textarea caret and selection stay
     pixel-aligned; box-shadow supplies the visual pill halo. */
  .composer-prompt-mark {
    padding: 0;
    margin: 0;
    border-radius: 0.25rem;
    font: inherit;
    letter-spacing: inherit;
    background: var(--prompt-mark-bg);
    color: var(--prompt-mark-fg);
    box-shadow: 0 0 0 1.5px var(--prompt-mark-bg);
    -webkit-box-decoration-break: clone;
    box-decoration-break: clone;
  }

  .composer-prompt-mark-skill {
    --prompt-mark-bg: rgba(37, 99, 235, 0.12);
    --prompt-mark-fg: #1d5fa7;
  }

  .composer-prompt-mark-command {
    --prompt-mark-bg: rgba(16, 185, 129, 0.13);
    --prompt-mark-fg: #047857;
  }

  :global(.dark) .composer-prompt-mark-skill {
    --prompt-mark-bg: rgba(96, 165, 250, 0.2);
    --prompt-mark-fg: #93c5fd;
  }

  :global(.dark) .composer-prompt-mark-command {
    --prompt-mark-bg: rgba(52, 211, 153, 0.18);
    --prompt-mark-fg: #6ee7b7;
  }

  .composer-queue-hint {
    position: absolute;
    inset-block: 0;
    inset-inline-end: 0.375rem;
    display: inline-flex;
    align-items: center;
    gap: 0.25rem;
    color: var(--message-muted-soft, #a0a0a0);
    font-size: 0.72rem;
    line-height: 1;
    pointer-events: none;
    user-select: none;
  }

  .composer-queue-hint kbd {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    min-width: 1.25rem;
    height: 1.2rem;
    padding: 0 0.25rem;
    border: 1px solid color-mix(in srgb, var(--message-border, #e6e6e6) 85%, currentColor);
    border-radius: 0.25rem;
    background: color-mix(in srgb, var(--message-surface, #f7f7f7) 75%, transparent);
    color: var(--message-muted, #737373);
    font-family: inherit;
    font-size: 0.65rem;
    font-weight: 500;
  }

  .composer-queue-sep {
    opacity: 0.65;
  }

  @media (max-width: 480px) {
    .composer-queue-hint {
      display: none;
    }
  }

  @container (max-width: 480px) {
    .composer-queue-hint {
      display: none;
    }
  }

  .quick-prompts-row {
    display: flex;
    min-width: 0;
    align-items: flex-start;
    gap: 0.375rem;
  }

  .quick-prompts-scroll {
    display: flex;
    min-width: 0;
    flex: 1;
    flex-wrap: wrap;
    gap: 0.375rem;
    overflow: visible;
  }

  .quick-prompt-chip {
    display: inline-flex;
    max-width: min(15rem, 100%);
    flex: 0 0 auto;
    align-items: center;
    overflow: hidden;
    border: 1px solid var(--message-border, #e6e6e6);
    border-radius: 999px;
    background: color-mix(in srgb, var(--message-bg, #ffffff) 88%, var(--message-surface, #f7f7f7));
    color: var(--message-muted, #737373);
    box-shadow: inset 0 0 0 1px color-mix(in srgb, var(--message-bg, #ffffff) 70%, transparent);
    transition:
      transform 240ms var(--anda-spring, ease-out),
      border-color 160ms ease-out,
      box-shadow 240ms ease-out;
  }

  .quick-prompt-chip:hover {
    transform: translateY(-1px);
    border-color: color-mix(
      in srgb,
      var(--chat-accent, #10b981) 35%,
      var(--message-border, #e6e6e6)
    );
    box-shadow: 0 4px 12px rgba(0, 0, 0, 0.06);
  }

  .quick-prompt-chip:active {
    transform: scale(0.97);
  }

  .quick-prompt-main,
  .quick-prompt-remove {
    border: 0;
    background: transparent;
    color: inherit;
    outline: none;
    transition:
      background-color 120ms ease-out,
      color 120ms ease-out;
  }

  .quick-prompt-main {
    min-width: 0;
    max-width: 13rem;
    overflow: hidden;
    padding: 0.25rem 0.55rem 0.25rem 0.65rem;
    text-overflow: ellipsis;
    white-space: nowrap;
    font-size: 0.75rem;
    font-weight: 500;
    line-height: 1rem;
  }

  .quick-prompt-remove {
    display: inline-grid;
    width: 1.35rem;
    height: 1.35rem;
    flex: 0 0 auto;
    place-items: center;
  }

  .quick-prompt-main:hover,
  .quick-prompt-main:focus-visible,
  .quick-prompt-remove:hover,
  .quick-prompt-remove:focus-visible {
    background: var(--message-surface-hover, #eeeeee);
    color: var(--message-text, #171717);
  }

  .quick-prompt-main:disabled,
  .quick-prompt-remove:disabled {
    cursor: not-allowed;
    opacity: 0.55;
  }

  .quick-prompts-clear {
    flex: 0 0 auto;
  }

  :global(.composer-textarea) {
    position: relative;
    z-index: 1;
    color: var(--message-text, #171717);
    caret-color: var(--chat-accent, #10b981);
  }

  :global(.composer-textarea.composer-textarea-highlighted) {
    color: transparent;
    -webkit-text-fill-color: transparent;
    caret-color: var(--chat-accent, #10b981);
  }

  :global(.composer-textarea.composer-textarea-highlighted::selection) {
    background: color-mix(in srgb, #3b82f6 28%, transparent);
    color: transparent;
    -webkit-text-fill-color: transparent;
  }

  :global(.composer-textarea::placeholder) {
    color: var(--message-muted-soft, #a0a0a0);
  }

  :global(.composer-icon-button) {
    color: var(--message-muted, #737373);
  }

  :global(.composer-icon-button:hover) {
    background: var(--message-surface-hover, #eeeeee);
    color: var(--message-text, #171717);
  }

  @keyframes composer-comet {
    to {
      --anda-comet-angle: 360deg;
    }
  }

  @keyframes composer-flight {
    0% {
      opacity: 1;
      transform: none;
      filter: blur(0);
    }
    25% {
      opacity: 1;
    }
    100% {
      opacity: 0;
      transform: translateY(-64px) scale(0.92);
      filter: blur(6px);
    }
  }

  @keyframes composer-ring {
    from {
      opacity: 0.7;
      transform: scale(0.6);
    }
    to {
      opacity: 0;
      transform: scale(2.8);
    }
  }

  @keyframes composer-march {
    to {
      stroke-dashoffset: -13;
    }
  }

  @keyframes composer-drop-bob {
    50% {
      transform: translateY(-3px);
    }
  }

  @keyframes composer-send-ready {
    from {
      transform: scale(0.6);
    }
  }

  @keyframes composer-spin {
    to {
      transform: rotate(360deg);
    }
  }

  @media (prefers-reduced-motion: reduce) {
    .composer-shell.composer-working::before,
    .composer-shell.composer-working::after,
    .composer-drop-outline rect,
    .composer-drop-label,
    .composer-toolbar :global(.composer-send:not(:disabled)),
    .composer-toolbar :global(.composer-stop)::before {
      animation: none;
    }
  }
</style>
