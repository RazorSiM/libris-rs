// @vitest-environment happy-dom
import { createPinia, setActivePinia } from "pinia";
import { beforeEach, describe, expect, it, vi } from "vite-plus/test";
import { nextTick } from "vue";
import type { ServerEvent, ServerEventsApi } from "~/types/server-events";

type SseListener = (event: Event | MessageEvent<string>) => void;

const instances: MockEventSource[] = [];
const mockInvalidateQueries = vi.fn();

class MockEventSource {
  static readonly CONNECTING = 0;
  static readonly OPEN = 1;
  static readonly CLOSED = 2;

  readonly url: string;
  readyState = MockEventSource.CONNECTING;
  closed = false;
  listeners = new Map<string, Set<SseListener>>();

  constructor(url: string) {
    this.url = url;
    instances.push(this);
  }

  addEventListener(type: string, listener: SseListener) {
    let set = this.listeners.get(type);
    if (!set) {
      set = new Set();
      this.listeners.set(type, set);
    }
    set.add(listener);
  }

  removeEventListener(type: string, listener: SseListener) {
    this.listeners.get(type)?.delete(listener);
  }

  close() {
    this.closed = true;
    this.readyState = MockEventSource.CLOSED;
  }

  emitOpen() {
    this.readyState = MockEventSource.OPEN;
    const ev = new Event("open");
    for (const cb of this.listeners.get("open") ?? []) cb(ev);
  }

  emitNamed(type: string, data: Record<string, unknown>) {
    const ev = new MessageEvent(type, { data: JSON.stringify(data) });
    for (const cb of this.listeners.get(type) ?? []) cb(ev);
  }

  emitError() {
    const ev = new Event("error");
    for (const cb of this.listeners.get("error") ?? []) cb(ev);
  }
}

vi.stubGlobal("EventSource", MockEventSource);

vi.mock("@pinia/colada", async (importOriginal) => {
  const actual = await importOriginal<typeof import("@pinia/colada")>();
  return {
    ...actual,
    useQueryCache: () => ({
      invalidateQueries: mockInvalidateQueries,
    }),
  };
});

const { setupServerEvents, serverEventsKey, SESSION_CLOSED_EVENT } = await import("./server-events");
const { useAuthStore } = await import("~/stores/auth");
const { setSessionRecovery } = await import("~/lib/session-invalidation");
const { setSessionRescope, setSessionVerifier } = await import("~/lib/session-rescope");
import type { SessionCheckOutcome } from "~/lib/session-rescope";
const { trackSessionRotation, resetSessionRotation } = await import("~/lib/session-rotation");

function mount(): ServerEventsApi {
  const provided = new Map<unknown, unknown>();
  setupServerEvents({
    provide: (key: unknown, value: unknown) => provided.set(key, value),
    runWithContext: <T>(fn: () => T) => fn(),
  } as never);
  return provided.get(serverEventsKey) as ServerEventsApi;
}

function setDisabled(value: boolean) {
  (
    window as Window & { __LIBRIS_DISABLE_SERVER_EVENTS__?: boolean }
  ).__LIBRIS_DISABLE_SERVER_EVENTS__ = value;
}

describe("setupServerEvents (SSE EventSource)", () => {
  beforeEach(() => {
    setActivePinia(createPinia());
    instances.length = 0;
    mockInvalidateQueries.mockReset();
    resetSessionRotation();
    setDisabled(false);
    setSessionRecovery(vi.fn());
    setSessionRescope(vi.fn(async () => {}));
    setSessionVerifier(vi.fn(async (): Promise<SessionCheckOutcome> => "invalid"));
  });

  it("opens EventSource on /api/events when authenticated and closes on sign-out", async () => {
    const auth = useAuthStore();
    auth.userId = "42";
    auth.admin = false;

    const api = mount();
    await nextTick();

    expect(instances).toHaveLength(1);
    expect(instances[0]!.url).toBe("/api/events");
    expect(api.status.value).toBe("CONNECTING");

    instances[0]!.emitOpen();
    expect(api.status.value).toBe("OPEN");

    auth.userId = null;
    await nextTick();
    expect(instances[0]!.closed).toBe(true);
    expect(api.status.value).toBe("CLOSED");
  });

  it("forwards book and hardcover events to subscribers", async () => {
    const auth = useAuthStore();
    auth.userId = "7";
    auth.admin = true;

    const api = mount();
    await nextTick();

    const received: ServerEvent[] = [];
    api.subscribe((e) => received.push(e));

    instances[0]!.emitNamed("book.organized", { book_id: "b1", user_id: 7 });
    instances[0]!.emitNamed("hardcover.sync-progress", { current: 2, total: 5 });

    expect(received.map((e) => [e.type, e.bookId])).toEqual([
      ["book:organized", "b1"],
      ["hardcover:sync-progress", undefined],
    ]);
  });

  it("closes EventSource and invalidates session on session.closed (revoked) when cookie is invalid", async () => {
    const onInvalidated = vi.fn();
    setSessionRecovery(onInvalidated);
    setSessionVerifier(vi.fn(async (): Promise<SessionCheckOutcome> => "invalid"));

    const auth = useAuthStore();
    auth.userId = "7";

    mount();
    await nextTick();

    const es = instances[0]!;
    es.emitNamed(SESSION_CLOSED_EVENT, { reason: "revoked" });

    expect(es.closed).toBe(true);
    await vi.waitFor(() => {
      expect(onInvalidated).toHaveBeenCalledTimes(1);
    });
  });

  it("reconnects without logging out on session.closed (revoked) when current cookie is still valid", async () => {
    const onInvalidated = vi.fn();
    setSessionRecovery(onInvalidated);
    setSessionVerifier(vi.fn(async (): Promise<SessionCheckOutcome> => "valid"));

    const auth = useAuthStore();
    auth.userId = "7";

    mount();
    await nextTick();

    const es = instances[0]!;
    es.emitNamed(SESSION_CLOSED_EVENT, { reason: "revoked" });

    await vi.waitFor(() => {
      expect(instances).toHaveLength(2);
    });
    expect(es.closed).toBe(true);
    expect(onInvalidated).not.toHaveBeenCalled();
  });

  it("does not log out on session.closed (reauth_required) when session is valid or check errors", async () => {
    vi.useFakeTimers();
    try {
      const onInvalidated = vi.fn();
      const verifier = vi.fn(async (): Promise<SessionCheckOutcome> => "valid");
      setSessionRecovery(onInvalidated);
      setSessionVerifier(verifier);

      const auth = useAuthStore();
      auth.userId = "7";

      mount();
      await nextTick();

      instances[0]!.emitNamed(SESSION_CLOSED_EVENT, { reason: "reauth_required" });
      await vi.waitFor(() => {
        expect(instances).toHaveLength(2);
      });
      expect(onInvalidated).not.toHaveBeenCalled();

      verifier.mockResolvedValueOnce("error");
      instances[1]!.emitNamed(SESSION_CLOSED_EVENT, { reason: "reauth_required" });
      await Promise.resolve();
      await Promise.resolve();
      expect(onInvalidated).not.toHaveBeenCalled();

      await vi.advanceTimersByTimeAsync(2000);
      expect(instances).toHaveLength(3);

      verifier.mockResolvedValueOnce("invalid");
      instances[2]!.emitNamed(SESSION_CLOSED_EVENT, { reason: "reauth_required" });
      await vi.waitFor(() => {
        expect(onInvalidated).toHaveBeenCalledTimes(1);
      });
    } finally {
      vi.useRealTimers();
    }
  });

  it("closes EventSource and rescopes + reconnects on session.closed (rescoped)", async () => {
    const onRescoped = vi.fn(async () => {});
    setSessionRescope(onRescoped);

    const auth = useAuthStore();
    auth.userId = "7";

    mount();
    await nextTick();

    const es = instances[0]!;
    es.emitNamed(SESSION_CLOSED_EVENT, { reason: "rescoped" });
    await vi.waitFor(() => {
      expect(instances).toHaveLength(2);
    });

    expect(es.closed).toBe(true);
    expect(onRescoped).toHaveBeenCalledTimes(1);
  });

  it("handles session rotation without logging out", async () => {
    const onInvalidated = vi.fn();
    const verifier = vi.fn(async () => "valid" as const);
    setSessionRecovery(onInvalidated);
    setSessionVerifier(verifier);

    const auth = useAuthStore();
    auth.userId = "7";

    mount();
    await nextTick();

    let resolveWork!: () => void;
    const work = new Promise<void>((r) => {
      resolveWork = r;
    });
    const tracked = trackSessionRotation(work);
    instances[0]!.emitNamed(SESSION_CLOSED_EVENT, { reason: "revoked" });
    resolveWork();
    await tracked;
    await vi.waitFor(() => {
      expect(instances).toHaveLength(2);
    });

    expect(onInvalidated).not.toHaveBeenCalled();
    expect(verifier).toHaveBeenCalledTimes(1);
  });

  it("invalidates queries on reconnect open after initial open", async () => {
    const auth = useAuthStore();
    auth.userId = "7";

    mount();
    await nextTick();

    const es = instances[0]!;
    es.emitOpen();
    expect(mockInvalidateQueries).not.toHaveBeenCalled();

    // Reconnect open event
    es.emitOpen();
    expect(mockInvalidateQueries).toHaveBeenCalledWith({ key: ["library"] });
    expect(mockInvalidateQueries).toHaveBeenCalledWith({ key: ["inbox-list"] });
    expect(mockInvalidateQueries).toHaveBeenCalledWith({ key: ["inbox-count"] });
    expect(mockInvalidateQueries).toHaveBeenCalledWith({ key: ["inbox-processing"] });
    expect(mockInvalidateQueries).toHaveBeenCalledWith({ key: ["inbox-detail"] });
    expect(mockInvalidateQueries).toHaveBeenCalledWith({ key: ["jobs"] });
  });

  it("recovers from EventSource.CLOSED on error when session is valid and invalidates on reconnect", async () => {
    const auth = useAuthStore();
    auth.userId = "1";
    const verifier = vi.fn(async (): Promise<SessionCheckOutcome> => "valid");
    setSessionVerifier(verifier);

    mount();
    await nextTick();

    const first = instances[0]!;
    first.emitOpen();
    expect(mockInvalidateQueries).not.toHaveBeenCalled();

    first.readyState = MockEventSource.CLOSED;
    first.emitError();
    await new Promise((r) => setTimeout(r, 0));

    expect(verifier).toHaveBeenCalledTimes(1);
    expect(instances).toHaveLength(2);

    const second = instances[1]!;
    second.emitOpen();
    expect(mockInvalidateQueries).toHaveBeenCalledWith({ key: ["library"] });
    expect(mockInvalidateQueries).toHaveBeenCalledWith({ key: ["inbox-list"] });
  });

  it("stays disabled when __LIBRIS_DISABLE_SERVER_EVENTS__ is set", () => {
    setDisabled(true);
    const auth = useAuthStore();
    auth.userId = "1";

    const api = mount();
    expect(instances).toHaveLength(0);
    expect(api.status.value).toBe("CLOSED");
  });
});
