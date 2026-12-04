import { computed, ref, watch, type InjectionKey } from "vue";
import type { App } from "vue";
import { storeToRefs } from "pinia";
import { useQueryCache } from "@pinia/colada";
import { useAuthStore } from "~/stores/auth";
import { inboxKeys } from "~/composables/queries/inboxKeys";
import { reportSessionInvalidated } from "~/lib/session-invalidation";
import { reportSessionRescoped, verifyCurrentSession } from "~/lib/session-rescope";
import { isRotatingSession, sessionRotationSettled } from "~/lib/session-rotation";
import type { ServerEvent, EventHandler, ServerEventsApi } from "~/types/server-events";

export const serverEventsKey: InjectionKey<ServerEventsApi> = Symbol("libris:server-events");

export const SESSION_CLOSED_EVENT = "session.closed";
export type SessionClosedReason = "revoked" | "rescoped" | "reauth_required";
const RECONNECT_RETRY_MS = 2000;

function createDisabledServerEventsApi(): ServerEventsApi {
  return {
    subscribe(_handler: EventHandler) {
      return () => {};
    },
    status: ref<"OPEN" | "CONNECTING" | "CLOSED">("CLOSED"),
    error: ref<Event | null>(null),
  };
}

type SsePayload = Record<string, unknown> & {
  user_id?: string | number;
  book_id?: string;
  reason?: string;
};

const BOOK_EVENT_MAP: Array<[sseName: string, appType: string]> = [
  ["book.detected", "book:detected"],
  ["book.parsed", "book:parsed"],
  ["book.metadata-ready", "book:metadata-ready"],
  ["book.organized", "book:organized"],
  ["job.failed", "job:failed"],
];

function parseJsonPayload(raw: string): SsePayload {
  try {
    const parsed = JSON.parse(raw) as unknown;
    return parsed && typeof parsed === "object" ? (parsed as SsePayload) : {};
  } catch {
    return {};
  }
}

function createServerEventsApi(queryCache: ReturnType<typeof useQueryCache> | null): ServerEventsApi {
  const listeners = new Set<EventHandler>();
  const streamStatus = ref<"OPEN" | "CONNECTING" | "CLOSED">("CLOSED");
  const error = ref<Event | null>(null);
  const { userId, admin } = storeToRefs(useAuthStore());

  let eventSource: EventSource | null = null;
  let hasOpenedOnce = false;
  let reconnectTimer: ReturnType<typeof setTimeout> | null = null;

  function emit(event: ServerEvent) {
    for (const handler of listeners) handler(event);
  }

  function clearReconnectTimer() {
    if (reconnectTimer !== null) {
      clearTimeout(reconnectTimer);
      reconnectTimer = null;
    }
  }

  function scheduleReconnect() {
    clearReconnectTimer();
    reconnectTimer = setTimeout(() => {
      reconnectTimer = null;
      if (userId.value && !eventSource) {
        connect();
      }
    }, RECONNECT_RETRY_MS);
  }

  function invalidateOnReconnect() {
    if (!queryCache) return;
    void queryCache.invalidateQueries({ key: ["library"] });
    void queryCache.invalidateQueries({ key: inboxKeys.list() });
    void queryCache.invalidateQueries({ key: inboxKeys.count() });
    void queryCache.invalidateQueries({ key: inboxKeys.processing() });
    void queryCache.invalidateQueries({ key: ["inbox-detail"] });
    void queryCache.invalidateQueries({ key: ["jobs"] });
    void queryCache.invalidateQueries({ key: ["series"] });
    void queryCache.invalidateQueries({ key: ["settings", "status"] });
  }

  function closeEventSource() {
    clearReconnectTimer();
    if (eventSource) {
      eventSource.close();
      eventSource = null;
    }
    streamStatus.value = "CLOSED";
  }

  function disconnect() {
    closeEventSource();
    hasOpenedOnce = false;
  }

  function verifyAndRecoverConnection(waitForRotation: boolean) {
    void (async () => {
      if (waitForRotation && isRotatingSession()) {
        await sessionRotationSettled();
      }
      const outcome = await verifyCurrentSession();
      if (outcome === "valid") {
        if (userId.value && !eventSource) {
          connect();
        }
      } else if (outcome === "invalid") {
        reportSessionInvalidated();
      } else if (userId.value && !eventSource) {
        scheduleReconnect();
      }
    })();
  }

  function connect() {
    closeEventSource();
    error.value = null;
    streamStatus.value = "CONNECTING";

    const es = new EventSource("/api/events");
    eventSource = es;

    es.addEventListener("open", () => {
      if (eventSource !== es) return;
      streamStatus.value = "OPEN";
      error.value = null;
      if (hasOpenedOnce) {
        invalidateOnReconnect();
      }
      hasOpenedOnce = true;
    });

    es.addEventListener("error", (ev) => {
      if (eventSource !== es) return;
      error.value = ev;
      if (es.readyState === EventSource.CLOSED) {
        es.close();
        eventSource = null;
        streamStatus.value = "CLOSED";
        verifyAndRecoverConnection(true);
      } else {
        streamStatus.value = "CONNECTING";
      }
    });

    for (const [sseName, appType] of BOOK_EVENT_MAP) {
      es.addEventListener(sseName, (ev) => {
        if (eventSource !== es) return;
        const data = parseJsonPayload((ev as MessageEvent<string>).data);
        emit({
          type: appType,
          bookId: typeof data.book_id === "string" ? data.book_id : undefined,
          payload: data,
          timestamp: new Date().toISOString(),
        });
      });
    }

    es.addEventListener("hardcover.sync-progress", (ev) => {
      if (eventSource !== es) return;
      const data = parseJsonPayload((ev as MessageEvent<string>).data);
      emit({
        type: "hardcover:sync-progress",
        payload: data,
        timestamp: new Date().toISOString(),
      });
    });

    es.addEventListener("hardcover.sync-complete", (ev) => {
      if (eventSource !== es) return;
      const data = parseJsonPayload((ev as MessageEvent<string>).data);
      emit({
        type: "hardcover:sync-complete",
        payload: data,
        timestamp: new Date().toISOString(),
      });
    });

    es.addEventListener(SESSION_CLOSED_EVENT, (ev) => {
      if (eventSource !== es) return;
      const data = parseJsonPayload((ev as MessageEvent<string>).data);
      // Close immediately so the browser does not auto-reconnect with a dead/stale session.
      es.close();
      eventSource = null;
      streamStatus.value = "CLOSED";

      if (data.reason === "rescoped") {
        void reportSessionRescoped().then(() => {
          if (userId.value && !eventSource) {
            connect();
          }
        });
        return;
      }

      if (data.reason === "reauth_required") {
        verifyAndRecoverConnection(false);
        return;
      }

      verifyAndRecoverConnection(true);
    });
  }

  watch(
    [userId, admin],
    ([id]) => {
      if (!id) {
        disconnect();
        return;
      }
      connect();
    },
    { immediate: true },
  );

  const status = computed(() => (userId.value ? streamStatus.value : "CLOSED"));

  return {
    subscribe(handler) {
      listeners.add(handler);
      return () => {
        listeners.delete(handler);
      };
    },
    status,
    error,
  };
}

export function setupServerEvents(app: App) {
  const globalWindow = window as Window & {
    __LIBRIS_DISABLE_SERVER_EVENTS__?: boolean;
  };

  let queryCache: ReturnType<typeof useQueryCache> | null = null;
  if (typeof app.runWithContext === "function") {
    queryCache = app.runWithContext(() => {
      try {
        return useQueryCache();
      } catch {
        return null;
      }
    });
  }

  const api = globalWindow.__LIBRIS_DISABLE_SERVER_EVENTS__
    ? createDisabledServerEventsApi()
    : createServerEventsApi(queryCache);

  app.provide(serverEventsKey, api);
}
