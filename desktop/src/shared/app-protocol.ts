// Generated from engine/app_protocol.rs. Run ANDA_EXPORT_PROTOCOL=1 RUST_MIN_STACK=16777216 cargo test -p anda_bot desktop_protocol_types --bin anda.
export type SubmissionState = "accepted" | "completed" | "failed" | "unknown";
export type SubmissionReceipt = { requestId: string, source: string, state: SubmissionState, result?: unknown, error?: string, };
export type AppCapabilities = { stateInvalidation: boolean, submissionReceipts: boolean, computerUseV1: boolean, };
export type AppInitialize = { protocolVersion: number, instanceId: string, capabilities: AppCapabilities, };
export type StateChanged = { instanceId: string, revision: string, };
export type ComputerWindowSelection = { windowId: string, appId: string, appName: string, title: string, pid: number, processStartMs: number, };
export type LeaseScope = "observe_only" | "background_edit" | "interactive_input";
export type ModalityGrant = "ax_only" | "ax_and_local_ocr" | "ax_ocr_and_vision";
export type ComputerGrantSubmit = { grantId: string, target: string, windows: Array<ComputerWindowSelection>, scope: LeaseScope, modality: ModalityGrant, localOnly: boolean, };
export type AppSubmit = { requestId: string, input: unknown, computerGrant?: ComputerGrantSubmit, };
export type SubmissionRead = { source: string, requestId: string, };
