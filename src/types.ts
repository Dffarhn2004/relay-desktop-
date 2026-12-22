/** "hybrid" is shown as Code. */
export type WorkspaceMode = "hybrid" | "chat" | "design";
export type AgentMode = "ask" | "plan" | "agent";
export type ProviderId = "codex" | "claude" | "cursor";
export type QueueKind = "implementation" | "code_review" | "ui_review" | "security_review" | "design" | "custom";
export type QueueStatus =
  | "queued"
  | "awaiting_approval"
  | "ready"
  | "approved"
  | "cancelled"
  | "blocked"
  | "running"
  | "done"
  | "paused"
  | "waiting";

export interface Project {
  id: string;
  name: string;
  path: string;
  createdAt?: number | string;
  lastOpenedAt?: number | string;
}

export interface FileEntry {
  path: string;
  name: string;
  kind: "file" | "directory";
  depth?: number;
  size?: number;
  children?: FileEntry[];
}

export interface QueueItem {
  id: string;
  projectId: string;
  title: string;
  prompt: string;
  kind: QueueKind;
  provider: ProviderId;
  mode: AgentMode;
  status: QueueStatus;
  createdAt?: number | string;
  updatedAt?: number | string;
  approvedAt?: number | string | null;
  requiresApproval?: boolean;
  reviewBatchMember?: boolean;
  linkedReviewCount?: number;
  hasRetry?: boolean;
}

export interface ProviderStatus {
  id: ProviderId;
  label: string;
  installed: boolean;
  executableName: string;
  installHint?: string | null;
  authentication?: string | null;
}

export interface IntegrationStatus {
  id?: string;
  installed: boolean;
  executableName?: string | null;
  handshakeVerified: boolean;
  connected: boolean;
  message?: string;
}

export interface FigCraftMcpTool {
  name: string;
  description?: string;
  inputSchema?: Record<string, unknown>;
  schemaTruncated?: boolean;
}

export interface FigCraftToolsResponse {
  handshakeVerified: boolean;
  connected: boolean;
  tools: FigCraftMcpTool[];
  truncated: boolean;
  message?: string;
}

export interface FigCraftToolResult {
  content?: Array<{
    type?: string;
    text?: string;
    data?: string;
    mimeType?: string;
    uri?: string;
    name?: string;
    resource?: {
      uri?: string;
      mimeType?: string;
      text?: string;
      blob?: string;
    };
  }>;
  isError?: boolean;
  structuredContent?: Record<string, unknown>;
}

export interface MemoryBundle {
  global: string;
  project?: string | null;
}

export interface AppSettings {
  activeProjectId: string | null;
  workspaceMode: WorkspaceMode;
  selectedProvider: ProviderId;
  agentMode: AgentMode;
  figcraftExecutable?: string | null;
}

export interface FigCraftRoots {
  readRoot: string;
  writeRoot: string;
  valid?: boolean;
  message?: string;
}

export interface SearchMatch {
  path: string;
  lineNumber: number;
  preview: string;
}

export interface SearchResult {
  matches: SearchMatch[];
  scannedFiles: number;
  scannedBytes: number;
  truncated: boolean;
}

export interface GitStatus {
  isRepository: boolean;
  branch: string;
  changes: Array<{ code: string; path: string }>;
}

export type AgentEventKind =
  | "message_delta"
  | "tool"
  | "plan"
  | "permission_request"
  | "status"
  | "complete"
  | "error";

export interface AgentPermissionOption {
  optionId: string;
  label: string;
  description?: string;
}

export interface AgentRun {
  runId: string;
  sessionId: string;
  itemId: string;
  projectId: string;
  provider: ProviderId;
  mode: AgentMode;
  status: "running" | "completed" | "error" | "cancelled";
}

export interface AgentEvent {
  runId: string;
  itemId: string;
  kind: AgentEventKind;
  text?: string;
  toolName?: string;
  toolCallId?: string;
  state?: string;
  requestId?: string;
  options?: AgentPermissionOption[];
  toolKind?: string;
  title?: string;
  rawInput?: unknown;
  requiresWrite?: boolean;
}

export interface AgentRunSession {
  run: AgentRun;
  status: string;
  events: AgentEvent[];
}

export interface ConversationMessage {
  id: string;
  projectId: string;
  provider: ProviderId;
  role: "user" | "assistant";
  itemId: string;
  content: string;
  createdAt: string;
  status: QueueStatus;
}

export type InvokeFn = <T>(command: string, args?: Record<string, unknown>) => Promise<T>;
