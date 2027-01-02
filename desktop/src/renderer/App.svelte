<script lang="ts">
  import { focusDialog } from './dialog'
  import { onDestroy, tick, untrack } from 'svelte'
  import { MediaQuery } from 'svelte/reactivity'
  import { provideAndaClient } from '$lib/anda/client/context'
  import { applyAppearanceTheme } from '$lib/anda/theme'
  import AndaMark from '$lib/anda/AndaMark.svelte'
  import ChatComposer from '$lib/anda/ChatComposer.svelte'
  import ChatActivity from '$lib/anda/ChatActivity.svelte'
  import ChatTimeline from '$lib/anda/ChatTimeline.svelte'
  import ChatMessageItem from '$lib/anda/ChatMessageItem.svelte'
  import ChatSelectionToolbar from '$lib/anda/ChatSelectionToolbar.svelte'
  import ChatWorkingIndicator from '$lib/anda/ChatWorkingIndicator.svelte'
  import { createQuoteRequest, type ComposerQuoteRequest } from '$lib/anda/chat/quotes'
  import { parsePromptCommand } from '$lib/anda/client/commands'
  import type { Channel } from '$lib/anda/client/channel.svelte'
  import {
    canAutoDrainQueue,
    formatQueuedMessagePrompt,
    formatSteerQueuedMessage,
    type QueuedMessage
  } from '$lib/anda/composer/message-queue'
  import { MessageQueueStore } from '$lib/anda/composer/message-queue.svelte'
  import ActionDock from '$lib/anda/ActionDock.svelte'
  import ChatPlan from '$lib/anda/ChatPlan.svelte'
  import {
    transcriptAnchor,
    chatTranscript,
    liveActivity,
    type TranscriptRow
  } from '$lib/anda/chat/message-display'
  import { actionPending } from '$lib/anda/chat/action-view'
  import { firstLine, runningToolLabel } from '$lib/anda/chat/tool-view'
  import DropdownMenu from '$lib/anda/DropdownMenu.svelte'
  import Modal from '$lib/anda/Modal.svelte'
  import { delay } from '$lib/utils/async'
  import { getMessage } from '$lib/i18n'
  import { openChatGptUrl, usageUrl } from '$lib/anda/chatgpt/api'
  import MemoryWorkspace from '$lib/anda/memory/MemoryWorkspace.svelte'
  import SkillsWorkspace from '$lib/anda/dashboard/SkillsWorkspace.svelte'
  import McpWorkspace from '$lib/anda/dashboard/McpWorkspace.svelte'
  import BookmarksWorkspace from '$lib/anda/dashboard/BookmarksWorkspace.svelte'
  import {
    ArrowLeft,
    ArrowRight,
    ArrowUpRight,
    BrainCircuit,
    ChevronDown,
    Circle,
    Folder,
    Gauge,
    GitBranch,
    LoaderCircle,
    PanelLeft,
    Search,
    Sparkles,
    X
  } from '@lucide/svelte'
  import type { DesktopClient } from './client.svelte'
  import { defaultPreferences, type ChatEntry, type UpdateOperation } from '../shared/contract'
  import type { GitBranchInfo, GitSnapshot } from '../shared/workbench'
  import {
    PANEL_TABS,
    addPane,
    addTab,
    edgePane,
    hasPane,
    isPanelTab,
    isShown,
    panes,
    removePane,
    resizeSplit,
    splitAt,
    selectTab,
    splitPane,
    swapPanes,
    tabsOf,
    type FileRequest,
    type LayoutNode,
    type PaneId,
    type PanelContext,
    type PanelEdge,
    type PanelTab,
    type PanelWindowEvent
  } from '../shared/panels'
  import { shortcutLabel, type MenuAction } from '../shared/shortcuts'
  import type {
    ChatAttachment,
    ChatMessage,
    Conversation,
    PromptSkill,
    RpcOutput
  } from '$lib/anda/client/types'
  import { label, type Label } from './labels'
  import { chatWorkspace, folderName, groupChats, isUnread, type ChatState } from './chat-list'
  import {
    conversationMarkdown,
    editedFiles,
    fileTarget,
    workspaceRelative,
    type EditedFile,
    type FileTarget
  } from './transcript'
  import {
    cacheHitPercent,
    contextPercent,
    formatElapsed,
    formatTokens,
    matchesShortcut,
    modelLabel
  } from './presentation'
  import { tip } from './tooltip'
  import Automations from './Automations.svelte'
  import Sidebar, { type RuntimeActions } from './Sidebar.svelte'
  import WorkbenchPanel from './WorkbenchPanel.svelte'
  import PanelLauncher from './PanelLauncher.svelte'
  import SidePanelToggle from './SidePanelToggle.svelte'
  import { changeStats, type ChangeStats } from './panel-tabs'
  import {
    cornerPanes,
    endCornerPane,
    dropZone,
    edgeOf,
    fitWorkbench,
    gridOf,
    measure,
    minExtent,
    zoneBox,
    type Divider
  } from './panel-layout'
  import SettingsPage, { type ConfigSectionId, type SettingsCategory } from './SettingsPage.svelte'
  import EditedFiles from './EditedFiles.svelte'
  import TurnIndex from './TurnIndex.svelte'
  import WelcomeField from './WelcomeField.svelte'
  import UpdateDialog from './UpdateDialog.svelte'
  import ModelSetup from './ModelSetup.svelte'
  let { client }: { client: DesktopClient } = $props()
  provideAndaClient(untrack(() => client))
  const t = (key: Label, values?: Record<string, string>) => {
    let text = label(client.preferences.language, key)
    for (const [name, value] of Object.entries(values || {}))
      text = text.replaceAll(`{${name}}`, value)
    return text
  }
  const keys = (action: MenuAction) => shortcutLabel(action, client.platform)
  async function checkUpdate(): Promise<void> {
    client.updateDialogOpen = true
    try {
      await window.anda.checkUpdate()
    } catch (error) {
      client.updateStatus = {
        phase: 'error',
        operation: 'check',
        message: error instanceof Error ? error.message : String(error)
      }
    }
  }
  /** The status bar's update button: a download stays inline, a restart shows its progress. */
  async function continueUpdate(): Promise<void> {
    const offer = client.updateOffer
    const running = client.updateStatus?.phase === 'running'
    if (running || offer?.ready) client.updateDialogOpen = true
    if (running) return
    const operation: UpdateOperation = offer ? (offer.ready ? 'install' : 'download') : 'check'
    // Until the updater reports, the dialog shows this step rather than an earlier result.
    client.updateStatus = { phase: 'running', operation, message: '' }
    try {
      if ((await window.anda.continueUpdate())?.phase === 'error') client.updateDialogOpen = true
    } catch (error) {
      client.updateStatus = {
        phase: 'error',
        operation,
        message: error instanceof Error ? error.message : String(error)
      }
      client.updateDialogOpen = true
    }
  }
  let pageVisible = $state(!document.hidden)
  let collapsed = $state(false)
  // Panels tile the canvas with the chat (the saved `workbench` tree), and one
  // can fill it. A narrow window shows one at a time, over the chat. The side
  // panel's toggle puts them all away and brings them back; with none open it
  // shows the panels on offer (the launcher) where the first would go.
  let filledTab = $state<PanelTab | null>(null)
  let frontTab = $state<PanelTab | null>(null)
  let launcher = $state(false)
  let stats = $state<ChangeStats | null>(null)
  let searchOpen = $state(false)
  let query = $state('')
  let searchBusy = $state(false)
  let searched = $state(false)
  let searchError = $state('')
  let searchRequest = 0
  let searchResults = $state<Conversation[]>([])
  let showArchived = $state(false)
  let sidebarFilter = $state('')
  let renameSource = $state('')
  let renameTitle = $state('')
  let renameWhere = $state<'sidebar' | 'header'>('sidebar')
  let settingsCategory = $state<SettingsCategory>('general')
  let configSectionRequest = $state<ConfigSectionId | null>(null)
  let configDirty = $state(false)
  let reloadingModels = $state(false)
  let confirmStopOpen = $state(false)
  let dark = $state(document.documentElement.classList.contains('dark'))
  let welcomeMark = $state<HTMLElement | null>(null)
  let panelViews = $state<Partial<Record<PanelTab, WorkbenchPanel>>>({})
  let dock = $state<ActionDock | null>(null)
  let fileRequest = $state<FileRequest | null>(null)
  let changeFocus = $state<{ id: number; path: string } | null>(null)
  let requestId = 0
  let branchInfo = $state<GitBranchInfo>({ repository: false, branch: '' })
  // The sidebar's width is dragged from its edge and saved on release; until
  // someone resizes it the narrow-window defaults in style.css apply.
  const SIDEBAR_MIN = 200
  const SIDEBAR_MAX = 400
  let sidebar = $state<HTMLElement | null>(null)
  let shell = $state<HTMLElement | null>(null)
  let draggedWidth = $state<number | null>(null)
  const sidebarWidth = $derived(draggedWidth ?? client.preferences.sidebarWidth)
  // The page turns right to left only once the client has loaded the language.
  const rtl = $derived(client.preferences.language === 'ar')
  // A dragged divider reshapes a copy of the canvas until it is let go.
  let resizedWorkbench = $state<LayoutNode | null>(null)
  let resizingAxis = $state<'row' | 'column' | null>(null)
  // The canvas's size on screen, so panes are shown no smaller than their minimum.
  let canvas = $state({ width: 0, height: 0 })
  const fitted = (tree: LayoutNode) => fitWorkbench(tree, canvas.width, canvas.height)
  const workbench = $derived(resizedWorkbench ?? fitted(client.preferences.workbench))
  const detached = $derived(client.preferences.detachedPanels)
  // Below this width panels open one at a time, as a drawer over the chat.
  const narrow = new MediaQuery('max-width: 900px')
  // Stable order: moving a panel on the canvas must not move its element.
  // Put away, they stay mounted (terminals, pages) behind the chat.
  const shownPanels = $derived(
    client.view === 'chat' ? PANEL_TABS.filter((tab) => hasPane(workbench, tab)) : []
  )
  const panelsVisible = $derived(shownPanels.length > 0 && !client.preferences.panelsHidden)
  const launcherShown = $derived(client.view === 'chat' && launcher && !shownPanels.length)
  const sidePanelOpen = $derived(panelsVisible || launcherShown)
  const filled = $derived(
    filledTab && panelsVisible && shownPanels.includes(filledTab) ? filledTab : null
  )
  const drawerTab = $derived.by(() => {
    if (!narrow.current || filled || !panelsVisible) return null
    if (frontTab && shownPanels.includes(frontTab)) return frontTab
    return panes(workbench).filter(isPanelTab).at(-1)!
  })
  const geometry = $derived(
    measure(
      filled
        ? { pane: filled }
        : launcherShown && !narrow.current
          ? edgePane({ pane: 'chat' }, 'launcher', 'end', 0.42)
          : narrow.current || !panelsVisible
            ? { pane: 'chat' }
            : workbench
    )
  )
  // The side panel's toggle stays in the canvas's top corner at the end.
  const toggleHost = $derived(endCornerPane(geometry.panes))
  const sidePanel = $derived({ open: sidePanelOpen, onToggle: toggleSidePanel })
  const grid = $derived(gridOf(geometry))
  const corners = $derived(
    cornerPanes(geometry.panes, collapsed ? null : rtl ? 'right' : 'left', rtl)
  )
  const CHAT_AREA = '1 / 2 / 2 / 3'
  let scrollArea = $state<HTMLElement | null>(null)
  let quoteRequest = $state<(ComposerQuoteRequest & { source: string }) | null>(null)
  let promptSkills = $state<PromptSkill[]>([])
  let skillsRevision = $state(0)
  let requestedSkill = $state<string | null>(null)
  const messageQueue = new MessageQueueStore()
  let activePrompt = $state('')
  let now = $state(Date.now())
  const workingSince = new Map<string, number>()
  const channel = $derived(client.activeChannel)
  const groups = $derived(channel?.messageGroups || [])
  const messages = $derived([
    ...groups.flatMap((group) => group.messages),
    ...(channel?.sideMessages || [])
  ])
  const resources = $derived(messages.flatMap((message) => message.attachments || []))
  // Each agent turn reads as one flow: tool results fold into their calls.
  const transcriptGroups = $derived(
    groups.map((group) => ({ ...group, ...chatTranscript(group.messages) }))
  )
  const sideTranscript = $derived(chatTranscript(channel?.sideMessages || []))
  const submitting = $derived(client.sending || Boolean(channel?.sending))
  const working = $derived(
    ['working', 'submitted', 'sending'].includes(channel?.status || '') || client.sending
  )
  const isEmpty = $derived(!messages.length && !channel?.syncing)
  const activeEntry = $derived(
    client.preferences.chats.find((c) => c.source === client.activeSource)
  )
  const currentPending = $derived(
    client.pending.filter((p) => p.source === client.activeSource && p.state === 'unknown')
  )
  const composerDisabled = $derived(
    (!client.authorized && !client.needsModelSetup) ||
      client.readOnly ||
      currentPending.length > 0
  )
  $effect(() => {
    void client.activeSource
    quoteRequest = null
  })
  $effect(() => {
    if (!client.authorized) {
      promptSkills = []
      return
    }
    const refresh = (force = false) => {
      void client.skills
        .ensurePromptsLoaded(force)
        .then((skills) => {
          promptSkills = skills
        })
        .catch(() => {})
    }
    const onChanged = () => {
      skillsRevision += 1
      refresh(true)
    }
    const onUpdated = () => {
      promptSkills = client.skills.cachedPrompts
    }
    client.skills.addEventListener('skills-changed', onChanged)
    client.skills.addEventListener('prompts-updated', onUpdated)
    refresh()
    return () => {
      client.skills.removeEventListener('skills-changed', onChanged)
      client.skills.removeEventListener('prompts-updated', onUpdated)
    }
  })
  function openSkill(skill: PromptSkill) {
    requestedSkill = skill.id || skill.name
    client.view = 'skills'
  }
  function channelHasPendingActions(ch: Channel | undefined): boolean {
    return Boolean(
      ch?.messageGroups.some((group) =>
        group.messages.some((message) => message.actions?.some(actionPending))
      )
    )
  }
  $effect(() => {
    if (!client.authorized) return
    for (const source of messageQueue.sources()) {
      const items = messageQueue.items(source)
      if (!items.length) continue
      const ch = client.channels.get(source)
      const status = ch?.status || ''
      const chSending = Boolean(ch?.sending) || (source === client.activeSource && client.sending)
      // While a new prompt is in flight the channel still reports the previous
      // turn's final status; pausing then would undo the resume it just did.
      if (!chSending && (status === 'failed' || status === 'cancelled')) {
        untrack(() => messageQueue.pause(source))
        continue
      }
      if (source.includes(':reply_target:')) continue
      if (client.pending.some((p) => p.source === source && p.state === 'unknown')) continue
      const chWorking = ['working', 'submitted', 'sending'].includes(status) || chSending
      if (
        canAutoDrainQueue({
          status,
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
            client.sendPromptToSource(source, formatQueuedMessagePrompt(item), item.attachments)
          )
        })
      }
    }
  })
  function queueQuote(text: string, mode: 'quote' | 'side' = 'quote') {
    if (composerDisabled) return
    quoteRequest = { ...createQuoteRequest(text, mode), source: client.activeSource }
  }
  // Sidebar lists: a title filter searches every chat; otherwise pinned chats
  // sit apart and the rest follow the chosen grouping.
  const filterText = $derived(sidebarFilter.trim().toLowerCase())
  const listedChats = $derived(
    [...client.preferences.chats]
      .filter((c) =>
        filterText
          ? c.title.toLowerCase().includes(filterText)
          : Boolean(c.archived) === showArchived ||
            (!showArchived &&
              ['working', 'submitted'].includes(client.channels.get(c.source)?.status || ''))
      )
      .sort((a, b) => b.updatedAt - a.updatedAt)
  )
  const pinnedChats = $derived(
    filterText || showArchived ? [] : listedChats.filter((c) => c.pinned)
  )
  const chatSections = $derived(
    groupChats(
      pinnedChats.length ? listedChats.filter((c) => !c.pinned) : listedChats,
      filterText ? 'none' : client.preferences.sidebarGroup
    )
  )
  const navigableChats = $derived([...pinnedChats, ...chatSections.flatMap((s) => s.chats)])
  const searchChats = $derived(
    client.preferences.chats.filter((c) => c.title.toLowerCase().includes(query.toLowerCase()))
  )
  const pendingActions = $derived(
    messages.flatMap((message) => (message.actions || []).filter(actionPending))
  )
  const prompts = $derived(
    transcriptGroups.flatMap((group) =>
      group.messages
        .filter((message) => message.role === 'user' && message.text.trim())
        .map((message) => ({ id: message.id, text: firstLine(message.text) }))
    )
  )
  // The files each finished turn edited, keyed by the turn's last message. A
  // conversation can hold several prompts, so a turn runs to the next prompt.
  // Historical groups keep a stable `messages` array reference across deltas,
  // so caching per group turns delta updates from O(all history) into O(active group).
  const groupTurnFilesCache = new WeakMap<
    ChatMessage[],
    { active: boolean; map: Map<string, EditedFile[]> }
  >()
  function turnFilesForGroup(messages: ChatMessage[], active: boolean): Map<string, EditedFile[]> {
    const cached = groupTurnFilesCache.get(messages)
    if (cached && cached.active === active) return cached.map
    const map = new Map<string, EditedFile[]>()
    let turn: ChatMessage[] = []
    const finish = () => {
      const edited = turn.length ? editedFiles(turn) : []
      if (edited.length) map.set(turn.at(-1)!.id, edited)
    }
    for (const message of messages) {
      if ((message.role === 'user' || message.role === 'external_user') && turn.length) {
        finish()
        turn = []
      }
      turn.push(message)
    }
    if (!active) finish()
    groupTurnFilesCache.set(messages, { active, map })
    return map
  }
  const turnFiles = $derived.by(() => {
    const files = new Map<string, EditedFile[]>()
    for (const group of transcriptGroups) {
      const active = group.status === 'working' || group.status === 'submitted'
      for (const [id, edited] of turnFilesForGroup(group.messages, active)) files.set(id, edited)
    }
    return files
  })
  const sessionFiles = $derived([
    ...new Set(
      [...turnFiles.values()].flat().map((file) => workspaceRelative(file.path, client.workspace))
    )
  ])
  // The newest group can be an empty placeholder; the running turn is the last one with messages.
  const currentStep = $derived(
    working
      ? runningToolLabel(transcriptGroups.findLast((group) => group.messages.length)?.messages || [])
      : ''
  )
  // The transcript reads finished messages, then the plan, then the work in
  // progress, which the working line holds until a reply follows it.
  const liveRow = $derived(liveActivity(transcriptGroups, working))
  const plan = $derived(channel?.plan || [])
  const elapsed = $derived.by(() => {
    const started = working ? workingSince.get(client.activeSource) : undefined
    return started ? formatElapsed(now - started) : ''
  })
  const usage = $derived(channel?.usage)
  const contextUsage = $derived(channel?.contextUsage)
  const recentFolders = $derived(
    [
      ...new Set(
        [
          ...[...client.preferences.chats]
            .sort((a, b) => b.updatedAt - a.updatedAt)
            .map(chatWorkspace),
          ...client.preferences.projects.map((p) => p.path)
        ].filter(Boolean)
      )
    ].slice(0, 6)
  )
  const CHOOSE_FOLDER = '\u0000choose'
  const NO_FOLDER = '\u0000none'
  const folderItems = $derived([
    ...recentFolders.map((path) => ({ value: path, label: folderName(path), description: path })),
    { value: CHOOSE_FOLDER, label: t('chooseFolder'), separator: recentFolders.length > 0 },
    ...(client.isNewChat && client.workspace ? [{ value: NO_FOLDER, label: t('noFolder') }] : [])
  ])
  const RELOAD_MODELS = '\u0000reload'
  const MANAGE_USAGE = '\u0000usage'
  const modelItems = $derived([
    ...client.modelState.modelNames.map((name) => ({
      value: name,
      label: modelLabel(name),
      description: modelLabel(name) === name ? undefined : name
    })),
    ...(client.authorized
      ? [
          {
            value: RELOAD_MODELS,
            label: t('reloadModels'),
            separator: client.modelState.modelNames.length > 0
          }
        ]
      : []),
    ...(client.modelState.activeModel?.startsWith('chatgpt:')
      ? [{ value: MANAGE_USAGE, label: getMessage('chatgptManageUsage') }]
      : [])
  ])
  type TitleAction = 'rename' | 'pin' | 'archive' | 'markdown' | 'reveal'
  const titleItems = $derived<{ value: TitleAction; label: string; separator?: boolean }[]>(
    activeEntry
      ? [
          { value: 'rename', label: t('rename') },
          { value: 'pin', label: activeEntry.pinned ? t('unpin') : t('pin') },
          { value: 'archive', label: activeEntry.archived ? t('restore') : t('archive') },
          { value: 'markdown', label: t('copyMarkdown'), separator: true },
          ...(client.workspace ? [{ value: 'reveal' as const, label: t('revealWorkspace') }] : [])
        ]
      : []
  )

  $effect(() => applyAppearanceTheme(client.preferences.theme))
  $effect(() => {
    const observer = new MutationObserver(
      () => (dark = document.documentElement.classList.contains('dark'))
    )
    observer.observe(document.documentElement, { attributes: true, attributeFilter: ['class'] })
    return () => observer.disconnect()
  })
  $effect(() => {
    if (
      client.ready &&
      client.needsModelSetup &&
      !client.modelSetupAcknowledged &&
      !client.updateDialogOpen
    )
      client.modelSetupOpen = true
  })
  $effect(() => {
    const ids = groups.map((g) => g._id).filter((id) => id > 0)
    if (client.authorized && ids.length)
      void client.bookmarks.loadConversations(ids).catch(() => {})
  })
  $effect(() => {
    const target = client.jumpMessage
    if (target)
      void tick().then(() => {
        document
          .getElementById(transcriptAnchor(transcriptGroups, target))
          ?.scrollIntoView({ block: 'center' })
      })
  })
  // A chat on screen is read.
  $effect(() => {
    const entry = activeEntry
    if (entry && client.view === 'chat' && pageVisible && isUnread(entry))
      untrack(() => client.markRead(entry.source))
  })
  // The header's branch chip; refreshed when the folder changes or the window returns.
  $effect(() => {
    const workspace = client.workspace
    const _visible = pageVisible
    branchInfo = { repository: false, branch: '' }
    stats = null
    if (!workspace) return
    let current = true
    void window.anda
      .git<GitBranchInfo>({ action: 'branch', workspace })
      .then((info) => {
        if (current) branchInfo = info
      })
      .catch(() => {})
    return () => {
      current = false
    }
  })
  // Elapsed time of the running turn.
  $effect(() => {
    const source = client.activeSource
    if (!working) {
      workingSince.delete(source)
      return
    }
    if (!workingSince.has(source)) workingSince.set(source, Date.now())
    now = Date.now()
    const timer = setInterval(() => (now = Date.now()), 1000)
    return () => clearInterval(timer)
  })

  // Back and forward walk the chats and pages visited in this window.
  let visits = $state<{ view: string; source: string }[]>([])
  let visitIndex = $state(-1)
  let traveling = false
  $effect(() => {
    const view = client.view
    const visit = { view, source: view === 'chat' ? client.activeSource : '' }
    untrack(() => {
      if (traveling) {
        traveling = false
        return
      }
      const current = visits[visitIndex]
      if (current?.view === visit.view && current.source === visit.source) return
      visits = [...visits.slice(0, visitIndex + 1), visit].slice(-50)
      visitIndex = visits.length - 1
    })
  })
  function travel(step: number) {
    const target = visits[visitIndex + step]
    if (!target) return
    traveling = true
    visitIndex += step
    if (target.view === 'chat') void client.switchChannel(target.source)
    else client.view = target.view
  }
  function stepChat(step: number) {
    const list = navigableChats
    if (!list.length) return
    const index = list.findIndex((c) => c.source === client.activeSource)
    const next =
      list[
        index < 0 ? (step > 0 ? 0 : list.length - 1) : (index + step + list.length) % list.length
      ]
    if (next) void client.switchChannel(next.source)
  }
  function saveWorkbench(next: LayoutNode) {
    void preference({ workbench: next })
  }
  /**
   * Shows a panel where it lives: on the canvas, its pane's tab brought
   * forward and the side panel out, or in its own window (brought forward when
   * `focus`). A panel not yet open goes where panels open, or `beside` one.
   */
  function showPanel(tab: PanelTab, focus = true, beside?: PanelTab) {
    if (detached.includes(tab)) return openPanelWindow(tab, focus)
    const tree = client.preferences.workbench
    // A filled pane stays filled while it shows another of its tabs.
    const keepFill =
      filled !== null && (beside === filled || (!beside && tabsOf(tree, filled).includes(tab)))
    frontTab = tab
    launcher = false
    filledTab = keepFill ? tab : null
    const next = hasPane(tree, tab)
      ? selectTab(tree, tab)
      : beside
        ? addTab(tree, tab, beside)
        : addPane(tree, tab)
    const patch: { workbench?: LayoutNode; panelsHidden?: boolean } = {}
    if (next !== tree) patch.workbench = next
    if (client.preferences.panelsHidden) patch.panelsHidden = false
    if (patch.workbench || patch.panelsHidden !== undefined) void preference(patch)
  }
  /**
   * The side panel's toggle: puts the open panels away, brings them back, or
   * with none open shows the panels on offer.
   */
  function toggleSidePanel() {
    if (client.view !== 'chat') {
      client.view = 'chat'
      if (sidePanelOpen) return
    }
    if (launcherShown) launcher = false
    else if (panelsVisible) {
      filledTab = null
      void preference({ panelsHidden: true })
    } else if (shownPanels.length) void preference({ panelsHidden: false })
    else {
      launcher = true
      void loadChangeStats()
    }
  }
  /** The repository's line counts beside Changes, counted when the side panel offers it. */
  async function loadChangeStats() {
    const workspace = client.workspace
    if (!workspace || !branchInfo.repository) return
    try {
      const snapshot = await window.anda.git<GitSnapshot>({ action: 'status', workspace })
      if (workspace === client.workspace) stats = changeStats(snapshot)
    } catch {
      if (workspace === client.workspace) stats = null
    }
  }
  function openPanelWindow(tab: PanelTab, focus: boolean, at?: { x: number; y: number }) {
    syncPanelContext()
    void window.anda
      .panel({ action: 'open', tab, focus, ...(at ? { at } : {}) })
      .catch((error) => client.fail(error))
  }
  function closePanel(tab: PanelTab) {
    const tree = client.preferences.workbench
    const next = removePane(tree, tab)
    saveWorkbench(next)
    // A filled pane keeps the canvas with the tab that takes this one's place.
    if (filledTab === tab) {
      const rest = tabsOf(tree, tab).filter((other) => other !== tab)
      filledTab = rest.find((other) => isShown(next, other)) ?? null
    }
  }
  /**
   * A panel's menu command. A panel in its own window comes forward, and one
   * put away, behind another tab, the filled pane or the narrow window's
   * drawer comes to the front before a second press closes it.
   */
  function togglePanel(tab: PanelTab) {
    const tree = client.preferences.workbench
    const front = filled ?? drawerTab ?? tab
    if (client.view !== 'chat') client.view = 'chat'
    else if (
      !detached.includes(tab) &&
      panelsVisible &&
      hasPane(tree, tab) &&
      isShown(tree, tab) &&
      front === tab
    )
      return closePanel(tab)
    showPanel(tab)
  }
  // A click on a tab just dragged elsewhere must not select it again.
  let dragged = false
  function selectPanel(tab: PanelTab) {
    if (!dragged) showPanel(tab)
  }
  function movePanel(tab: PanelTab, edge: PanelEdge) {
    saveWorkbench(edgePane(client.preferences.workbench, tab, edge))
    filledTab = null
    frontTab = tab
  }
  /**
   * Lands a dragged panel beside `target`, as one of its tabs, or, on the
   * chat, in its place.
   */
  function placePanel(tab: PanelTab, target: PaneId, zone: PanelEdge | 'center') {
    const base = client.preferences.workbench
    saveWorkbench(
      zone !== 'center'
        ? splitPane(base, target, tab, zone)
        : target === 'chat'
          ? swapPanes(base, tab, target)
          : addTab(base, tab, target)
    )
    frontTab = tab
  }
  function detachPanel(tab: PanelTab, at?: { x: number; y: number }) {
    void preference({
      workbench: removePane(client.preferences.workbench, tab),
      detachedPanels: [...new Set([...detached, tab])]
    })
    if (filledTab === tab) filledTab = null
    openPanelWindow(tab, true, at)
  }
  /** A panel's own window came back: into the canvas along `edge`, or where panels open. */
  function attachPanel(tab: PanelTab, edge: PanelEdge | 'canvas') {
    const base = client.preferences.workbench
    void preference({
      workbench: edge === 'canvas' ? addPane(base, tab) : edgePane(base, tab, edge),
      detachedPanels: detached.filter((shown) => shown !== tab)
    })
    filledTab = null
    frontTab = tab
  }
  // Panels in their own windows follow the chat open here.
  let sentContext = ''
  function syncPanelContext() {
    const context: PanelContext<ChatAttachment> = {
      source: client.activeSource,
      workspace: client.workspace,
      branch: branchInfo.branch,
      // A saved resource loads by id; its inline bytes stay here.
      resources: resources.map((attachment) =>
        attachment.resource._id && attachment.resource.blob
          ? { ...attachment, resource: { ...attachment.resource, blob: undefined } }
          : attachment
      ),
      sessionFiles,
      fileRequest,
      changeFocus
    }
    const json = JSON.stringify(context)
    if (json === sentContext) return
    sentContext = json
    void window.anda.panel({ action: 'context', context: JSON.parse(json) }).catch(() => {
      sentContext = ''
    })
  }
  $effect(() => {
    if (client.panelWindows.length) syncPanelContext()
  })
  /** ⌘F: the panel holding focus, else a terminal or browser on screen. */
  function findInPanel() {
    const focused = document.activeElement?.closest<HTMLElement>('[data-pane]')?.dataset.pane
    // Not the panels hidden behind a filled one or the narrow window's drawer.
    const visible = shownPanels.filter((shown) => geometry.panes.has(shown) || shown === drawerTab)
    const tab =
      visible.find((shown) => shown === focused) ??
      visible.find((shown) => shown === 'terminal' || shown === 'browser')
    if (tab) panelViews[tab]?.find()
  }
  function menuCommand(action: string) {
    if (action === 'search') openSearch(sidebarFilter)
    else if (action === 'toggle-sidebar') collapsed = !collapsed
    else if (action === 'toggle-panels') toggleSidePanel()
    else if (action === 'back') travel(-1)
    else if (action === 'forward') travel(1)
    else if (action === 'previous-chat') stepChat(-1)
    else if (action === 'next-chat') stepChat(1)
    else if (action === 'find') findInPanel()
    else if (action.startsWith('panel:')) togglePanel(action.slice(6) as PanelTab)
  }
  const stopMenu = window.anda.onEvent((event) => {
    if (event.type === 'menu') menuCommand(String(event.value))
    // The agent opened a page in this chat's browser: show it.
    else if (
      event.type === 'browser-reveal' &&
      client.view === 'chat' &&
      event.value === client.activeSource
    ) {
      // On the canvas it comes to the front, out from behind a filled panel or
      // the drawer; a window of its own that is already open is left alone.
      if (!detached.includes('browser') || !client.panelWindows.includes('browser'))
        showPanel('browser', false)
    }
    // A panel's own window asked to go back into the canvas.
    else if (event.type === 'panel-window') {
      const { tab, dock } = event.value as PanelWindowEvent
      if (dock) {
        client.view = 'chat'
        attachPanel(tab, dock)
      }
    }
  })
  onDestroy(() => {
    stopMenu()
    client.dispose()
  })

  function keydown(event: KeyboardEvent) {
    if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === 'k') {
      event.preventDefault()
      if (searchOpen) searchOpen = false
      else openSearch(sidebarFilter)
    }
    if (pendingActions.length && client.view === 'chat') {
      if (matchesShortcut(event, 'approve', client.platform)) {
        event.preventDefault()
        void dock?.respond(true)
      } else if (matchesShortcut(event, 'deny', client.platform)) {
        event.preventDefault()
        void dock?.respond(false)
      }
    }
    if (event.key === 'Escape') {
      searchOpen = false
      renameSource = ''
    }
  }
  function openSearch(text: string) {
    query = text.trim()
    resetHistorySearch()
    searchOpen = true
    if (query) void searchHistory()
  }
  async function addProject() {
    try {
      const path = await window.anda.chooseWorkspace()
      if (!path) return
      if (!client.preferences.projects.some((p) => p.path === path))
        await client.savePreferences({
          projects: [
            ...client.preferences.projects,
            { id: crypto.randomUUID(), path, name: folderName(path) }
          ]
        })
      client.setNewChatWorkspace(path)
    } catch (error) {
      client.fail(error)
    }
  }
  function chooseFolder(value: string) {
    if (value === CHOOSE_FOLDER) void addProject()
    else client.setNewChatWorkspace(value === NO_FOLDER ? undefined : value)
  }
  async function send(payload: { text: string; attachments: ChatAttachment[] }) {
    const command = parsePromptCommand(payload.text)
    if (command?.kind === 'stop' || command?.kind === 'cancel' || command?.kind === 'new') {
      messageQueue.pause(client.activeSource)
    } else if (command?.kind !== 'side') {
      messageQueue.resume(client.activeSource)
    }
    try {
      await client.sendPrompt(payload.text, payload.attachments)
    } catch (error) {
      client.fail(error)
      throw error
    }
  }
  async function stopActiveTask() {
    messageQueue.pause(client.activeSource)
    await client.stopActiveTask()
  }
  async function steerOrSendQueued(source: string, item: QueuedMessage) {
    const ch = client.channels.get(source)
    const chWorking =
      ['working', 'submitted', 'sending'].includes(ch?.status || '') ||
      Boolean(ch?.sending) ||
      (source === client.activeSource && client.sending)
    const prompt = chWorking ? formatSteerQueuedMessage(item) : formatQueuedMessagePrompt(item)
    if (!prompt && item.attachments.length === 0) return
    const removed = messageQueue.remove(source, item.id)
    if (!removed) return
    messageQueue.resume(source)
    try {
      await client.sendPromptToSource(source, prompt, removed.attachments)
    } catch (error) {
      messageQueue.prepend(source, removed)
      messageQueue.pause(source)
      client.fail(error)
    }
  }
  function openAgentConfig(section?: ConfigSectionId) {
    configSectionRequest = section ?? null
    client.view = 'settings'
    settingsCategory = 'config'
  }
  $effect(() => {
    if (client.voiceConfigRequested > 0) openAgentConfig('transcription')
  })
  function resetHistorySearch() {
    searchRequest++
    searchResults = []
    searchError = ''
    searched = false
    searchBusy = false
  }

  async function searchHistory() {
    if (searchBusy || !query.trim() || !client.authorized) return
    const request = ++searchRequest
    searchBusy = true
    searchError = ''
    try {
      const { output } = await client.toolCall<RpcOutput<Conversation[]>>('conversations_api', {
        type: 'SearchConversations',
        query: query.trim(),
        limit: 30
      })
      if (request === searchRequest) {
        searchResults = output.result || []
        searched = true
      }
    } catch (error) {
      if (request === searchRequest)
        searchError = error instanceof Error ? error.message : String(error)
    } finally {
      if (request === searchRequest) searchBusy = false
    }
  }
  async function openHistory(conversation: Conversation) {
    const source =
      typeof conversation.extra?.source === 'string'
        ? conversation.extra.source
        : `desktop:history:${conversation._id}`
    await client.switchChannel(source)
    await client.activeChannel?.loadConversationForJump(conversation._id)
    searchOpen = false
  }
  async function acknowledge(id: string) {
    await window.anda.acknowledgeSubmission(id)
    client.pending = client.pending.filter((p) => p.id !== id)
  }
  async function reconnect() {
    try {
      client.connection = await window.anda.connect()
      if (client.authorized) await client.refresh()
    } catch (error) {
      client.fail(error)
    }
  }
  const runtime: RuntimeActions = {
    reconnect,
    restart: async () => {
      try {
        client.connection = await window.anda.control('restart')
        if (client.authorized) await client.refresh()
      } catch (error) {
        client.fail(error)
      }
    },
    stop: () => (confirmStopOpen = true),
    checkUpdate,
    continueUpdate,
    showLogs: () => void window.anda.showLogs(),
    copyToken: async () => {
      try {
        await window.anda.copyExtensionToken()
      } catch (error) {
        client.fail(error)
      }
    }
  }
  async function stopDaemon() {
    confirmStopOpen = false
    try {
      client.connection = await window.anda.control('stop')
    } catch (error) {
      client.fail(error)
    }
  }
  async function reloadModels() {
    if (reloadingModels) return
    reloadingModels = true
    try {
      // The spin stays long enough to register, even when the reload is instant.
      await Promise.all([client.refreshModelState(true), delay(800)])
    } catch (error) {
      client.fail(error)
    } finally {
      reloadingModels = false
    }
  }
  function chooseModel(value: string) {
    if (value === RELOAD_MODELS) void reloadModels()
    else if (value === MANAGE_USAGE) void openChatGptUrl(usageUrl)
    else void client.setActiveModel(value).catch((error) => client.fail(error))
  }
  function startRename(chat: ChatEntry, where: 'sidebar' | 'header') {
    renameWhere = collapsed ? 'header' : where
    renameTitle = chat.title
    renameSource = chat.source
  }
  async function commitRename() {
    const source = renameSource
    if (!source) return
    renameSource = ''
    try {
      await client.updateChat(source, { title: renameTitle.trim() || 'Untitled' })
    } catch (error) {
      client.fail(error)
    }
  }
  async function titleAction(action: TitleAction) {
    const entry = activeEntry
    if (!entry) return
    if (action === 'rename') startRename(entry, 'header')
    else if (action === 'pin') void client.updateChat(entry.source, { pinned: !entry.pinned })
    else if (action === 'archive')
      void client.updateChat(entry.source, { archived: !entry.archived })
    else if (action === 'reveal' && client.workspace)
      void window.anda
        .workspaceFile({ action: 'reveal', workspace: client.workspace })
        .catch((error) => client.fail(error))
    else if (action === 'markdown') {
      try {
        await navigator.clipboard.writeText(
          conversationMarkdown(
            entry.title,
            transcriptGroups.flatMap((group) => group.messages),
            { user: t('you'), assistant: 'Anda' }
          )
        )
        client.systemMessage = { kind: 'info', text: t('copiedMarkdown') }
      } catch (error) {
        client.fail(error)
      }
    }
  }
  function chatState(chat: ChatEntry): ChatState {
    const chatChannel = client.channels.get(chat.source)
    const status = chatChannel?.status || ''
    // The same questions the dock offers; the newest group can be an empty placeholder.
    if (
      chatChannel?.messageGroups.some((group) =>
        group.messages.some((message) => message.actions?.some(actionPending))
      )
    )
      return 'approval'
    if (['working', 'submitted', 'sending'].includes(status)) return 'running'
    if (isUnread(chat)) return status === 'failed' ? 'failed' : 'unread'
    return 'idle'
  }
  function jumpTo(id: string) {
    document
      .querySelector(`[data-message-id="${CSS.escape(id)}"]`)
      ?.scrollIntoView({ block: 'start', behavior: 'smooth' })
  }
  async function loadHistory() {
    if (!channel || channel.loadingPrevious || !scrollArea) return
    const scroller = scrollArea
    const source = client.activeSource
    const bottomOffset = scroller.scrollHeight - scroller.scrollTop
    try {
      if (await channel.loadPreviousConversations()) {
        await tick()
        if (source === client.activeSource)
          scroller.scrollTop = scroller.scrollHeight - bottomOffset
      }
    } catch (error) {
      client.fail(error)
    }
  }
  let promptFrame = 0
  function updateActivePrompt() {
    cancelAnimationFrame(promptFrame)
    promptFrame = requestAnimationFrame(() => {
      if (!scrollArea || prompts.length < 3) return
      const top = scrollArea.getBoundingClientRect().top + 90
      let current = prompts[0]!.id
      for (const prompt of prompts) {
        const element = scrollArea.querySelector(`[data-message-id="${CSS.escape(prompt.id)}"]`)
        if (!element) continue
        if (element.getBoundingClientRect().top > top) break
        current = prompt.id
      }
      activePrompt = current
    })
  }
  function openFile(target: FileTarget) {
    fileRequest = { id: ++requestId, ...target }
    showPanel('resources')
  }
  function openEditedFile(path: string) {
    if (!branchInfo.repository) return openFile({ path })
    changeFocus = { id: ++requestId, path }
    showPanel('changes')
  }
  /** Workspace paths in answers open a preview; web links keep their default. */
  function transcriptClick(event: MouseEvent) {
    if (window.getSelection()?.toString().trim()) return
    const target = event.target as HTMLElement
    if (!target.closest('.md-content')) return
    const link = target.closest<HTMLAnchorElement>('a[href]')
    if (link) {
      let href = link.getAttribute('href') || ''
      try {
        href = decodeURI(href)
      } catch {
        return
      }
      const file = fileTarget(href)
      if (file) {
        event.preventDefault()
        openFile(file)
      }
      return
    }
    const code = target.closest('code')
    if (code && !code.closest('pre')) {
      const file = fileTarget(code.textContent || '')
      if (file) openFile(file)
    }
  }
  /** Inline code that names a file looks like a link once pointed at. */
  function transcriptPointer(event: PointerEvent) {
    const code = (event.target as HTMLElement).closest('code')
    if (!code || code.dataset.fileChecked || code.closest('pre')) return
    code.dataset.fileChecked = '1'
    if (code.closest('.md-content') && fileTarget(code.textContent || ''))
      code.classList.add('file-link')
  }
  function clampSidebar(width: number) {
    return Math.round(Math.min(SIDEBAR_MAX, Math.max(SIDEBAR_MIN, width)))
  }
  /** Pixels an edge's element grows by when the pointer moves `dx` to the right. */
  function growth(dx: number, trailing: boolean) {
    return trailing !== rtl ? dx : -dx
  }
  function dragEdge(
    event: PointerEvent,
    element: HTMLElement | null,
    trailing: boolean,
    clamp: (width: number) => number,
    set: (width: number | null) => void,
    save: (width: number) => void
  ) {
    if (event.button !== 0 || !element) return
    const handle = event.currentTarget as HTMLElement
    const startX = event.clientX
    const startWidth = element.getBoundingClientRect().width
    let width: number | null = null
    handle.setPointerCapture(event.pointerId)
    const move = (e: PointerEvent) => {
      width = clamp(startWidth + growth(e.clientX - startX, trailing))
      set(width)
    }
    const end = () => {
      handle.removeEventListener('pointermove', move)
      handle.removeEventListener('pointerup', end)
      handle.removeEventListener('pointercancel', end)
      if (width !== null) save(width)
      set(null)
    }
    handle.addEventListener('pointermove', move)
    handle.addEventListener('pointerup', end)
    handle.addEventListener('pointercancel', end)
  }
  function startSidebarResize(event: PointerEvent) {
    dragEdge(
      event,
      sidebar,
      true,
      clampSidebar,
      (width) => (draggedWidth = width),
      (width) => void preference({ sidebarWidth: width })
    )
  }
  /** The canvas on screen: the shell without the sidebar. */
  function canvasSize() {
    return {
      width: (shell?.clientWidth ?? 0) - (collapsed ? 0 : (sidebar?.offsetWidth ?? 0)),
      height: shell?.clientHeight ?? 0
    }
  }
  $effect(() => {
    if (!shell || !sidebar) return
    const observer = new ResizeObserver(() => (canvas = canvasSize()))
    observer.observe(shell)
    observer.observe(sidebar)
    return () => observer.disconnect()
  })
  /**
   * The canvas with `divider` moved `delta` pixels along its split, in reading
   * order, short of squeezing a pane on either side below its minimum. A pane
   * already under it (a fresh split halves a pane) can still grow.
   */
  function movedDivider(base: LayoutNode, divider: Divider, delta: number): LayoutNode {
    const split = splitAt(base, divider.path)
    const size = canvasSize()
    const { rect, index: i, axis } = divider
    const length =
      axis === 'row' ? (rect.x1 - rect.x0) * size.width : (rect.y1 - rect.y0) * size.height
    if (!split || !length) return base
    const pair = split.sizes[i]! + split.sizes[i + 1]!
    const current = split.sizes[i]!
    const low = Math.min(current, minExtent(split.children[i]!, axis) / length)
    const high = Math.max(current, pair - minExtent(split.children[i + 1]!, axis) / length)
    const first = Math.min(high, Math.max(low, current + delta / length))
    const sizes = [...split.sizes]
    sizes[i] = first
    sizes[i + 1] = pair - first
    return resizeSplit(base, divider.path, sizes)
  }
  function startDividerDrag(event: PointerEvent, divider: Divider) {
    if (event.button !== 0) return
    const handle = event.currentTarget as HTMLElement
    const base = fitted(client.preferences.workbench)
    const row = divider.axis === 'row'
    const position = (e: PointerEvent) => (row ? e.clientX : e.clientY)
    const start = position(event)
    handle.setPointerCapture(event.pointerId)
    resizingAxis = divider.axis
    const move = (e: PointerEvent) => {
      const delta = position(e) - start
      resizedWorkbench = movedDivider(base, divider, row && rtl ? -delta : delta)
    }
    const end = () => {
      handle.removeEventListener('pointermove', move)
      handle.removeEventListener('pointerup', end)
      handle.removeEventListener('pointercancel', end)
      if (resizedWorkbench) saveWorkbench(resizedWorkbench)
      resizedWorkbench = null
      resizingAxis = null
    }
    handle.addEventListener('pointermove', move)
    handle.addEventListener('pointerup', end)
    handle.addEventListener('pointercancel', end)
  }
  /** Arrow keys on a focused divider: left and right between columns, up and down between rows. */
  function dividerKey(event: KeyboardEvent, divider: Divider) {
    const row = divider.axis === 'row'
    const [back, forward] = row ? ['ArrowLeft', 'ArrowRight'] : ['ArrowUp', 'ArrowDown']
    const step = event.key === forward ? 16 : event.key === back ? -16 : 0
    if (!step) return
    event.preventDefault()
    saveWorkbench(
      movedDivider(fitted(client.preferences.workbench), divider, row && rtl ? -step : step)
    )
  }
  /** Double-click: the panes on both sides of a divider share its room evenly. */
  function evenDivider(divider: Divider) {
    const base = fitted(client.preferences.workbench)
    const split = splitAt(base, divider.path)
    if (!split) return
    const sizes = [...split.sizes]
    const half = (sizes[divider.index]! + sizes[divider.index + 1]!) / 2
    sizes[divider.index] = sizes[divider.index + 1] = half
    saveWorkbench(resizeSplit(base, divider.path, sizes))
  }
  // A panel dragged by its title: the pane under the pointer and where on it
  // the panel would land, or outside the window, where it gets its own.
  let panelDrag = $state<{
    tab: PanelTab
    target?: PaneId
    zone?: PanelEdge | 'center'
    box?: { left: number; top: number; width: number; height: number }
    outside?: boolean
  } | null>(null)
  function dragTarget(tab: PanelTab, x: number, y: number): NonNullable<typeof panelDrag> {
    if (x < 0 || y < 0 || x > window.innerWidth || y > window.innerHeight)
      return { tab, outside: true }
    for (const element of shell?.querySelectorAll<HTMLElement>('[data-pane]') ?? []) {
      const pane = element.dataset.pane as PaneId
      // Its own pane takes it only beside the tabs it leaves there.
      if (pane === 'launcher' || !geometry.panes.has(pane)) continue
      if (pane === tab && tabsOf(workbench, tab).length < 2) continue
      const box = element.getBoundingClientRect()
      if (x < box.left || x > box.right || y < box.top || y > box.bottom) continue
      const zone = dropZone((x - box.left) / box.width, (y - box.top) / box.height, rtl)
      return { tab, target: pane, zone, box: zoneBox(box, zone, rtl) }
    }
    return { tab }
  }
  function startPanelDrag(event: PointerEvent, tab: PanelTab) {
    if (event.button !== 0) return
    const handle = event.currentTarget as HTMLElement
    const startX = event.clientX
    const startY = event.clientY
    handle.setPointerCapture(event.pointerId)
    const move = (e: PointerEvent) => {
      if (panelDrag || Math.hypot(e.clientX - startX, e.clientY - startY) > 5)
        panelDrag = dragTarget(tab, e.clientX, e.clientY)
    }
    const stop = () => {
      handle.removeEventListener('pointermove', move)
      handle.removeEventListener('pointerup', end)
      handle.removeEventListener('pointercancel', stop)
      window.removeEventListener('keydown', escape, true)
      panelDrag = null
    }
    const end = (e: PointerEvent) => {
      const drop = panelDrag
      stop()
      if (!drop) return
      dragged = true
      setTimeout(() => (dragged = false))
      if (drop.outside) detachPanel(tab, { x: e.screenX, y: e.screenY })
      else if (drop.target && drop.zone) placePanel(tab, drop.target, drop.zone)
    }
    const escape = (e: KeyboardEvent) => {
      if (e.key !== 'Escape') return
      e.preventDefault()
      e.stopPropagation()
      stop()
    }
    handle.addEventListener('pointermove', move)
    handle.addEventListener('pointerup', end)
    handle.addEventListener('pointercancel', stop)
    window.addEventListener('keydown', escape, true)
  }
  function resizeByKey(
    event: KeyboardEvent,
    element: HTMLElement | null,
    trailing: boolean,
    clamp: (width: number) => number,
    save: (width: number) => void
  ) {
    const step = event.key === 'ArrowRight' ? 16 : event.key === 'ArrowLeft' ? -16 : 0
    if (!step || !element) return
    event.preventDefault()
    save(clamp(element.getBoundingClientRect().width + growth(step, trailing)))
  }
  async function preference(patch: Parameters<DesktopClient['savePreferences']>[0]) {
    try {
      await client.savePreferences(patch)
    } catch (error) {
      client.fail(error)
    }
  }
</script>

<svelte:window onkeydown={keydown} />
<svelte:document onvisibilitychange={() => (pageVisible = !document.hidden)} />
<!-- The sidebar, then the canvas: the chat and the open panels, laid out
     from the workbench tree as one grid. -->
<div
  class:sidebar-collapsed={collapsed}
  class:sidebar-resizing={draggedWidth !== null || resizingAxis === 'row'}
  class:row-resizing={resizingAxis === 'column'}
  class:panel-dragging={panelDrag !== null}
  class="desktop-shell"
  bind:this={shell}
  style:--sidebar-width={sidebarWidth === defaultPreferences.sidebarWidth
    ? undefined
    : `${sidebarWidth}px`}
  style:grid-template-columns="var(--sidebar-column) {grid.columns}"
  style:grid-template-rows={grid.rows}
>
  <aside class="sidebar" bind:this={sidebar}>
    <Sidebar
      {client}
      {t}
      pinned={pinnedChats}
      sections={chatSections}
      {chatState}
      bind:filter={sidebarFilter}
      bind:showArchived
      renameSource={renameWhere === 'sidebar' ? renameSource : ''}
      bind:renameTitle
      canBack={visitIndex > 0}
      canForward={visitIndex < visits.length - 1}
      onBack={() => travel(-1)}
      onForward={() => travel(1)}
      onCollapse={() => (collapsed = true)}
      onOpenSearch={openSearch}
      onStartRename={(chat) => startRename(chat, 'sidebar')}
      onCommitRename={() => void commitRename()}
      onCancelRename={() => (renameSource = '')}
      {runtime}
    />
    <!-- A focusable separator is ARIA's window-splitter widget (drag, or arrow
         keys); Svelte's a11y rules only know the static kind. -->
    <!-- svelte-ignore a11y_no_noninteractive_tabindex, a11y_no_noninteractive_element_interactions -->
    <div
      class="sidebar-resizer"
      role="separator"
      aria-orientation="vertical"
      aria-label={t('resizeSidebar')}
      aria-valuemin={SIDEBAR_MIN}
      aria-valuemax={SIDEBAR_MAX}
      aria-valuenow={sidebarWidth}
      tabindex="0"
      use:tip={t('resizeSidebar')}
      onpointerdown={startSidebarResize}
      onkeydown={(event) =>
        resizeByKey(event, sidebar, true, clampSidebar, (width) =>
          preference({ sidebarWidth: width })
        )}
      ondblclick={() => void preference({ sidebarWidth: defaultPreferences.sidebarWidth })}
    ></div>
  </aside>
  <section
    class="main-column"
    class:empty-chat={client.view === 'chat' && isEmpty}
    class:with-index={prompts.length >= 3}
    class:pane-hidden={!geometry.panes.has('chat')}
    class:at-top={geometry.panes.get('chat')?.y0 === 0}
    class:controls-left={corners.left === 'chat'}
    class:controls-right={corners.right === 'chat'}
    data-pane="chat"
    style:grid-area={grid.pane('chat') ?? CHAT_AREA}
  >
    <header class="workspace-header">
      <div class="header-left">
        {#if collapsed}<span class="header-history no-drag"
            ><button
              class="icon-button"
              aria-label={t('toggleSidebar')}
              use:tip={{ text: t('toggleSidebar'), shortcut: keys('toggle-sidebar') }}
              onclick={() => (collapsed = false)}><PanelLeft size={17} /></button
            ><button
              class="icon-button"
              aria-label={t('back')}
              disabled={visitIndex <= 0}
              use:tip={{ text: t('back'), shortcut: keys('back') }}
              onclick={() => travel(-1)}><ArrowLeft size={16} /></button
            ><button
              class="icon-button"
              aria-label={t('forward')}
              disabled={visitIndex >= visits.length - 1}
              use:tip={{ text: t('forward'), shortcut: keys('forward') }}
              onclick={() => travel(1)}><ArrowRight size={16} /></button
            ></span
          >{/if}
        {#if client.view !== 'chat'}<span class="header-title">{t(client.view as Label)}</span>
        {:else if titleItems.length}
          {#if renameSource && renameWhere === 'header'}<input
              class="header-rename no-drag"
              aria-label={t('rename')}
              bind:value={renameTitle}
              onkeydown={(event) => {
                if (event.key === 'Enter' && !event.isComposing) void commitRename()
                if (event.key === 'Escape') {
                  event.stopPropagation()
                  renameSource = ''
                }
              }}
              onblur={() => void commitRename()}
              {@attach (node) => {
                queueMicrotask(() => {
                  node.focus()
                  node.select()
                })
              }}
            />{/if}
          <!-- Stays mounted while renaming: Rename is picked from it as it closes. -->
          <DropdownMenu
            class="header-title-menu no-drag {renameSource && renameWhere === 'header'
              ? 'hidden'
              : ''}"
            items={titleItems}
            onSelect={(action) => void titleAction(action)}
            ariaLabel={t('chatActions')}
            title=""
          >
            {#snippet trigger()}<span class="header-title">{client.title(client.activeSource)}</span
              ><ChevronDown size={14} />{/snippet}
          </DropdownMenu>
        {:else}<span class="header-title">{client.title(client.activeSource)}</span>{/if}
        {#if client.view === 'chat' && client.workspace}<span
            class="header-chip"
            title={client.workspace}
            ><Folder size={13} /><span>{folderName(client.workspace)}</span
            >{#if branchInfo.branch}<GitBranch size={12} /><span>{branchInfo.branch}</span
              >{/if}</span
          >{/if}
      </div>
      {#if client.view === 'chat' && toggleHost === 'chat'}<div class="header-actions no-drag">
          <SidePanelToggle
            {t}
            {rtl}
            open={sidePanelOpen}
            shortcut={keys('toggle-panels')}
            onToggle={toggleSidePanel}
          />
        </div>{/if}
    </header>
    {#if !client.ready}<div class="startup">
        <AndaMark working class="anda-logo" />
        <p>{t('loading')}</p>
      </div>
    {:else if client.view === 'chat'}
      {#if isEmpty}<WelcomeField {dark} origin={welcomeMark} />{/if}
      {#if client.readOnly}<div class="status-banner">
          <span>{t('readOnly')}</span><button onclick={() => client.newChat()}
            >{t('newChat')}</button
          >
        </div>{/if}
      {#if client.connection.needsSetup}<div class="status-banner">
          <span>{t(client.needsModelSetup ? 'setupMissingModel' : 'setupRepair')}</span>
          <button
            onclick={() =>
              client.needsModelSetup ? (client.modelSetupOpen = true) : openAgentConfig()}
          >
            {t(client.needsModelSetup ? 'connectModel' : 'setupAdvanced')}
          </button>
        </div>
      {:else if !client.authorized}<div class="status-banner">
          <span>{client.connection.error || t('disconnected')}</span><button
            onclick={() => void reconnect()}>{t('reconnect')}</button
          >
        </div>{/if}
      {#if client.systemMessage}<div
          class:error={client.systemMessage.kind === 'error'}
          class="status-banner"
        >
          <span>{client.systemMessage.text}</span><button
            class="icon-button"
            aria-label={t('close')}
            onclick={() => (client.systemMessage = null)}><X size={14} /></button
          >
        </div>{/if}
      {#each currentPending as pending (pending.id)}<div class="uncertain-banner">
          <p>{t('unconfirmed')}</p>
          <blockquote>{pending.prompt}</blockquote>
          <button onclick={() => void acknowledge(pending.id)}>{t('reviewed')}</button>
        </div>{/each}
      {#if prompts.length >= 3}<TurnIndex
          {prompts}
          active={activePrompt}
          {t}
          onJump={jumpTo}
        />{/if}
      <ChatTimeline
        source={client.activeSource}
        {messages}
        follow={plan}
        bind:viewport={scrollArea}
        scrollClass="conversation-scroll"
        onScroll={updateActivePrompt}
      >
        {#if isEmpty}<div class="welcome">
            <div class="welcome-mark" bind:this={welcomeMark}>
              <span class="welcome-aura" aria-hidden="true"></span>
              <AndaMark track class="welcome-panda" />
            </div>
            <h1>{t('welcome')}</h1>
            <p>{t('intro')}</p>
            <div class="suggestions">
              <button onclick={addProject}><Folder size={16} />{t('suggestion1')}</button><button
                onclick={() =>
                  (client.incomingDraft = {
                    id: crypto.randomUUID(),
                    text: t('organizePrompt'),
                    createdAt: Date.now()
                  })}><Sparkles size={16} />{t('suggestion2')}</button
              ><button onclick={() => (client.view = 'memory')}
                ><BrainCircuit size={16} />{t('suggestion3')}</button
              >
            </div>
            {#if recentFolders.length}<div class="recent-projects">
                <span>{t('recentProjects')}</span>
                {#each recentFolders.slice(0, 4) as path (path)}<button
                    class:active={client.workspace === path}
                    title={path}
                    onclick={() => client.setNewChatWorkspace(path)}
                    ><Folder size={13} />{folderName(path)}</button
                  >{/each}
              </div>{/if}
          </div>
        {:else}<!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_static_element_interactions -->
          <div class="transcript" onclick={transcriptClick} onpointerover={transcriptPointer}>
            {#if channel?.hasPreviousConversations}
              <button class="history-button" disabled={channel.loadingPrevious} onclick={loadHistory}>{t('history')}</button>
            {/if}
            {#snippet transcriptItem(row: TranscriptRow)}
              <div class="transcript-item" data-message-id={row.id}>
                {#if row.kind === 'message'}
                  <ChatMessageItem message={row.message} dockedActionId={pendingActions[0]?.id}
                    quickPromptActive={client.quickPrompts.has(row.message.text)}
                    {promptSkills}
                    onToggleQuickPrompt={(text) => client.quickPrompts.toggle(text)}
                    onQuote={composerDisabled ? undefined : (text) => queueQuote(text, 'quote')}
                    onOpenFile={openFile}
                    onOpenSkill={openSkill} />
                {:else}
                  <ChatActivity {row} />
                {/if}
              </div>
            {/snippet}
            {#each transcriptGroups as group (group._id)}
              {#each group.rows as row (row.id)}
                {#if row !== liveRow}
                  {@render transcriptItem(row)}
                  {#if row.lastMessageId && turnFiles.has(row.lastMessageId)}
                    <EditedFiles files={turnFiles.get(row.lastMessageId)!} workspace={client.workspace} {t} onOpen={openEditedFile} />
                  {/if}
                {/if}
              {/each}
            {/each}
            {#each sideTranscript.rows as row (row.id)}
              {@render transcriptItem(row)}
            {/each}
            {#if plan.length}
              <div class="transcript-item transcript-plan">
                {#key client.activeSource + ':' + (transcriptGroups.findLast((group) => group.lastPromptId)?.lastPromptId || '')}
                  <ChatPlan steps={plan} {working} />
                {/key}
              </div>
            {/if}
            {#if working}<ChatWorkingIndicator
                label={t('working')}
                {elapsed}
                step={currentStep}
                activity={liveRow}
              />{/if}
          </div>{/if}
      </ChatTimeline>
      <ChatSelectionToolbar
        containers={[scrollArea]}
        disabled={composerDisabled}
        onQuote={(text) => queueQuote(text, 'quote')}
        onSideQuestion={(text) => queueQuote(text, 'side')}
      />
      <footer class="composer-footer">
        <div class="composer-container">
          <ActionDock
            bind:this={dock}
            pending={pendingActions}
            onReply={currentPending.length ? undefined : (text) => send({ text, attachments: [] })}
            shortcuts={{ approve: keys('approve'), deny: keys('deny') }}
          />
          {#key client.activeSource}<ChatComposer
              disabled={composerDisabled}
              connectAction={client.needsModelSetup
                ? { label: t('connectModel'), run: () => (client.modelSetupOpen = true) }
                : undefined}
              placeholder={t('prompt')}
              sending={submitting}
              {working}
              stoppable={(working || client.voice.speaking) && !client.readOnly}
              queuedMessages={messageQueue.items(client.activeSource)}
              queuePaused={messageQueue.isPaused(client.activeSource)}
              onSend={send}
              onQueue={(draft) => messageQueue.enqueue(client.activeSource, draft)}
              onRemoveQueued={(id) => messageQueue.remove(client.activeSource, id)}
              onSteerQueued={(item) => void steerOrSendQueued(client.activeSource, item)}
              onClearQueue={() => messageQueue.clear(client.activeSource)}
              onStop={stopActiveTask}
              voiceEnabled={pageVisible && client.authorized && !client.islandVoice.active}
              browserSpeechEnabled={false}
              voiceAvailable={client.authorized &&
                client.voice.capabilities.transcription.length > 0}
              voiceCapabilities={client.voice.capabilities}
              voiceSpeaking={client.voice.speaking}
              voiceSource={client.activeSource || undefined}
              onVoiceInterrupt={() => client.voice.stopSpeaking()}
              onVoiceDuck={() => client.voice.duckSpeaking()}
              onVoiceUnduck={() => client.voice.unduckSpeaking()}
              onVoiceCommitCue={() => client.voice.playCommitCue()}
              onConfigureVoice={() => openAgentConfig('transcription')}
              onRefreshVoiceCapabilities={() =>
                client.voice.refreshCapabilities().catch(() => {})}
              openSpeechInput={(signal, caption) => client.voice.openTranscription(signal, caption)}
              warmSpeechInput={() => client.voice.warmTranscription()}
              onVoiceSend={(recording) => client.sendVoiceTurn(recording)}
              approvalMode={client.preferences.approvalMode}
              approvalModeDisabled={!client.authorized || client.readOnly}
              onApprovalModeChange={(mode) => preference({ approvalMode: mode })}
              memoryMode={channel?.memoryMode}
              memoryModeDisabled={!channel?.canChangeMemoryMode}
              onMemoryModeChange={channel ? (mode) => channel?.setMemoryMode(mode) : undefined}
              submitKeyMode={client.preferences.submitKeyMode}
              onLoadSkills={client.authorized ? () => client.skills.listPrompts() : undefined}
              {promptSkills}
              {skillsRevision}
              mcpResources={client.authorized ? client.mcp : undefined}
              quickPrompts={client.quickPrompts.items}
              onRemoveQuickPrompt={(prompt) => client.quickPrompts.remove(prompt.text)}
              onClearQuickPrompts={() => client.quickPrompts.clear()}
              onUseQuickPrompt={(prompt) => client.quickPrompts.use(prompt.text)}
              incomingDraft={client.incomingDraft}
              incomingQuote={quoteRequest?.source === client.activeSource ? quoteRequest : null}
              initialDraft={client.getDraft(client.activeSource)}
              onDraftChange={(draft) => client.saveDraft(client.activeSource, draft)}
            >
              {#snippet leadingActions()}
                <span class="composer-context">
                  <DropdownMenu
                    class="composer-workspace"
                    items={folderItems}
                    value={client.workspace || ''}
                    onSelect={chooseFolder}
                    heading={client.isNewChat ? t('workspaceFor') : t('newChatIn')}
                    ariaLabel={t('workspaceFor')}
                    title={client.workspace || t('noFolder')}
                    align="start"
                  >
                    {#snippet trigger()}<Folder size={14} class="shrink-0" /><span class="truncate"
                        >{client.workspace ? folderName(client.workspace) : t('noFolder')}</span
                      ><ChevronDown size={12} class="shrink-0 opacity-70" />{/snippet}
                  </DropdownMenu>
                </span>
              {/snippet}
              {#snippet actions()}
                {#if contextUsage && contextUsage.tokens > 0}
                  {@const percent = contextPercent(contextUsage.tokens, contextUsage.window)}
                  {@const used = formatTokens(contextUsage.tokens)}
                  {@const capacity = formatTokens(contextUsage.window)}
                  {@const lines = [
                    percent === undefined
                      ? t('contextUsageNoWindow', { used })
                      : t('contextUsage', { used, window: capacity, percent: String(percent) }),
                    ...(usage
                      ? [
                          t('conversationUsage', {
                            input: formatTokens(usage.input_tokens),
                            cached: formatTokens(usage.cached_tokens),
                            hitRate: String(
                              cacheHitPercent(usage.input_tokens, usage.cached_tokens)
                            ),
                            output: formatTokens(usage.output_tokens),
                            requests: String(usage.requests)
                          })
                        ]
                      : [])
                  ]}
                  <span
                    class="usage-meter"
                    class:usage-meter-high={percent !== undefined && percent >= 80}
                    role="img"
                    aria-label={lines.join('. ')}
                    use:tip={lines.join('\n')}
                  >
                    {#if percent === undefined}
                      <Gauge size={14} /><span class="usage-meter-text">{used}</span>
                    {:else}
                      <svg class="context-ring" viewBox="0 0 16 16" aria-hidden="true">
                        <circle cx="8" cy="8" r="6" pathLength="100" />
                        <circle
                          class="context-ring-fill"
                          cx="8"
                          cy="8"
                          r="6"
                          pathLength="100"
                          stroke-dasharray="{percent} 100"
                          transform="rotate(-90 8 8)"
                        />
                      </svg><span class="usage-meter-text">{used} / {capacity}</span>
                    {/if}
                  </span>
                {/if}
                {#if modelItems.length}
                  <DropdownMenu
                    class="composer-model"
                    items={modelItems}
                    value={client.modelState.activeModel || ''}
                    onSelect={chooseModel}
                    ariaLabel="Model"
                    title={t('modelScope')}
                    align="end"
                  >
                    {#snippet trigger()}
                      {#if reloadingModels}<LoaderCircle size={13} class="animate-spin" />{/if}
                      <span class="truncate"
                        >{client.modelState.activeModel
                          ? modelLabel(client.modelState.activeModel)
                          : t('chooseModel')}</span
                      >
                      <ChevronDown size={12} class="shrink-0 opacity-70" />
                    {/snippet}
                  </DropdownMenu>
                {/if}
              {/snippet}
            </ChatComposer>{/key}
        </div>
      </footer>
    {:else if client.view === 'memory'}<div class="management-page"><MemoryWorkspace /></div>
    {:else if client.view === 'skills'}<div class="management-page"><SkillsWorkspace initialSkill={requestedSkill} /></div>
    {:else if client.view === 'mcp'}<div class="management-page">
        <McpWorkspace
          installLink={client.mcpInstall}
          onInstallLinkHandled={() => (client.mcpInstall = null)}
        />
      </div>
    {:else if client.view === 'bookmarks'}<div class="management-page"><BookmarksWorkspace /></div>
    {:else if client.view === 'automations'}<div class="management-page">
        <Automations {client} />
      </div>
    {/if}
    {#if client.ready && (client.view === 'settings' || configDirty)}<SettingsPage
        visible={client.view === 'settings'}
        bind:configDirty
        bind:configSectionRequest
        {client}
        {t}
        bind:category={settingsCategory}
        {runtime}
      />{/if}
  </section>
  {#if launcherShown}
    {@const rect = geometry.panes.get('launcher')}
    <aside
      class="resource-panel launcher-panel"
      class:drawer={!rect}
      class:at-top={rect?.y0 === 0}
      class:controls-left={corners.left === 'launcher'}
      class:controls-right={corners.right === 'launcher'}
      data-pane="launcher"
      style:grid-area={grid.pane('launcher') ?? CHAT_AREA}
      style:--drawer-width="340px"
    >
      <header class="panel-header">
        <span class="panel-header-fill"></span>
        <div class="panel-actions">
          {#if toggleHost === 'launcher'}<SidePanelToggle
              {t}
              {rtl}
              open
              shortcut={keys('toggle-panels')}
              onToggle={toggleSidePanel}
            />{:else}<button
              class="icon-button"
              aria-label={t('close')}
              use:tip={t('close')}
              onclick={() => (launcher = false)}><X size={16} /></button
            >{/if}
        </div>
      </header>
      <PanelLauncher {t} platform={client.platform} {stats} onOpen={(tab) => showPanel(tab)} />
    </aside>
  {/if}
  {#each shownPanels as tab (tab)}
    {@const rect = geometry.panes.get(tab)}
    <aside
      class="resource-panel"
      class:pane-hidden={!rect && drawerTab !== tab}
      class:drawer={drawerTab === tab}
      class:at-top={rect?.y0 === 0}
      class:controls-left={corners.left === tab}
      class:controls-right={corners.right === tab}
      data-pane={tab}
      style:grid-area={grid.pane(tab) ?? CHAT_AREA}
      style:--drawer-width={tab === 'resources' ? '340px' : '560px'}
    >
      <WorkbenchPanel
        bind:this={panelViews[tab]}
        {client}
        {t}
        {tab}
        tabs={drawerTab ? shownPanels : tabsOf(workbench, tab)}
        {dark}
        {resources}
        {sessionFiles}
        {fileRequest}
        {changeFocus}
        edge={edgeOf(rect)}
        filled={filled === tab}
        {stats}
        sidePanel={toggleHost === tab ? sidePanel : null}
        onSelect={selectPanel}
        onMove={(edge) => movePanel(tab, edge)}
        onFill={drawerTab ? undefined : (fill) => (filledTab = fill ? tab : null)}
        onDetach={() => detachPanel(tab)}
        onDragStart={rect && !filled ? startPanelDrag : undefined}
        onCloseTab={closePanel}
        onAdd={(added) => showPanel(added, true, drawerTab ? undefined : tab)}
        onOpenAddMenu={() => void loadChangeStats()}
      />
    </aside>
  {/each}
  {#each geometry.dividers as divider (divider.key)}
    {@const [from, to] =
      divider.axis === 'row'
        ? [divider.rect.x0, divider.rect.x1]
        : [divider.rect.y0, divider.rect.y1]}
    <!-- svelte-ignore a11y_no_noninteractive_tabindex, a11y_no_noninteractive_element_interactions -->
    <div
      class="pane-divider {divider.axis}"
      role="separator"
      aria-orientation={divider.axis === 'row' ? 'vertical' : 'horizontal'}
      aria-label={t('resizePanel')}
      aria-valuemin={0}
      aria-valuemax={100}
      aria-valuenow={Math.round(((divider.at - from) / (to - from)) * 100)}
      tabindex="0"
      use:tip={t('resizePanel')}
      style:grid-area={grid.divider(divider)}
      onpointerdown={(event) => startDividerDrag(event, divider)}
      onkeydown={(event) => dividerKey(event, divider)}
      ondblclick={() => evenDivider(divider)}
    ></div>
  {/each}
</div>
{#if panelDrag}<div class="panel-drag-layer" aria-hidden="true">
    {#if panelDrag.box}<div
        class="panel-drop"
        style:left="{panelDrag.box.left}px"
        style:top="{panelDrag.box.top}px"
        style:width="{panelDrag.box.width}px"
        style:height="{panelDrag.box.height}px"
      ></div>{/if}
  </div>{/if}
{#if searchOpen}<div
    class="modal-backdrop"
    role="presentation"
    onclick={(event) => {
      if (event.target === event.currentTarget) searchOpen = false
    }}
  >
    <div
      use:focusDialog={() => (searchOpen = false)}
      class="search-dialog"
      role="dialog"
      aria-modal="true"
      aria-label={t('search')}
      tabindex="-1"
    >
      <div class="search-input">
        <Search size={19} /><input
          placeholder={t('searchHint')}
          aria-label={t('search')}
          bind:value={query}
          oninput={resetHistorySearch}
          onkeydown={(event) => {
            if (event.key === 'Enter' && !event.isComposing) void searchHistory()
          }}
        /><button class="icon-button" aria-label={t('close')} onclick={() => (searchOpen = false)}
          ><X size={17} /></button
        >
      </div>
      <div class="search-results">
        {#each searchChats as chat (chat.source)}<button
            onclick={() => {
              void client.switchChannel(chat.source)
              searchOpen = false
            }}><Circle size={12} /><span>{chat.title}</span><ArrowUpRight size={14} /></button
          >{/each}{#each searchResults as result (result._id)}<button
            onclick={() => void openHistory(result)}
            ><Search size={13} /><span>{result.label || `Conversation ${result._id}`}</span
            ><ArrowUpRight size={14} /></button
          >{/each}
        {#if searchError}<p role="alert">{searchError}</p>
        {:else if searchBusy}<p role="status">{t('loading')}</p>
        {:else if !searchChats.length && !searchResults.length && (!query.trim() || searched || !client.authorized)}
          <p role="status">{t('emptySearch')}</p>
        {/if}
        {#if query.trim() && client.authorized && !searchBusy && !searched}
          <button onclick={() => void searchHistory()}
            ><Search size={14} /><span>{t('searchHistory')}</span><kbd>↵</kbd></button
          >
        {/if}
      </div>
    </div>
  </div>{/if}
{#if confirmStopOpen}
  <Modal
    bind:open={confirmStopOpen}
    alert
    title={t('confirmStop')}
    contentClass="min-h-0 sm:max-w-md"
  >
    <p class="muted">{t('confirmStopDetail')}</p>
    {#snippet footer()}
      <button class="dialog-button" onclick={() => (confirmStopOpen = false)}>{t('cancel')}</button
      ><button class="danger" onclick={() => void stopDaemon()}>{t('stopDaemon')}</button>
    {/snippet}
  </Modal>
{/if}
{#if client.updateDialogOpen}
  <UpdateDialog
    status={client.updateStatus}
    offer={client.updateOffer}
    language={client.preferences.language}
    onclose={() => (client.updateDialogOpen = false)}
    oncheck={() => void checkUpdate()}
    oncontinue={() => void continueUpdate()}
  />
{/if}
{#if client.modelSetupOpen && !client.updateDialogOpen}
  <ModelSetup {client} onadvanced={openAgentConfig} />
{/if}
