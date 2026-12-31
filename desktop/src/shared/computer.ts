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

export interface ComputerDoctorReport {
  available: boolean
  platform: string
  helperPath: string | null
  accessibilityGranted: boolean | null
  screenRecordingGranted: boolean | null
  capabilities?: Record<string, unknown> | null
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
  | 'lease_prompt'
  | 'executing'
  | 'confirming'
  | 'handoff'
  | 'completed'

export type ComputerPillAccent = 'background' | 'foreground' | 'warning'

export type ComputerPillDock = 'top-center' | 'top-left' | 'top-right' | 'bottom-center'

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
  | { action: 'resize'; promptId: string; height: number }
  | { action: 'move_by'; dx: number; dy: number }
  | { action: 'dock'; position: ComputerPillDock }

export interface ComputerPillBridge {
  invoke(action: ComputerPillAction): Promise<void>
  onState(listener: (state: ComputerPillView) => void): () => void
}
