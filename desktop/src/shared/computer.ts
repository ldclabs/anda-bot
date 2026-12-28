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
