import { client } from "@libris/api-client";
import { reportSessionInvalidated } from "~/lib/session-invalidation";
import { verifyCurrentSession } from "~/lib/session-rescope";
import { isRotatingSession, sessionRotationSettled } from "~/lib/session-rotation";

export class ApiError extends Error {
  constructor(
    public readonly status: number,
    message: string,
    public readonly body?: unknown,
  ) {
    super(message);
    this.name = "ApiError";
  }
}

const SELF_INFLICTED_401_PATHS = new Set([
  "/api/auth/sign-in",
  "/api/auth/sign-out",
  "/api/auth/session",
]);

let configured = false;

export function ensureApiClientConfigured() {
  if (configured) return;
  configured = true;

  client.setConfig({
    baseUrl: "",
    credentials: "include",
  });

  client.interceptors.response.use((response, request) => {
    if (response.status === 401) {
      let pathname = "";
      try {
        pathname = new URL(request.url, "http://localhost").pathname;
      } catch {
        pathname = request.url;
      }
      if (!SELF_INFLICTED_401_PATHS.has(pathname)) {
        void (async () => {
          if (isRotatingSession()) {
            await sessionRotationSettled();
          }
          const outcome = await verifyCurrentSession();
          if (outcome === "invalid") {
            reportSessionInvalidated();
          }
        })();
      }
    }
    return response;
  });
}

function extractErrorMessage(error: unknown, status: number): string {
  if (error && typeof error === "object") {
    const record = error as Record<string, unknown>;
    if (typeof record.error === "string" && record.error.length > 0) return record.error;
    if (typeof record.message === "string" && record.message.length > 0) return record.message;
  }
  if (typeof error === "string" && error.length > 0) return error;
  return `Request failed with status ${status}`;
}

export function unwrapApiResult<T>(result: {
  data?: T;
  error?: unknown;
  response?: Response;
}): T {
  const status = result.response?.status ?? 500;
  if (result.error !== undefined || (result.response && !result.response.ok)) {
    throw new ApiError(status, extractErrorMessage(result.error, status), result.error);
  }
  return result.data as T;
}

export function useApiClient() {
  ensureApiClientConfigured();
  return client;
}
