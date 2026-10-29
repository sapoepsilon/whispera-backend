// The §13 error envelope, byte-compatible with crates/proto/src/error.rs.

export type ErrorCode =
  | "bad_request"
  | "auth_missing"
  | "auth_unknown_device"
  | "auth_revoked"
  | "auth_clock_skew"
  | "auth_bad_signature"
  | "auth_replay"
  | "auth_unavailable"
  | "not_found"
  | "payload_too_large"
  | "mailbox_full"
  | "forbidden"
  | "internal";

const STATUS: Record<ErrorCode, number> = {
  bad_request: 400,
  auth_missing: 401,
  auth_unknown_device: 401,
  auth_revoked: 401,
  auth_clock_skew: 401,
  auth_bad_signature: 401,
  auth_replay: 401,
  auth_unavailable: 503,
  not_found: 404,
  payload_too_large: 413,
  mailbox_full: 429,
  forbidden: 403,
  internal: 500,
};

const DEFAULT_MESSAGE: Partial<Record<ErrorCode, string>> = {
  auth_missing: "missing WL1 signature headers",
  auth_unknown_device: "unknown device",
  auth_revoked: "device revoked",
  auth_clock_skew: "timestamp outside the allowed clock skew",
  auth_bad_signature: "bad signature",
  auth_replay: "nonce already used",
  auth_unavailable: "account authentication temporarily unavailable",
  not_found: "not found",
  internal: "internal error",
};

export function statusOf(code: ErrorCode): number {
  return STATUS[code];
}

function errorType(status: number): string {
  if ([401, 403, 429].includes(status)) return "auth_error";
  if ([400, 411, 413, 422].includes(status)) return "invalid_request_error";
  if (status === 404) return "not_found_error";
  if (status === 409 || status === 410) return "conflict_error";
  if (status >= 502 && status <= 504) return "upstream_error";
  return "server_error";
}

export class RelayHttpError extends Error {
  constructor(
    readonly code: ErrorCode,
    message?: string,
  ) {
    super(message ?? DEFAULT_MESSAGE[code] ?? code);
  }
}

export function errorBody(code: ErrorCode, message?: string, nowS?: number) {
  const status = STATUS[code];
  const body: Record<string, unknown> = {
    code,
    message: message ?? DEFAULT_MESSAGE[code] ?? code,
    type: errorType(status),
  };
  if (code === "auth_clock_skew") body.server_time = nowS ?? Math.floor(Date.now() / 1000);
  return { error: body };
}

export function errorResponse(code: ErrorCode, message?: string): Response {
  return Response.json(errorBody(code, message), { status: STATUS[code] });
}
