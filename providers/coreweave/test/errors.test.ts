import { describe, expect, it } from "vitest";

import { ContractError, isNameInUse, isSnapshotTransportFailure, toKind } from "../src/errors.js";
import { sdkError } from "./double.js";

describe("toKind", () => {
  it("a quota error is quota with its retry hint", () => {
    const error = sdkError("create failed: the team's occupancy quota is exhausted", {
      code: "resource_exhausted",
      reason: "CWSANDBOX_OCCUPANCY_QUOTA_EXCEEDED",
      retryDelayMs: 5000,
      transportCode: "RESOURCE_EXHAUSTED",
    });
    expect(toKind(error)).toEqual({
      kind: "quota",
      message: "create failed: the team's occupancy quota is exhausted",
      retry_after_seconds: 5,
    });
  });

  it("an occupancy refusal over HTTP 429 without a retry hint is quota", () => {
    const error = sdkError("too many sandboxes", {
      code: "transport_error",
      reason: "CWSANDBOX_OCCUPANCY_QUOTA_EXCEEDED",
      transportCode: 429,
    });
    expect(toKind(error)).toEqual({ kind: "quota", message: "too many sandboxes" });
  });

  it("a partial second of retry hint rounds up", () => {
    const error = sdkError("busy", { code: "resource_exhausted", retryDelayMs: 1200 });
    expect(toKind(error).retry_after_seconds).toBe(2);
  });

  it("a snapshot CoreWeave failed to move is provider, with a retry hint", () => {
    const error = sdkError("File-system snapshot 's-1' failed: CWSANDBOX_FSS_TRANSPORT_FAILED.", {
      code: "transport_error",
      reason: "CWSANDBOX_FSS_TRANSPORT_FAILED",
    });
    expect(isSnapshotTransportFailure(error)).toBe(true);
    expect(isSnapshotTransportFailure(sdkError("x", { reason: "CWSANDBOX_FSS_NOT_FOUND" }))).toBe(false);
    expect(toKind(error)).toEqual({
      kind: "provider",
      message: "File-system snapshot 's-1' failed: CWSANDBOX_FSS_TRANSPORT_FAILED.",
      retry_after_seconds: 60,
    });
  });

  it("an authentication error is auth", () => {
    const error = sdkError("list failed: bad key", { code: "authentication_error", transportCode: "UNAUTHENTICATED" });
    expect(toKind(error)).toEqual({ kind: "auth", message: "list failed: bad key" });
  });

  it("not found, a terminated sandbox, and a missing snapshot are not_found", () => {
    for (const fields of [
      { code: "not_found", reason: "CWSANDBOX_SANDBOX_NOT_FOUND" },
      { code: "not_found", reason: "CWSANDBOX_FSS_NOT_FOUND" },
      { code: "sandbox_terminated" },
      { code: "transport_error", reason: "CWSANDBOX_SANDBOX_NOT_RUNNING" },
    ]) {
      expect(toKind(sdkError("gone", fields)).kind, JSON.stringify(fields)).toBe("not_found");
    }
  });

  it("CoreWeave's command deadline is command_timeout", () => {
    const error = sdkError("exec failed", { code: "timeout_error", reason: "CWSANDBOX_COMMAND_TIMEOUT" });
    expect(toKind(error).kind).toBe("command_timeout");
  });

  it("lost streams and deadlines on calls to CoreWeave are no_response", () => {
    for (const fields of [
      { code: "timeout_error", transportCode: "DEADLINE_EXCEEDED" },
      { code: "unavailable", transportCode: "UNAVAILABLE" },
      { code: "terminal_state_unavailable" },
      { code: "execution_error", streamCode: "STREAM_TRUNCATED" },
      { code: "execution_error", streamCode: "STREAM_BACKPRESSURE" },
      { code: "transport_error", transportCode: "UNAVAILABLE" },
      { code: "ECONNRESET" },
    ]) {
      expect(toKind(sdkError("lost", fields)).kind, JSON.stringify(fields)).toBe("no_response");
    }
  });

  it("field violations are invalid and name the fields", () => {
    const error = sdkError("create failed: bad request", {
      code: "transport_error",
      transportCode: "INVALID_ARGUMENT",
      fieldViolations: [{ field: "spec.tags[0]", description: "too long" }],
    });
    expect(toKind(error)).toEqual({ kind: "invalid", message: "create failed: bad request (spec.tags[0]: too long)" });
    expect(toKind(sdkError("bad", { code: "validation_error" })).kind).toBe("invalid");
  });

  it("not implemented is unsupported, and anything else is provider", () => {
    expect(toKind(sdkError("no", { code: "not_implemented" })).kind).toBe("unsupported");
    expect(toKind(sdkError("odd", { code: "transport_error", transportCode: "INTERNAL" })).kind).toBe("provider");
    expect(toKind(new Error("plain"))).toEqual({ kind: "provider", message: "plain" });
    expect(toKind("a string")).toEqual({ kind: "provider", message: "a string" });
  });

  it("a ContractError keeps its kind, message, and retry hint", () => {
    expect(toKind(new ContractError("invalid", "bad label", 3))).toEqual({
      kind: "invalid",
      message: "bad label",
      retry_after_seconds: 3,
    });
  });

  it("the message never includes what an error carries beside it", () => {
    const error = sdkError("exec failed", { code: "transport_error", cause: { env: { DEVIN_TOKEN: "tok-123" } } });
    expect(JSON.stringify(toKind(error))).not.toContain("tok-123");
  });
});

describe("isNameInUse", () => {
  it("recognizes CoreWeave's display-name refusal only", () => {
    expect(isNameInUse(sdkError("in use", { reason: "CWSANDBOX_SANDBOX_DISPLAY_NAME_IN_USE" }))).toBe(true);
    expect(isNameInUse(sdkError("other", { reason: "CWSANDBOX_SANDBOX_NOT_FOUND" }))).toBe(false);
    expect(isNameInUse(undefined)).toBe(false);
  });
});
