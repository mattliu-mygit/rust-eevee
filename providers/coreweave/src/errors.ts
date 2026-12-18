// The contract's error kinds, and how a failure from CoreWeave's SDK maps onto them.
//
// This file reads SDK errors by their fields (`code`, `reason`, `retryDelayMs`, ...) rather than
// importing their classes, so only `sdk.ts` imports `@coreweave/cwsandbox`.

export type Kind =
  | "command_timeout"
  | "no_response"
  | "quota"
  | "auth"
  | "not_found"
  | "unsupported"
  | "invalid"
  | "provider";

/** The most one `put` or `get` tar may hold, decoded: 64 MiB. */
export const MAX_TAR_BYTES = 64 * 1024 * 1024;

/** A refusal this provider makes itself, with the contract kind it answers. */
export class ContractError extends Error {
  readonly kind: Kind;
  readonly retryAfterSeconds: number | undefined;

  constructor(kind: Kind, message: string, retryAfterSeconds?: number) {
    super(message);
    this.name = "ContractError";
    this.kind = kind;
    this.retryAfterSeconds = retryAfterSeconds;
  }
}

export interface Mapped {
  kind: Kind;
  message: string;
  retry_after_seconds?: number;
}

/** The fields an SDK error may carry; every one is optional. */
interface Fields {
  code?: unknown;
  reason?: unknown;
  retryDelayMs?: unknown;
  transportCode?: unknown;
  streamCode?: unknown;
  fieldViolations?: unknown;
}

/** CoreWeave's reason for a snapshot it failed to move to storage. */
const SNAPSHOT_TRANSPORT_FAILED = "CWSANDBOX_FSS_TRANSPORT_FAILED";
/** When to try a snapshot CoreWeave failed to move again; CoreWeave gives no hint. */
export const SNAPSHOT_RETRY_SECONDS = 60;

const NO_RESPONSE_CODES = new Set(["timeout_error", "unavailable", "terminal_state_unavailable"]);
const NO_RESPONSE_TRANSPORT = new Set(["UNAVAILABLE", "DEADLINE_EXCEEDED", "CANCELLED", "ABORTED", 503, 504]);
const NETWORK_CODES = new Set(["ECONNRESET", "ECONNREFUSED", "ETIMEDOUT", "EPIPE", "ENOTFOUND", "EAI_AGAIN"]);
const INVALID_TRANSPORT = new Set(["INVALID_ARGUMENT", "OUT_OF_RANGE", 400]);

/**
 * The contract kind, message, and retry hint for any failure. The message is only the error's own
 * `message` (and a field violation's field and description), never what it carries beside it, such
 * as its `cause` or `metadata`, which might echo a request.
 */
export function toKind(error: unknown): Mapped {
  if (error instanceof ContractError) {
    return withRetry({ kind: error.kind, message: error.message }, error.retryAfterSeconds);
  }
  if (typeof error !== "object" || error === null) {
    return { kind: "provider", message: String(error) };
  }
  const fields = error as Fields;
  const message = error instanceof Error ? error.message : String(error);
  const code = typeof fields.code === "string" ? fields.code : undefined;
  const reason = typeof fields.reason === "string" ? fields.reason : "";
  const transport = fields.transportCode;
  const retry =
    typeof fields.retryDelayMs === "number" && fields.retryDelayMs >= 0
      ? Math.ceil(fields.retryDelayMs / 1000)
      : undefined;

  if (
    code === "resource_exhausted" ||
    /QUOTA_EXCEEDED|CAPACITY_EXHAUSTED|RUNNER_OVERLOADED/.test(reason) ||
    transport === 429 ||
    transport === "RESOURCE_EXHAUSTED"
  ) {
    return withRetry({ kind: "quota", message }, retry);
  }
  if (reason === SNAPSHOT_TRANSPORT_FAILED) {
    return { kind: "provider", message, retry_after_seconds: SNAPSHOT_RETRY_SECONDS };
  }
  if (code === "authentication_error" || transport === "UNAUTHENTICATED" || transport === "PERMISSION_DENIED") {
    return { kind: "auth", message };
  }
  if (reason === "CWSANDBOX_COMMAND_TIMEOUT") {
    return { kind: "command_timeout", message };
  }
  if (
    code === "not_found" ||
    code === "sandbox_terminated" ||
    reason.endsWith("_NOT_FOUND") ||
    reason === "CWSANDBOX_SANDBOX_NOT_RUNNING"
  ) {
    return { kind: "not_found", message };
  }
  if (
    (code !== undefined && NO_RESPONSE_CODES.has(code)) ||
    (code !== undefined && NETWORK_CODES.has(code)) ||
    (code === "execution_error" && typeof fields.streamCode === "string") ||
    NO_RESPONSE_TRANSPORT.has(transport as string | number)
  ) {
    return withRetry({ kind: "no_response", message }, retry);
  }
  const violations = Array.isArray(fields.fieldViolations) ? fields.fieldViolations : [];
  if (
    code === "validation_error" ||
    violations.length > 0 ||
    INVALID_TRANSPORT.has(transport as string | number) ||
    reason === "CWSANDBOX_INVALID_REQUEST"
  ) {
    const named = violations
      .map((violation: { field?: unknown; description?: unknown }) => `${violation.field}: ${violation.description}`)
      .join("; ");
    return { kind: "invalid", message: named === "" ? message : `${message} (${named})` };
  }
  if (code === "not_implemented" || transport === "UNIMPLEMENTED") {
    return { kind: "unsupported", message };
  }
  return { kind: "provider", message };
}

function withRetry(mapped: Mapped, retry: number | undefined): Mapped {
  return retry === undefined ? mapped : { ...mapped, retry_after_seconds: retry };
}

/** Whether `error` is CoreWeave refusing a display name another active sandbox holds. */
export function isNameInUse(error: unknown): boolean {
  return (
    typeof error === "object" &&
    error !== null &&
    (error as Fields).reason === "CWSANDBOX_SANDBOX_DISPLAY_NAME_IN_USE"
  );
}

/** Whether `error` is CoreWeave failing to move a snapshot to storage. */
export function isSnapshotTransportFailure(error: unknown): boolean {
  return typeof error === "object" && error !== null && (error as Fields).reason === SNAPSHOT_TRANSPORT_FAILED;
}
