// Client for xolotl's /admin API. The session cookie is HttpOnly; the CSRF
// token from sign-in goes in `x-csrf-token` on every request.

import type { Candidate } from "./policy-models";

let csrfToken: string | null = null;
let onUnauthorized: (() => void) | null = null;

export function setCsrfToken(token: string | null) {
  csrfToken = token;
}

/** Called when a request comes back 401, e.g. the session expired. */
export function setUnauthorizedHandler(fn: (() => void) | null) {
  onUnauthorized = fn;
}

export class ApiError extends Error {
  constructor(
    public status: number,
    message: string,
  ) {
    super(message);
  }
}

export async function api<T>(method: string, path: string, body?: unknown): Promise<T> {
  const headers: Record<string, string> = { accept: "application/json" };
  if (csrfToken) headers["x-csrf-token"] = csrfToken;
  if (body !== undefined) headers["content-type"] = "application/json";
  const resp = await fetch(path, {
    method,
    headers,
    body: body === undefined ? undefined : JSON.stringify(body),
    credentials: "same-origin",
  });
  const text = await resp.text();
  let data: unknown = undefined;
  try {
    data = text ? JSON.parse(text) : undefined;
  } catch {
    data = text;
  }
  if (!resp.ok) {
    const msg =
      (data as { error?: { message?: string } } | undefined)?.error?.message ??
      (typeof data === "string" && data ? data : resp.statusText);
    if (resp.status === 401 && path !== "/admin/session") onUnauthorized?.();
    throw new ApiError(resp.status, msg);
  }
  return data as T;
}

export const get = <T>(path: string) => api<T>("GET", path);
export const post = <T>(path: string, body: unknown = {}) => api<T>("POST", path, body);
export const put = <T>(path: string, body: unknown) => api<T>("PUT", path, body);
export const del = <T>(path: string) => api<T>("DELETE", path);

// ---- types (mirroring the Rust structs)

export type { Candidate };

export type SubProvider = "claude" | "codex" | "grok" | "opencode-go";
export const SUB_PROVIDERS: SubProvider[] = ["claude", "codex", "grok", "opencode-go"];
export const PROVIDER_NAMES: Record<SubProvider, string> = { claude: "Claude", codex: "Codex", grok: "Grok", "opencode-go": "OpenCode Go" };

export interface Session {
  authenticated: boolean;
  csrf_token?: string;
  user?: string;
  configured?: boolean;
}

export interface ReloadResponse {
  policies: number;
  keys: number;
  accounts: number;
  provider_accounts: number;
}

export interface Health {
  ok: boolean;
  error?: string;
  note?: string;
}

export interface LoggedRequest {
  ts: number;
  client_id: string | null;
  provider: string;
  account_id: string | null;
  model: string | null;
  endpoint: string;
  status: number;
  latency_ms: number;
  trace_id: string | null;
}

export interface UnloadedPolicy {
  name: string;
  error: string;
}

export interface Status {
  version: string;
  database: Health;
  vault: Health;
  catalog_refreshed_secs_ago: number | null;
  unsaved_credentials: number;
  /** Stored policies that did not load. Their keys get 401. */
  unloaded_policies: UnloadedPolicy[];
  recent_errors: LoggedRequest[];
  dashboard_url: string | null;
  vault_mount: string;
  vault_prefix: string;
  subscription: { strategy: string; soft_limit_percent: number; session_affinity_secs: number; usage_poll_secs: number };
}

export interface UsageWindow {
  name: string;
  used_percent: number;
  resets_at: number | null;
  window_secs: number | null;
}

export interface AccountUsage {
  account_id: string;
  fetched_at: number;
  windows: UsageWindow[];
  raw?: unknown;
}

export interface Account {
  id: string;
  provider: SubProvider;
  label: string;
  email: string | null;
  external_id: string | null;
  plan: string | null;
  enabled: boolean;
  priority: number;
  /** Exact signed 64-bit value; use this for browser display and editing. */
  priority_decimal: string;
  cooldown_until: number | null;
  cooldown_reason: string | null;
  auth_failed: boolean;
  last_error: string | null;
  last_used_at: number | null;
  created_at: number;
  auth_index: string;
  available: boolean;
  expires_at: number | null;
  unsaved: boolean;
  usage: AccountUsage | null;
}

export interface FlowStart {
  flow_id: string;
  provider: SubProvider;
  url: string;
  user_code?: string;
  needs_code: boolean;
  instructions: string;
}

export type FlowStatus =
  | { status: "pending" }
  | { status: "complete"; account_id: string; email: string | null }
  | { status: "failed"; error: string };

export type Scope = "proxy" | "management" | "mcp" | "egress" | "keys" | "admin";

export interface Policy {
  name: string;
  description?: string;
  providers: string[];
  /** Subscription provider -> the account ids of its pool keys may use; `*` takes every account. No entry: no accounts. */
  accounts?: Record<string, string[]>;
  /** Allow and deny globs, in order; the first that matches decides. They win over `models`. */
  rules?: ({ allow: string } | { deny: string })[];
  /** `provider/model` -> on or off, for models no rule matches. */
  models?: Record<string, boolean>;
  /** Deny models that no rule matches and that have no switch. */
  deny_other_models?: boolean;
  precedence?: string[];
  winners?: Record<string, string>;
  aliases?: Record<string, string | string[]>;
  /** `provider/model` -> the name keys see instead of the plain name. */
  renames?: Record<string, string>;
  scopes: Scope[];
  mcp_servers?: string[];
  allow_tools?: string[];
  deny_tools?: string[];
  /** With the `keys` scope: the policies whose keys its keys may manage. */
  key_policies?: string[];
  limits?: Limits;
}

/** Request and token limits over the sliding minute and day; a missing field is unlimited. */
export interface Allowance {
  requests_per_minute?: number;
  requests_per_day?: number;
  tokens_per_minute?: number;
  tokens_per_day?: number;
}

/** A policy's rate limits and token budgets: of every request, and per provider and account. */
export interface Limits extends Allowance {
  /** Whose consumption counts: each key on its own (default) or all keys of the policy together. */
  per?: "key" | "policy";
  /** Provider name -> limits of the requests sent to it. */
  providers?: Record<string, Allowance>;
  /** Account id -> limits of the requests sent to it. */
  accounts?: Record<string, Allowance>;
}

/** Consumption in the sliding minute and day windows. */
export type Consumption = Required<Allowance>;

export interface PolicyView {
  policy: string;
  /** Allowed subscription pools and their account IDs; null means the read failed. */
  accounts: Record<string, string[]> | null;
  models: { name: string; targets: string[]; endpoints: string[]; translated_endpoints: string[]; alias: boolean }[];
  shared: { model: string; providers: string[]; winner: string }[];
  /** Every model of the allowed providers, allowed or not. */
  catalog: Candidate[];
  mcp_servers: string[];
  /** `server/tool` names the policy allows. */
  tools: string[];
  /** Consumption of all keys of the policy together. */
  usage: Consumption;
  /** The same, per limited provider and per limited account. */
  provider_usage?: Record<string, Consumption>;
  account_usage?: Record<string, Consumption>;
}

/** Saving succeeds even when the server returns advisory warnings. */
export interface SavedPolicy extends Policy {
  warnings?: string[];
}

export interface RevokeResult {
  revoked: string;
  status: "revoked" | "already_revoked" | "absent";
}

export interface KeyInfo {
  client_id: string;
  policy: string;
  name: string;
  description: string;
  vault_path: string;
  created_at: string | null;
  rotated_at: string | null;
  expires_at: string | null;
  disabled: boolean;
  previous_expires_at?: string;
  /** Only in the answer to issuing a key. */
  status?: "created" | "exists";
  /** Only in the key list. */
  usage?: Consumption;
  /** The key's policy limits, when it has any. */
  limits?: Limits;
  /** What the limits are checked against: the key's usage, or the policy's total with `per = "policy"`. */
  limit_usage?: Consumption;
}

/** Every kind of account, as `GET /admin/account-kinds` lists them. */
export type AccountKind = SubProvider | ProviderKind;
export type ProviderKind = "anthropic" | "openai" | "vercel" | "mistral" | "openai-compatible";
export type AddMethod = "device-login" | "browser-login" | "import" | "api-key" | "provider";

export interface AccountKindInfo {
  kind: AccountKind;
  label: string;
  description: string;
  /** `pool`: one of many accounts of a fixed provider. `provider`: a provider of its own, named by the operator. */
  placement: "pool" | "provider";
  /** The provider name of a pool kind. */
  provider: SubProvider | null;
  add: AddMethod[];
  /** Provider kinds: the base URL used when none is given; null means one is required. */
  default_base_url: string | null;
}

/** A provider account: an API-key upstream addressed as `<name>/<model>`. */
export interface ProviderAccount {
  name: string;
  kind: ProviderKind;
  /** `config`: from the config file, read-only here. `vault`: added at runtime. */
  source: "config" | "vault";
  enabled: boolean;
  base_url: string | null;
  no_auth: boolean;
  /** Names of the extra headers sent upstream. */
  headers: string[];
  secret: string;
  has_key: boolean;
  /** Authenticates with workload identity federation (config file only): no key. */
  workload_identity: boolean;
}

/** Whether a provider account can authenticate: a key, workload identity, or none needed. */
export function hasCredential(p: { has_key: boolean; no_auth: boolean; workload_identity?: boolean }): boolean {
  return p.has_key || p.no_auth || p.workload_identity === true;
}

export interface ModelMetadata {
  max_input_tokens: number | null;
  max_output_tokens: number | null;
  input_cost_per_token: number | null;
  output_cost_per_token: number | null;
  cache_read_input_token_cost: number | null;
  cache_creation_input_token_cost: number | null;
  source: string | null;
  fetched_at: number | null;
  age_secs: number | null;
  error: string | null;
}

export interface CatalogRoute {
  metadata?: ModelMetadata;
  provider: string;
  model: string;
  endpoints: string[];
  translated_endpoints: string[];
}

export type GroupBy = "client" | "account" | "provider" | "model";

export interface UsageRow {
  key: string | null;
  requests: number;
  errors: number;
  input_tokens: number;
  output_tokens: number;
  cached_tokens: number;
  api_equivalent_cost?: number | null;
  priced_requests?: number;
}

export interface SessionRow {
  client_id: string;
  session_key: string;
  source: string;
  first_seen: number;
  last_seen: number;
  turns: number;
  current_tokens: number;
  peak_tokens: number;
  prompt_tokens: number;
  cached_tokens: number;
  context_window: number | null;
  provider: string | null;
  model: string | null;
  utilization: number | null;
  peak_utilization: number | null;
  cache_hit_ratio: number | null;
  lock_name: string | null;
  lock_provider: string | null;
  lock_model: string | null;
  lock_account: string | null;
  locked_at: number | null;
  lock_failures: number;
  lock_breaks: number;
  last_break_reason: string | null;
  last_break_at: number | null;
}

export interface ToolUsageRow {
  client_id: string;
  tool: string;
  source: "llm" | "mcp";
  calls: number;
  last_used: number;
}

export interface McpServer {
  name: string;
  url: string;
  description: string;
  /** The global name in code mode. */
  namespace: string;
  secret: string;
  /** Header placeholder fields and whether each is set. */
  secret_fields: Record<string, boolean>;
  connected: boolean;
  server_info: string | null;
  protocol_version: string | null;
  tools: number;
  tools_refreshed_at: number | null;
  last_error: string | null;
  auth: "headers" | "oauth";
  oauth?: McpOAuthStatus;
  /** `config`: from the config file, read-only here. `vault`: added at runtime. */
  source: "config" | "vault";
  definition?: McpServerDefinition;
}

/** The fields of a `[mcp.servers.<name>]` entry. */
export interface McpServerDefinition {
  url: string;
  description?: string;
  headers?: Record<string, string>;
  timeout_secs?: number | null;
  auth?: "headers" | "oauth";
  oauth?: { client_id?: string | null; scopes?: string[]; registration?: McpOAuthRegistration };
}

export type McpOAuthRegistration = "auto" | "dynamic" | "client-metadata-document";

export interface McpOAuthStatus {
  signed_in: boolean;
  signed_in_at: number | null;
  expires_at: number | null;
  refreshable: boolean;
  scopes: string[];
  registration: "pre-registered" | "client-metadata-document" | "dynamic" | null;
  issuer: string | null;
  needs_login: string | null;
  unsaved: boolean;
}

export interface McpLoginStart {
  flow_id: string;
  server: string;
  url: string;
  redirect_uri: string;
  callback: boolean;
  registration: NonNullable<McpOAuthStatus["registration"]>;
}

export type McpLoginStatus = { server: string } & ({ status: "pending" } | { status: "complete" } | { status: "failed"; error: string });

export interface McpTool {
  /** Preserve extension fields returned by the upstream server in the inspector. */
  [key: string]: unknown;
  name: string;
  title?: string;
  description?: string;
  inputSchema: Record<string, unknown>;
  annotations?: { readOnlyHint?: boolean; destructiveHint?: boolean; title?: string };
}

export type McpGroupBy = "server" | "tool" | "client";

export interface McpUsageRow {
  key: string | null;
  calls: number;
  errors: number;
  avg_latency_ms: number;
}

export interface McpCall {
  ts: number;
  client_id: string | null;
  server: string;
  tool: string;
  status: "ok" | "tool_error" | "error" | "cancelled";
  error: string | null;
  latency_ms: number;
  trace_id: string | null;
}

/** Per-provider discovery attempt; failures retain the catalog's cached/static models. */
export type CatalogDiscovery = Record<string, { refreshed_at: number | null; models: number; error: string | null }>;

/** The discovery result returned with an admin action. */
export interface CatalogRefreshResult {
  provider: string;
  models?: number;
  error?: string;
}

/** Latest registry result, independent of model discovery or catalog rows. */
export interface CatalogPricing {
  enabled: boolean;
  attempted_at: number | null;
  fetched_at: number | null;
  age_secs: number | null;
  error: string | null;
}
