import type {
  ComputerGrantSubmit,
  ComputerWindowSelection,
  LeaseScope,
  LiveSessionSnapshot,
  ModalityGrant
} from './app-protocol'

export interface ComputerWindowBounds {
  x: number
  y: number
  width: number
  height: number
}

export interface PickableWindow extends ComputerWindowSelection {
  bounds?: ComputerWindowBounds
}

export const MAX_LEASE_WINDOWS = 3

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
  /** The capture process's preflight. Only this result authorizes a visual lease. */
  screenRecordingGranted: boolean | null
  /** macOS can report a new grant to Desktop before its running helper sees it. */
  desktopScreenRecordingGranted?: boolean
  capabilities?: Record<string, unknown> | null
  displays?: DisplayNotchInfo[]
  error?: string
}

export interface ActiveComputerLeaseView {
  leaseId: string
  windowSlot: number
  windowCount: number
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
  | { action: 'doctor'; refresh?: boolean }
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
  | 'voice'
  | 'lease_prompt'
  | 'executing'
  | 'confirming'
  | 'handoff'
  | 'completed'

export type IslandVoicePhase = 'idle' | 'listening' | 'processing' | 'speaking' | 'error'

export interface IslandVoiceState {
  /** False when Anda is connected but has no speech recognition configured. */
  available: boolean
  phase: IslandVoicePhase
  continuous: boolean
  /** Normalized microphone or playback amplitude in `[0..1]`. */
  level: number
  transcript?: string
  /** Why voice failed or, while listening, what went wrong with the last turn. */
  error?: string
  shortcut?: string
}

export type ComputerPillAccent = 'background' | 'foreground' | 'warning'

export type ComputerPillDock = 'top-center' | 'top-left' | 'top-right' | 'bottom-center'

export type IslandPresentation = 'notch' | 'floating'

// Logical pixels, shared by the window manager and the renderer's content measurement.
export const PILL_LAYOUT = {
  floatingPadY: 24,
  floatingHeader: 54,
  notchPadY: 2,
  notchMinHeight: 48,
  notchClearance: 12
} as const

export type IslandSessionPhase = 'thinking' | 'working' | 'waiting_approval' | 'computer_use'

/** A running session as the daemon reports it, titled like its chat. */
export type IslandSessionItem = Omit<LiveSessionSnapshot, 'phase'> & { phase: IslandSessionPhase }

export interface ComputerPillWindowOption {
  index: number
  appName: string
  title: string
  appId: string
}

/** Only the window picker accepts multiple one-based option indices, in selection order. */
export interface ComputerPillChoice {
  response: number | number[]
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
  voice?: IslandVoiceState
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
  | ({ action: 'resolve_prompt'; promptId: string } & ComputerPillChoice)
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
  | { action: 'voice_toggle'; continuous?: boolean }
  | { action: 'voice_cancel' }
  | { action: 'voice_configure' }
  | { action: 'set_mouse_passthrough'; ignore: boolean }

/** Whether voice mode opens below its header: captions, an error, hands-free or an approval. */
export function voicePanelOpen({
  voice,
  sessions = []
}: Pick<ComputerPillView, 'voice' | 'sessions'>): boolean {
  return Boolean(
    voice?.transcript ||
      voice?.error ||
      voice?.continuous ||
      sessions.some((session) => session.pendingActions?.length)
  )
}

export interface ComputerPillBridge {
  /** Resolves to `false` when an approval or choice did not reach the daemon. */
  invoke(action: ComputerPillAction): Promise<boolean | void>
  onState(listener: (state: ComputerPillView) => void): () => void
}
