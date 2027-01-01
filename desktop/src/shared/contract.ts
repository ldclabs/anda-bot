import type { GitRequest, TerminalRequest, WorkspaceFileRequest } from './workbench'
import type { BrowserRequest, BrowserState } from './browser'
import type { SubmissionReceipt } from './app-protocol'
import { defaultWorkbench, type LayoutNode, type PanelRequest, type PanelTab } from './panels'
import { DEFAULT_ISLAND_VOICE_HOTKEY } from './hotkey'
export type Theme = 'system' | 'light' | 'dark'
export type ApprovalMode = 'request_approval' | 'on_risk' | 'full_access' | 'custom'
export type SidebarGroup = 'none' | 'date' | 'project'
export interface ChatEntry {
  source: string
  title: string
  workspace?: string
  pinned?: boolean
  archived?: boolean
  /** Last activity: a sent prompt or a task that finished. */
  updatedAt: number
  /** When the chat was last seen; a chat updated after it reads as unread. */
  readAt?: number
}
export interface ProjectEntry {
  id: string
  path: string
  name: string
}
export interface Preferences {
  theme: Theme
  language: string
  submitKeyMode: 'enter' | 'modifier-enter'
  approvalMode: ApprovalMode
  notifications: boolean
  betaUpdates: boolean
  launchAtLogin: boolean
  /** Collapse the desktop window into a floating top pill during Computer Use. */
  computerCollapseToPill: boolean
  /** Floating surface presentation: docked to top notch/edge ('notch') or detached ('floating'). */
  islandMode: 'notch' | 'floating'
  /** Show the Dynamic Island / floating pill automatically when agent sessions are running. */
  islandLiveSessions: boolean
  /** Keep the compact Dynamic Island / floating pill visible even when no sessions are running. */
  islandAlwaysVisible: boolean
  /** Expand the Dynamic Island session drawer on pointer hover after a short intent delay. */
  islandHoverExpand: boolean
  /** Keep the Dynamic Island session drawer pinned open across updates. */
  islandPinned: boolean
  /** Register a global hotkey for explicit island voice input. */
  islandVoiceShortcut: boolean
  /** Electron accelerator for the global island voice hotkey (e.g. `Alt+Shift+Space`). */
  islandVoiceHotkey: string
  /** Sidebar width in CSS pixels, set by dragging its edge. */
  sidebarWidth: number
  /** How the chat and the open workbench panels tile the main window. */
  workbench: LayoutNode
  /** Panels that open in windows of their own. */
  detachedPanels: PanelTab[]
  /** The side panel's toggle put the canvas's panels away; the layout is kept. */
  panelsHidden: boolean
  sidebarGroup: SidebarGroup
  chats: ChatEntry[]
  projects: ProjectEntry[]
  activeSource?: string
  drafts: Record<string, string>
}
/** An empty profile; `language: ''` follows the system locale. */
export const defaultPreferences: Preferences = {
  theme: 'system',
  language: '',
  submitKeyMode: 'enter',
  approvalMode: 'on_risk',
  notifications: true,
  betaUpdates: false,
  launchAtLogin: false,
  computerCollapseToPill: true,
  islandMode: 'notch',
  islandLiveSessions: true,
  islandAlwaysVisible: true,
  islandHoverExpand: true,
  islandPinned: false,
  islandVoiceShortcut: true,
  islandVoiceHotkey: DEFAULT_ISLAND_VOICE_HOTKEY,
  sidebarWidth: 242,
  workbench: defaultWorkbench,
  detachedPanels: [],
  panelsHidden: false,
  sidebarGroup: 'none',
  chats: [],
  projects: [],
  drafts: {}
}
export interface DaemonView {
  connected: boolean
  needsSetup?: boolean
  setupIssues?: string[]
  home: string
  baseUrl: string
  /** The shared `anda` CLI this app runs its daemon commands with. */
  binary: string | null
  bundleOwnsRuntime?: boolean
  error?: string
  version?: string
  instanceId?: string
  desktopProtocol?: number
  liveEvents?: boolean
  computerUse?: boolean
}
export interface Bootstrap {
  daemon: DaemonView
  preferences: Preferences
  platform: string
  version: string
  pending: PendingSubmission[]
  update: UpdateStatus | null
  updateOffer: UpdateOffer | null
  updateRequested: boolean
  fullScreen: boolean
  /** Panels open in their own windows, which outlive a reload of this one. */
  panelWindows: PanelTab[]
}
/** What the user asked for: checking both channels, or the status bar's download or restart step. */
export type UpdateOperation = 'check' | 'download' | 'install'
export interface UpdateStatus {
  phase: 'running' | 'complete' | 'error'
  operation: UpdateOperation
  message: string
}
/** The status bar's update step: download a found release, or restart into a downloaded one. */
export interface UpdateOffer {
  version: string
  ready: boolean
}
export interface PendingSubmission {
  id: string
  source: string
  prompt: string
  time: number
  state: 'sending' | 'unknown' | 'completed' | 'failed'
  receipt?: boolean
}
export interface NativeEvent {
  type:
    | 'navigate'
    | 'mcp-install'
    | 'connection'
    | 'menu'
    | 'update'
    | 'update-status'
    | 'update-offer'
    | 'submissions'
    | 'state'
    | 'voice-asr-delta'
    | 'island-voice'
    | 'terminal'
    | 'browser'
    | 'browser-reveal'
    | 'computer'
    | 'preferences'
    | 'fullscreen'
    | 'panel-window'
    | 'panel-context'
  value?: unknown
}
export interface DesktopBridge {
  chatgpt<Result>(
    request: import('../../../chrome-extension/src/lib/anda/chatgpt/types').ChatGptRequest
  ): Promise<Result>
  browser(request: BrowserRequest): Promise<BrowserState>
  computer<Result = unknown>(request: import('./computer').ComputerUiRequest): Promise<Result>
  git<Result>(request: GitRequest): Promise<Result>
  workspaceFile<Result>(request: WorkspaceFileRequest): Promise<Result>
  terminal<Result>(request: TerminalRequest): Promise<Result>
  panel<Result>(request: PanelRequest): Promise<Result>
  bootstrap(): Promise<Bootstrap>
  ready(): Promise<void>
  connect(): Promise<DaemonView>
  control(action: 'stop' | 'restart'): Promise<DaemonView>
  rpc<Result>(method: string, params: unknown[], submissionId?: string): Promise<Result>
  config<Result>(
    method: 'GET' | 'PUT',
    content?: string,
    expectedRevision?: string
  ): Promise<Result>
  preferences(patch: Partial<Preferences>): Promise<void>
  storageGet(keys: string[]): Promise<Record<string, unknown>>
  storageSet(items: Record<string, unknown>): Promise<void>
  chooseWorkspace(): Promise<string | null>
  chooseBinary(): Promise<DaemonView>
  notify(source: string, title: string, body: string): Promise<void>
  reportIslandVoice(state: import('./computer').IslandVoiceState): Promise<void>
  pauseVoiceShortcut?(paused: boolean): Promise<void>
  acknowledgeSubmission(id: string): Promise<void>
  readSubmission(id: string): Promise<SubmissionReceipt | null>
  openExternal(url: string): Promise<void>
  showLogs(): Promise<void>
  printHtml(html: string): Promise<void>
  checkUpdate(): Promise<string>
  /** Takes the offered update step and reports the operation's final status. */
  continueUpdate(): Promise<UpdateStatus | null>
  copyExtensionToken(): Promise<void>
  onEvent(listener: (event: NativeEvent) => void): () => void
}
