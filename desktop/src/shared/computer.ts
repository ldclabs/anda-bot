import type { ComputerGrantSubmit, ComputerWindowSelection, LeaseScope, ModalityGrant } from './app-protocol'

export interface ComputerWindowBounds {
  x: number
  y: number
  width: number
  height: number
}

export interface PickableWindow extends ComputerWindowSelection {
  bounds?: ComputerWindowBounds
}

export interface DisplayNotchInfo {
  index: number
  originX: number
  originY: number
  width: number
  height: number
  backingScale: number
  notchTop: number
  notchWidth: number
}

export interface ComputerDoctorReport {
  available: boolean
  platform: string
  helperPath: string | null
  accessibilityGranted: boolean | null
  screenRecordingGranted: boolean | null
  capabilities?: Record<string, unknown> | null
  displays?: DisplayNotchInfo[]
  error?: string
}

export interface ActiveComputerLeaseView {
  leaseId: string
  windowTitle: string
  appName: string
  scope: LeaseScope
  modality: ModalityGrant
  currentStep?: string
}

export interface ComputerUiState {
  enabled: boolean
  helperReady: boolean
  accessibilityGranted: boolean | null
  screenRecordingGranted: boolean | null
  activeLease: ActiveComputerLeaseView | null
  stagedGrant: ComputerGrantSubmit | null
  lastError?: string | null
}

export type ComputerUiRequest =
  | { action: 'status' }
  | { action: 'doctor' }
  | { action: 'list_windows' }
  | {
      action: 'prepare_grant'
      target: 'host_window' | 'virtual_display'
      windows: ComputerWindowSelection[]
      scope: LeaseScope
      modality: ModalityGrant
      localOnly?: boolean
    }
  | { action: 'clear_grant' }
  | { action: 'stop' }
  | { action: 'open_privacy_settings'; kind: 'accessibility' | 'screen_recording' }

export type ComputerPillMode =
  | 'hidden'
  | 'sessions'
  | 'lease_prompt'
  | 'executing'
  | 'confirming'
  | 'handoff'
  | 'completed'

export type ComputerPillAccent = 'background' | 'foreground' | 'warning'

export type ComputerPillDock = 'top-center' | 'top-left' | 'top-right' | 'bottom-center'

export type IslandPresentation = 'notch' | 'floating'

export type IslandSessionPhase = 'thinking' | 'working' | 'waiting_approval' | 'computer_use'

export interface IslandPendingActionChoice {
  id: string
  label: string
  description?: string
  requiresInput: boolean
}

export interface IslandPendingAction {
  actionId: string
  sessionId: string
  conversationId: number
  kind: 'tool_approval' | 'choice' | string
  title: string
  summary?: string
  command?: string
  approveLabel?: string
  denyLabel?: string
  rememberLabel?: string
  choices?: IslandPendingActionChoice[]
  createdAtMs: number
}

export interface IslandSessionItem {
  sessionId: string
  source: string
  conversationId: number
  title: string
  phase: IslandSessionPhase
  detail?: string
  model?: string
  startedAtMs: number
  activeAtMs: number
  contextTokens: number
  contextWindow: number
  totalTokens: number
  hasGoal: boolean
  backgroundTaskCount: number
  isComputerUse?: boolean
  pendingActions?: IslandPendingAction[]
}

export interface ComputerPillWindowOption {
  index: number
  appName: string
  title: string
  appId: string
}

export interface ComputerPillView {
  mode: ComputerPillMode
  theme: 'system' | 'light' | 'dark'
  language: string
  title: string
  subtitle: string
  accent: ComputerPillAccent
  hotkey: string
  presentation?: IslandPresentation
  notchWidth?: number
  notchHeight?: number
  drawerExpanded?: boolean
  pinned?: boolean
  hoverExpand?: boolean
  snappingPreview?: boolean
  sessions?: IslandSessionItem[]
  promptId?: string
  leaseOptions?: ComputerPillWindowOption[]
  detail?: string
  preview?: string
  expiresAtMs?: number
}

export type ComputerPillAction =
  | { action: 'ready' }
  | { action: 'stop' }
  | { action: 'expand_main' }
  | { action: 'resolve_prompt'; promptId: string; response: number }
  | { action: 'resize'; promptId?: string; drawer?: boolean; height: number }
  | { action: 'drag_start' }
  | { action: 'drag_end' }
  | { action: 'move_by'; dx: number; dy: number }
  | { action: 'dock'; position: ComputerPillDock }
  | { action: 'toggle_drawer'; expanded?: boolean; source?: 'click' | 'hover' }
  | { action: 'toggle_pin' }
  | { action: 'set_presentation'; presentation: IslandPresentation }
  | { action: 'focus_session'; source: string; conversationId: number }
  | { action: 'stop_session'; sessionId: string }
  | {
      action: 'respond_action'
      actionId: string
      conversationId: number
      approve?: boolean
      remember?: boolean
      choiceId?: string
    }
  | { action: 'refresh_sessions' }
  | { action: 'open_settings' }
  | { action: 'set_mouse_passthrough'; ignore: boolean }

export interface ComputerPillBridge {
  invoke(action: ComputerPillAction): Promise<void>
  onState(listener: (state: ComputerPillView) => void): () => void
}
