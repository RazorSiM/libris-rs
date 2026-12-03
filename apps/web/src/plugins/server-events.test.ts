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
const { setSessionRescope } = await import("~/lib/session-rescope");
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

  it("closes EventSource and invalidates session on session.closed (revoked)", async () => {
    const onInvalidated = vi.fn();
    setSessionRecovery(onInvalidated);

    const auth = useAuthStore();
    auth.userId = "7";

    mount();
    await nextTick();

    const es = instances[0]!;
    es.emitNamed(SESSION_CLOSED_EVENT, { reason: "revoked" });

    expect(es.closed).toBe(true);
    expect(onInvalidated).toHaveBeenCalledTimes(1);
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
    const onRescoped = vi.fn(async () => {});
    setSessionRecovery(onInvalidated);
    setSessionRescope(onRescoped);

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
    await nextTick();
    await Promise.resolve();

    expect(onInvalidated).not.toHaveBeenCalled();
    expect(onRescoped).toHaveBeenCalledTimes(1);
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
    expect(mockInvalidateQueries).toHaveBeenCalledWith({ key: ["inbox"] });
    expect(mockInvalidateQueries).toHaveBeenCalledWith({ key: ["jobs"] });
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
