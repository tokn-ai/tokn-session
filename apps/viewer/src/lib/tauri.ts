import { invokeHost, listenHost, viewerCapabilities } from "./platform";
import { invoke, listen, type CommandInvoker, type EventSubscriber, type UnlistenFn } from "./transport";
import type {
  ListSessionCreationModelsRequest, SessionCreationModels,
  RelaySettings, RelayStatus, RelayChange,
  AcknowledgeSessionAttentionRequest,
  AcknowledgeSessionAttentionResponse,
  EventPageResponse,
  ListSessionChildrenRequest,
  ListSessionChildrenResponse,
  ListSessionsRequest,
  ListSessionsResponse,
  LoadEventDetailRequest,
  EventDetail,
  LoadEventPageRequest,
  LoadTrajectoryEventPageRequest,
  SessionViewRequest,
  SessionIndexChangedEvent,
  SessionIndexProgress,
  SessionInputStatus,
  SessionInputStatusRequest,
  SessionInputReceiptHandle,
  SessionSubscriptionLoss,
  SessionSubscriptionReconnect,
  SessionSubscriptionRenewal,
  SubmitSessionInputRequest,
  SubmitSessionInputResponse,
  TrajectoryEventPageResponse,
  TranslationStatus,
  TranslateTextRequest,
  TranslateTextResponse,
  DevicePreferencesSnapshot,
  InitializeDevicePreferencesRequest,
  MachinePreferences,
  NativePreferenceUpdate,
  ViewerPreferences,
  RegisteredProject, ProjectWorkspaceSnapshot, RegisterProjectRequest, CreateProjectSessionRequest, SessionCreationOptions,
  ManagedSessionRequest, ManagedSessionSnapshot, ManagedSessionDialogResponse,
  RuntimeInventory, RuntimeRestartRequest, RuntimeRestartResponse,
  RpcRuntimeProfilesSnapshot, SaveRpcRuntimeProfileRequest, DeleteRpcRuntimeProfileRequest,
  RpcRuntimeProfileInput, RpcRuntimeProfileValidation, RpcRuntimeInventory, RpcRuntimeInfo,
  StartRpcRuntimeRequest, CloseRpcRuntimeRequest, CloseRpcRuntimeResponse,
  RpcRuntimeAccess, ToolInventory, InstalledToolRequest,
  SessionModelStatusRequest, SessionModelStatus, ListSessionModelsResponse,
  SessionControlRequest, SetSessionControlRequest, SessionControlStatus, CancelSessionTurnRequest,
  SessionInteractionsResponse, RespondSessionInteractionRequest,
  OpenDashboardWorkspaceRequest, OpenedDashboardWorkspace, WatchDashboardWorkspaceRequest, DashboardWorkspaceSnapshot,
  InspectDashboardWorktreeRequest, DashboardLocalWorktree,
  CancelDashboardReviewReadRequest, InspectDashboardReviewRequest, DashboardReviewDocument, DashboardReviewHistory, DashboardReviewHistoryRequest,
  DashboardReviewActionPreview, DashboardReviewActionReceipt, DashboardReviewActionRequest, DashboardReviewActionTarget,
  DashboardIntegrationCompletion, DashboardIntegrationPreview, DashboardIntegrationRequest, DashboardIntegrationSelection,
  DashboardReviewFeedbackReceipt, DashboardReviewFeedbackStatusRequest, DashboardSendReviewFeedbackRequest,
  DashboardDispatchPreview, DashboardDispatchPreviewRequest, DashboardDispatchRequest, DashboardDispatchStatus,
  DashboardCoordinatorTaskIntent, DashboardCoordinatorTaskReceipt, DashboardCoordinatorTaskStatusRequest, DashboardPrivateCoordinator,
  DashboardCoordinatorStartIntent, DashboardCoordinatorStartPreview, DashboardCoordinatorStartSelection, DashboardCoordinatorStartStatus,
  DashboardCoordinatorConversationRequest, DashboardCoordinatorConversationUpdate, DashboardCoordinatorConversationWatchRequest,
} from "./types";

export function openDashboardWorkspace(request: OpenDashboardWorkspaceRequest): Promise<OpenedDashboardWorkspace> {
  return invokeHost("swarm_open", { request });
}

export function watchDashboardWorkspace(request: WatchDashboardWorkspaceRequest): Promise<DashboardWorkspaceSnapshot | null> {
  return invokeHost("swarm_watch", { request });
}

export function previewDashboardDispatch(request: DashboardDispatchPreviewRequest): Promise<DashboardDispatchPreview> {
  return invokeHost("swarm_preview_dispatch", { request });
}

export function confirmDashboardDispatch(request: DashboardDispatchRequest): Promise<DashboardDispatchStatus> {
  return invokeHost("swarm_confirm_dispatch", { request });
}

export function getDashboardDispatchStatus(request: DashboardDispatchRequest): Promise<DashboardDispatchStatus> {
  return invokeHost("swarm_dispatch_status", { request });
}

export function readDashboardPrivateCoordinator(connection_id: string): Promise<DashboardPrivateCoordinator | null> {
  return invokeHost("swarm_private_coordinator", { request: { connection_id } });
}

export async function observeDashboardCoordinatorConversation(request: DashboardCoordinatorConversationWatchRequest,
  on_update: (update: DashboardCoordinatorConversationUpdate) => void,
): Promise<void> {
  const { Channel } = await import("@tauri-apps/api/core");
  const updates = new Channel<DashboardCoordinatorConversationUpdate>(on_update);
  await invokeHost("swarm_observe_coordinator_conversation", { request, updates });
}

export function cancelDashboardCoordinatorConversationObservation(
  request: Pick<DashboardCoordinatorConversationWatchRequest, "connection_id" | "watch_id">,
): Promise<void> {
  return invokeHost("swarm_cancel_coordinator_conversation_observation", { request });
}

export function readDashboardCoordinatorInteractions(request: DashboardCoordinatorConversationRequest): Promise<SessionInteractionsResponse> {
  return invokeHost("swarm_coordinator_interactions", { request });
}

export function respondDashboardCoordinatorInteraction(scope: DashboardCoordinatorConversationRequest,
  { request_id, runtime_id, instance_id, interaction_id, response }: RespondSessionInteractionRequest,
): Promise<SubmitSessionInputResponse> {
  return invokeHost("swarm_respond_coordinator_interaction", {
    request: { ...scope, request_id, runtime_id, instance_id, interaction_id, response },
  });
}

export function previewDashboardCoordinatorStart(connection_id: string, selection: DashboardCoordinatorStartSelection): Promise<DashboardCoordinatorStartPreview> {
  return invokeHost("swarm_preview_coordinator_start", { request: { connection_id, selection } });
}

export function confirmDashboardCoordinatorStart(connection_id: string, start_request: DashboardCoordinatorStartIntent): Promise<DashboardCoordinatorStartStatus> {
  return invokeHost("swarm_confirm_coordinator_start", { request: { connection_id, start_request } });
}

export function getDashboardCoordinatorStartStatus(connection_id: string, request_id: string): Promise<DashboardCoordinatorStartStatus | null> {
  return invokeHost("swarm_coordinator_start_status", { request: { connection_id, request_id } });
}

export function sendDashboardCoordinatorTask(connection_id: string, task_request: DashboardCoordinatorTaskIntent): Promise<DashboardCoordinatorTaskReceipt> {
  return invokeHost("swarm_send_coordinator_task", { request: { connection_id, task_request } });
}

export function getDashboardCoordinatorTaskStatus(request: DashboardCoordinatorTaskStatusRequest): Promise<DashboardCoordinatorTaskReceipt | null> {
  return invokeHost("swarm_coordinator_task_status", { request });
}

export function inspectDashboardWorktree(request: InspectDashboardWorktreeRequest): Promise<DashboardLocalWorktree> {
  return invokeHost("swarm_inspect_worktree", { request });
}

export function readDashboardReviewHistory(request: DashboardReviewHistoryRequest): Promise<DashboardReviewHistory> {
  return invokeHost("swarm_review_history", { request });
}

export function previewDashboardIntegrationCompletion(connection_id: string, selection: DashboardIntegrationSelection): Promise<DashboardIntegrationPreview> {
  return invokeHost("swarm_preview_integration_completion", { request: { connection_id, selection } });
}

export function confirmDashboardIntegrationCompletion(connection_id: string, completion_request: DashboardIntegrationRequest): Promise<DashboardIntegrationCompletion> {
  return invokeHost("swarm_confirm_integration_completion", { request: { connection_id, completion_request } });
}

export function getDashboardIntegrationCompletionStatus(connection_id: string, selection: DashboardIntegrationSelection): Promise<DashboardIntegrationCompletion | null> {
  return invokeHost("swarm_integration_completion_status", { request: { connection_id, selection } });
}

export function previewDashboardReviewAction(connection_id: string, target: DashboardReviewActionTarget): Promise<DashboardReviewActionPreview> {
  return invokeHost("swarm_preview_review_action", { request: { connection_id, ...target } });
}

export function confirmDashboardReviewAction(connection_id: string, action_request: DashboardReviewActionRequest): Promise<DashboardReviewActionReceipt> {
  return invokeHost("swarm_confirm_review_action", { request: { connection_id, action_request } });
}

export function getDashboardReviewActionStatus(connection_id: string,
  action_request: DashboardReviewActionTarget & { request_id?: string },
): Promise<DashboardReviewActionReceipt | null> {
  return invokeHost("swarm_review_action_status", { request: { connection_id, action_request } });
}

export function inspectDashboardReview(request: InspectDashboardReviewRequest): Promise<DashboardReviewDocument> {
  return invokeHost("swarm_inspect_review", { request });
}

export function cancelDashboardReviewRead(request: CancelDashboardReviewReadRequest): Promise<void> {
  return invokeHost("swarm_cancel_review_read", { request });
}

export function sendDashboardReviewFeedback(request: DashboardSendReviewFeedbackRequest): Promise<DashboardReviewFeedbackReceipt> {
  return invokeHost("swarm_send_review_feedback", { request });
}

export function getDashboardReviewFeedbackStatus(request: DashboardReviewFeedbackStatusRequest): Promise<DashboardReviewFeedbackReceipt | null> {
  return invokeHost("swarm_review_feedback_status", { request });
}

export function closeDashboardWorkspace(connection_id: string): Promise<void> {
  return invokeHost("swarm_close", { request: { connection_id } });
}

export function getRpcRuntimeProfiles(send: CommandInvoker = invoke): Promise<RpcRuntimeProfilesSnapshot> {
  return send("get_rpc_runtime_profiles");
}
export function saveRpcRuntimeProfile(request: SaveRpcRuntimeProfileRequest, send: CommandInvoker = invoke): Promise<RpcRuntimeProfilesSnapshot> {
  return send("save_rpc_runtime_profile", { request });
}
export function deleteRpcRuntimeProfile(request: DeleteRpcRuntimeProfileRequest, send: CommandInvoker = invoke): Promise<RpcRuntimeProfilesSnapshot> {
  return send("delete_rpc_runtime_profile", { request });
}
export function validateRpcRuntimeProfile(request: RpcRuntimeProfileInput, send: CommandInvoker = invoke): Promise<RpcRuntimeProfileValidation> {
  return send("validate_rpc_runtime_profile", { request });
}
export function listRpcRuntimes(send: CommandInvoker = invoke): Promise<RpcRuntimeInventory> {
  return send("list_rpc_runtimes");
}
export function startRpcRuntime(request: StartRpcRuntimeRequest, send: CommandInvoker = invoke): Promise<RpcRuntimeInfo> {
  return send("start_rpc_runtime", { request });
}
export function closeRpcRuntime(request: CloseRpcRuntimeRequest, send: CommandInvoker = invoke): Promise<CloseRpcRuntimeResponse> {
  return send("close_rpc_runtime", { request });
}
export function restartRpcSessionWorker(request: RuntimeRestartRequest, send: CommandInvoker = invoke): Promise<RuntimeRestartResponse> {
  return send("restart_rpc_session_worker", { request });
}
export function getRpcRuntimeAccess(): Promise<RpcRuntimeAccess> {
  return viewerRuntimeCommand("get_rpc_runtime_access");
}
export function setRpcRuntimeAccess(request: { enabled: boolean }): Promise<RpcRuntimeAccess> {
  return viewerRuntimeCommand("set_rpc_runtime_access", { request });
}

export function getToolInventory(): Promise<ToolInventory> {
  return viewerRuntimeCommand("get_tool_inventory");
}
export function installTool(request: { tool: string }): Promise<void> {
  return viewerRuntimeCommand("install_tool", { request });
}
export function updateTool(request: InstalledToolRequest): Promise<void> {
  return viewerRuntimeCommand("update_tool", { request });
}
export function removeTool(request: InstalledToolRequest): Promise<void> {
  return viewerRuntimeCommand("remove_tool", { request });
}

export function listRegisteredProjects(send: CommandInvoker = invoke): Promise<ProjectWorkspaceSnapshot> {
  return send("list_registered_projects");
}
export function registerProject(request: RegisterProjectRequest, send: CommandInvoker = invoke): Promise<RegisteredProject> {
  return send("register_project", { request });
}
export function getSessionCreationOptions(project_id: string, send: CommandInvoker = invoke): Promise<SessionCreationOptions> {
  return send("get_session_creation_options", { request: { project_id } });
}
export function listSessionCreationModels(request: ListSessionCreationModelsRequest, send: CommandInvoker = invoke): Promise<SessionCreationModels> {
  return send("list_session_creation_models", { request });
}
export function createProjectSession(request: CreateProjectSessionRequest, send: CommandInvoker = invoke): Promise<ManagedSessionSnapshot> {
  return send("create_project_session", { request });
}
export function getManagedSession(request: ManagedSessionRequest, send: CommandInvoker = invoke): Promise<ManagedSessionSnapshot | null> {
  return send("get_managed_session", { request });
}
export function stopManagedSession(request: ManagedSessionRequest, send: CommandInvoker = invoke): Promise<ManagedSessionSnapshot> {
  return send("stop_managed_session", { request });
}
export function resumeManagedSession(request: ManagedSessionRequest, send: CommandInvoker = invoke): Promise<ManagedSessionSnapshot> {
  return send("resume_managed_session", { request });
}
export function respondManagedSessionDialog(request: ManagedSessionDialogResponse, send: CommandInvoker = invoke): Promise<ManagedSessionSnapshot> {
  return send("respond_managed_session_dialog", { request });
}
export function listenForManagedSessionChanges(handler: (snapshot: ManagedSessionSnapshot) => void, subscribe: EventSubscriber = listen): Promise<UnlistenFn> {
  return subscribe<ManagedSessionSnapshot>("managed-session-changed", (event) => handler(event.payload));
}

export function getSessionInputStatus(request: SessionInputStatusRequest, send: CommandInvoker = invoke): Promise<SessionInputStatus> {
  return send<SessionInputStatus>("get_session_input_status", { request });
}

export function getSessionControl(request: SessionControlRequest, send: CommandInvoker = invoke): Promise<SessionControlStatus> {
  return send("get_session_control", { request });
}
export function setSessionControl(request: SetSessionControlRequest, send: CommandInvoker = invoke): Promise<SessionControlStatus> {
  return send("set_session_control", { request });
}
export function cancelSessionTurn(request: CancelSessionTurnRequest, send: CommandInvoker = invoke): Promise<SubmitSessionInputResponse> {
  return send("cancel_session_turn", { request });
}

export function listSessionInteractions(request: SessionControlRequest, send: CommandInvoker = invoke): Promise<SessionInteractionsResponse> {
  return send("list_session_interactions", { request });
}
export function respondSessionInteraction(request: RespondSessionInteractionRequest, send: CommandInvoker = invoke): Promise<SubmitSessionInputResponse> {
  return send("respond_session_interaction", { request });
}

export function getSessionModelStatus(request: SessionModelStatusRequest, send: CommandInvoker = invoke): Promise<SessionModelStatus> {
  return send("get_session_model_status", { request });
}
export function listSessionModels(request: SessionModelStatusRequest, send: CommandInvoker = invoke): Promise<ListSessionModelsResponse> {
  return send("list_session_models", { request });
}

/** Prepare this device's viewer independently of the selected remote transport. */
export async function initializeLocalViewer(): Promise<void> {
  if (!viewerCapabilities().local_machine) throw new Error("This machine is available in the desktop app.");
  await invokeHost<void>("initialize_local_viewer");
}

/** Viewer services describe this device, including its daemon reader and Desktop hosting. */
async function viewerRuntimeCommand<T>(command: string, payload?: Record<string, unknown>): Promise<T> {
  if (!viewerCapabilities().runtime_management) throw new Error("Runtime management is available in the desktop app.");
  return invokeHost<T>(command, payload);
}
export function listViewerRuntimes(): Promise<RuntimeInventory> {
  return viewerRuntimeCommand("list_viewer_runtimes");
}
export function restartViewerRuntime(request: RuntimeRestartRequest): Promise<RuntimeRestartResponse> {
  return viewerRuntimeCommand("restart_viewer_runtime", { request });
}
export async function listenForViewerRuntimeChanges(handler: () => void): Promise<UnlistenFn> {
  if (!viewerCapabilities().runtime_management) throw new Error("Runtime management is available in the desktop app.");
  return listenHost("viewer-runtimes-changed", handler);
}

async function nativeDeviceCommand<T>(command: string, payload: Record<string, unknown>): Promise<T> {
  if (!viewerCapabilities().device_preferences) throw new Error("Device preferences are available in the app.");
  return invokeHost<T>(command, payload);
}

export function initializeDevicePreferences(request: InitializeDevicePreferencesRequest): Promise<DevicePreferencesSnapshot> {
  return nativeDeviceCommand("initialize_device_preferences", { request });
}

export function writeViewerPreferences(preferences: ViewerPreferences, write_id: string): Promise<NativePreferenceUpdate<ViewerPreferences>> {
  return nativeDeviceCommand("write_viewer_preferences", { preferences, write_id });
}

export function writeMachinePreferences(preferences: MachinePreferences, write_id: string): Promise<NativePreferenceUpdate<MachinePreferences>> {
  return nativeDeviceCommand("write_machine_preferences", { preferences, write_id });
}

async function nativeDeviceListener<T>(name: string, handler: (preferences: T) => void): Promise<UnlistenFn> {
  if (!viewerCapabilities().device_preferences) throw new Error("Device preferences are available in the app.");
  return listenHost<T>(name, (event) => handler(event.payload));
}

export function listenForViewerPreferences(handler: (preferences: NativePreferenceUpdate<ViewerPreferences>) => void): Promise<UnlistenFn> {
  return nativeDeviceListener("viewer-preferences-changed", handler);
}

export function listenForMachinePreferences(handler: (preferences: NativePreferenceUpdate<MachinePreferences>) => void): Promise<UnlistenFn> {
  return nativeDeviceListener("machine-preferences-changed", handler);
}

export function submitSessionInput(request: SubmitSessionInputRequest, send: CommandInvoker = invoke): Promise<SubmitSessionInputResponse> {
  return send<SubmitSessionInputResponse>("submit_session_input", { request });
}

export function prepareSessionInputReceipt(request: SubmitSessionInputRequest, send: CommandInvoker = invoke): Promise<SessionInputReceiptHandle> {
  return send("prepare_session_input_receipt", { request });
}

export function lookupSessionInputReceipt(request: SessionInputReceiptHandle, send: CommandInvoker = invoke): Promise<SubmitSessionInputResponse> {
  return send("lookup_session_input_receipt", { request });
}

export function getTranslationStatus(): Promise<TranslationStatus> {
  return localTranslation<TranslationStatus>("get_translation_status");
}

export function translateText(request: TranslateTextRequest): Promise<TranslateTextResponse> {
  return localTranslation<TranslateTextResponse>("translate_text", { request });
}

export function cancelTranslation(requestId: string): Promise<void> {
  return localTranslation<void>("cancel_translation", { request_id: requestId });
}

export async function openTranslationSettings(): Promise<void> {
  if (!viewerCapabilities().native_translation) throw new Error("Translation Settings are available in the macOS desktop app.");
  await invokeHost<void>("open_translation_settings");
}

async function localTranslation<T>(command: string, payload?: Record<string, unknown>): Promise<T> {
  // Translation belongs to the viewing device even when session data is remote.
  if (viewerCapabilities().native_translation) return invokeHost<T>(command, payload);
  if (viewerCapabilities().native_hub) throw new Error("Native translation is unavailable in this host.");
  return invoke<T>(command,payload);
}

export function getRelayStatus(): Promise<RelayStatus> {
  return invoke<RelayStatus>("get_relay_status");
}
export function configureRelay(settings: RelaySettings, send: CommandInvoker = invoke): Promise<RelayStatus> {
  return send<RelayStatus>("configure_relay", { settings });
}
export function getMachineSettings(send: CommandInvoker = invoke): Promise<import("./types").MachineSettingsSnapshot> {
  return send("get_machine_settings");
}
export function listenForRelayStatus(handler: (status: RelayStatus) => void, subscribe: EventSubscriber = listen): Promise<UnlistenFn> {
  return subscribe<RelayStatus>("relay-status", (event) => handler(event.payload));
}
export function listenForRelayChanges(handler: (change: RelayChange) => void, subscribe: EventSubscriber = listen): Promise<UnlistenFn> {
  return subscribe<RelayChange>("relay-changed", (event) => handler(event.payload));
}

/** Browser SSE reconnects require fresh state snapshots; desktop events stay live. */
export function listenForTransportReconnect(handler: (scope?: SessionSubscriptionReconnect) => void, subscribe: EventSubscriber = listen): Promise<UnlistenFn> {
  return subscribe<SessionSubscriptionReconnect>("transport-reconnected", (event) => handler(event.payload));
}

export function openSessionList(request: import("./types").OpenSessionListRequest, send: CommandInvoker = invoke): Promise<import("./types").SessionListUpdate> {
  return send("open_session_list", { request });
}

export function listSessions(request: ListSessionsRequest, send: CommandInvoker = invoke): Promise<ListSessionsResponse> {
  return send<ListSessionsResponse>("list_sessions", { request });
}

export function listSessionChildren(
  request: ListSessionChildrenRequest,
  send: CommandInvoker = invoke,
): Promise<ListSessionChildrenResponse> {
  return send<ListSessionChildrenResponse>("list_session_children", { request });
}

export function updateSessionView(request: SessionViewRequest, send: CommandInvoker = invoke): Promise<void> {
  return send<void>("update_session_view", { request });
}

export function loadEventPage(request: LoadEventPageRequest, send: CommandInvoker = invoke): Promise<EventPageResponse> {
  return send<EventPageResponse>("load_event_page", { request });
}

export function loadTrajectoryEventPage(
  request: LoadTrajectoryEventPageRequest,
  send: CommandInvoker = invoke,
): Promise<TrajectoryEventPageResponse> {
  return send<TrajectoryEventPageResponse>("load_trajectory_event_page", { request });
}

export function loadEventDetail(request: LoadEventDetailRequest, send: CommandInvoker = invoke): Promise<EventDetail> {
  return send<EventDetail>("load_event_detail", { request });
}

/**
 * Advances the local seen cursor only through the attention revision that was
 * included in an event page the UI actually accepted.
 */
export function acknowledgeSessionAttention(
  request: AcknowledgeSessionAttentionRequest,
  send: CommandInvoker = invoke,
): Promise<AcknowledgeSessionAttentionResponse> {
  return send<AcknowledgeSessionAttentionResponse>("acknowledge_session_attention", { request });
}

/**
 * The backend emits this after committing a background index refresh. Keeping
 * the subscription here makes the React state hook testable without exposing
 * Tauri event details throughout the UI.
 */
export function listenForSessionIndexChanges(
  handler: (change: SessionIndexChangedEvent) => void,
  subscribe: EventSubscriber = listen,
): Promise<UnlistenFn> {
  return subscribe<SessionIndexChangedEvent>("session-index-changed", (event) => handler(event.payload));
}

/**
 * Reads the lightweight in-memory operational state for the background index
 * scheduler. It never reads a provider session body.
 */
export function getSessionIndexProgress(send: CommandInvoker = invoke): Promise<SessionIndexProgress> {
  return send<SessionIndexProgress>("get_session_index_progress");
}

/**
 * Requests an immediate scheduler wake and returns the progress state after it
 * was queued. A later event can still supersede this response.
 */
export function retrySessionIndex(send: CommandInvoker = invoke): Promise<SessionIndexProgress> {
  return send<SessionIndexProgress>("retry_session_index");
}

/**
 * This subscription is deliberately separate from the sidebar change signal:
 * it reports scheduler progress even when no durable catalog transaction has
 * happened yet.
 */
export function listenForSessionIndexProgress(
  handler: (progress: SessionIndexProgress) => void,
  subscribe: EventSubscriber = listen,
): Promise<UnlistenFn> {
  return subscribe<SessionIndexProgress>("session-index-progress", (event) => handler(event.payload));
}

/** The host installs live interest and returns the snapshot or catch-up in one operation. */
export function openSession(request: import("./types").OpenSessionRequest, send: CommandInvoker = invoke): Promise<import("./types").SessionUpdate> {
  return send("open_session", { request });
}
export async function releaseSession({ session_key, subscription_id }: import("./types").ReleaseSessionRequest, send: CommandInvoker = invoke): Promise<void> {
  await send("release_session", { request: { session_key, subscription_id } });
}
export function loadToolDetails(request: LoadEventDetailRequest, send: CommandInvoker = invoke): Promise<EventDetail> {
  return send("load_session_details", { request: { kind: "tool", request } });
}
export function inspectSessionEvent(request: LoadEventDetailRequest, send: CommandInvoker = invoke): Promise<EventDetail> {
  return send("inspect_session_event", { request });
}
export function renewSessionSubscriptions(ids: string[], send: CommandInvoker = invoke): Promise<SessionSubscriptionRenewal> {
  return send("renew_session_subscriptions", { ids });
}

export function listenForSubscriptionLoss(handler: (loss: SessionSubscriptionLoss) => void, subscribe: EventSubscriber = listen): Promise<UnlistenFn> {
  return subscribe<SessionSubscriptionLoss>("session-subscriptions-lost", (event) => handler(event.payload));
}

export function listenForSessionUpdates(handler: (update: import("./types").SessionUpdate) => void, subscribe: EventSubscriber = listen): Promise<UnlistenFn> {
  return subscribe<import("./types").SessionUpdate>("session-updated", (event) => handler(event.payload));
}

export function listenForSessionNotifications(handler: (notification: import("./types").SessionNotification) => void, subscribe: EventSubscriber = listen): Promise<UnlistenFn> {
  return subscribe<import("./types").SessionNotification>("session-notification", (event) => handler(event.payload));
}

export function subscribeBackgroundUpdates(request: import("./types").BackgroundUpdatesRequest, send: CommandInvoker = invoke): Promise<import("./types").BackgroundUpdatesSubscription> {
  return send<import("./types").BackgroundUpdatesSubscription>("subscribe_background_updates", { request });
}
export function renewBackgroundSubscriptions(ids: string[], send: CommandInvoker = invoke): Promise<void> {
  return send<void>("renew_background_subscriptions", { ids });
}
export function listenForBackgroundUpdates(handler: (update: import("./types").BackgroundSessionUpdate) => void, subscribe: EventSubscriber = listen): Promise<UnlistenFn> {
  return subscribe<import("./types").BackgroundSessionUpdate>("background-session-updated", (event) => handler(event.payload));
}

// Hosting belongs to this app, independent of the currently selected machine.
async function localHostCommand<T>(command: string, payload?: Record<string, unknown>): Promise<T> {
  if (!viewerCapabilities().hosting) throw new Error("Host setup is available in the desktop app.");
  return invokeHost<T>(command, payload);
}
export function getLocalHostStatus(): Promise<import("./types").LocalHostStatus> {
  return localHostCommand("local_host_status");
}
export function startLocalHost(request: import("./types").StartLocalHostRequest): Promise<import("./types").LocalHostStatus> {
  return localHostCommand("local_host_start", { request });
}
export function stopLocalHost(): Promise<import("./types").LocalHostStatus> {
  return localHostCommand("local_host_stop");
}
export function renameLocalHost(request: import("./types").RenameLocalHostRequest): Promise<import("./types").LocalHostStatus> {
  return localHostCommand("local_host_rename", { request });
}
export function openLocalHostLogin(): Promise<void> {
  return localHostCommand("local_host_open_login");
}
export function stopExternalLocalHost(): Promise<import("./types").LocalHostStatus> {
  return localHostCommand("local_host_stop_external");
}
export function removeExternalLocalHost(): Promise<import("./types").LocalHostStatus> {
  return localHostCommand("local_host_remove_external");
}
export function getLocalHostPairing(): Promise<import("./types").LocalHostPairing> {
  return localHostCommand("local_host_pairing");
}
export async function listenForLocalHostStatus(handler: (status: import("./types").LocalHostStatus) => void): Promise<UnlistenFn> {
  if (!viewerCapabilities().hosting) throw new Error("Host setup is available in the desktop app.");
  return listenHost<import("./types").LocalHostStatus>("local-host-status", (event) => handler(event.payload));
}

export function getSessionQuestionStatus(request: import("./types").SessionQuestionStatusRequest, send: CommandInvoker = invoke): Promise<import("./types").SessionQuestionStatus> {
  return send("get_session_question_status", { request });
}
export function submitSessionQuestionAnswers(request: import("./types").SubmitSessionQuestionAnswersRequest, send: CommandInvoker = invoke): Promise<SubmitSessionInputResponse> {
  return send("submit_session_question_answers", { request });
}

export function loadSessionImage(request: import("./types").LoadSessionImageRequest, send: CommandInvoker = invoke): Promise<import("./types").LoadSessionImageResponse> {
  return send("load_session_image", { request });
}
export function uploadImageChunk(request: import("./types").UploadImageChunkRequest, send: CommandInvoker = invoke): Promise<import("./types").UploadImageChunkResponse> {
  return send("upload_image_chunk", { request });
}
export function releaseImageUpload(request: import("./types").ReleaseImageUploadRequest,
  send: (command: string, payload?: Record<string, unknown>) => Promise<unknown> = invoke): Promise<void> {
  return send("release_image_upload", { request }).then(() => {});
}
