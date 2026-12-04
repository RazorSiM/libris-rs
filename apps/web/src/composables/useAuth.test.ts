// @vitest-environment happy-dom
/**
 * useAuth() over the Better Auth client.
 *
 * A dozen call sites depend on this surface. These pin the behaviours that are
 * cheap to break and expensive to lose in production:
 *
 * - the generation counter, which stops a check() that was already in flight
 *   from re-authenticating the app after logout. This regressed once before,
 *   on 2026-04-11, and the symptom was a user watching themselves get signed
 *   back in;
 * - the single-flight promise, so a page mounting five components does one
 *   session request rather than five;
 * - refresh(), which is the only way to see your own edits to the session.
 *
 * Every race here is exercised across TWO useAuth() instances. useAuth() is a
 * plain function with no memoisation and a dozen call sites — guards.ts,
 * settings.vue, SettingsAccountSessions.vue, useAccountMutations.ts — so the
 * only configuration that occurs in production is the one where the check()
 * and the logout() belong to different closures. A single-instance test passes
 * against a counter that is private to each closure and therefore guards
 * nothing, which is exactly how this shipped.
 */
import { createPinia, setActivePinia } from "pinia";
import { beforeEach, describe, expect, it, vi } from "vite-plus/test";
import { computed, ref } from "vue";

// The composable reaches for @pinia/colada's query cache; a real one needs a
// full app context, and this suite is about auth state, not caching.
const cancelQueries = vi.fn();
const remove = vi.fn();
vi.mock("@pinia/colada", () => ({
  useQueryCache: () => ({ cancelQueries, remove, getEntries: () => [] }),
  useMutation: (options: { mutation: (...args: unknown[]) => unknown }) => ({
    mutateAsync: options.mutation,
  }),
}));

const signInEmail = vi.fn();
const signOut = vi.fn();
const getSession = vi.fn();
vi.mock("~/lib/auth-client", () => ({
  authClient: {
    signIn: { email: (...args: unknown[]) => signInEmail(...args) },
    signOut: (...args: unknown[]) => signOut(...args),
    getSession: (...args: unknown[]) => getSession(...args),
  },
}));

Object.assign(globalThis, { ref, computed });

const { useAuth } = await import("./useAuth");

/** A resolved Better Auth session for `who`. */
function session(id: string, role: "user" | "admin" = "user") {
  return { data: { user: { id, name: `${id}-name`, email: `${id}@x.test`, role } }, error: null };
}

/** What the client returns when nobody is signed in. */
const anonymous = { data: null, error: null };

beforeEach(() => {
  setActivePinia(createPinia());
  vi.clearAllMocks();
  getSession.mockResolvedValue(anonymous);
  signInEmail.mockResolvedValue({ data: { user: { id: "u1" } }, error: null });
  signOut.mockResolvedValue({ data: { success: true }, error: null });
});

describe("check()", () => {
  it("populates state from the session", async () => {
    getSession.mockResolvedValue(session("u1", "admin"));
    const auth = useAuth();

    await auth.check();

    expect(auth.isAuthenticated.value).toBe(true);
    expect(auth.isAdmin.value).toBe(true);
    expect(auth.userId.value).toBe("u1");
    expect(auth.userName.value).toBe("u1-name");
    expect(auth.userEmail.value).toBe("u1@x.test");
    expect(auth.userLabel.value).toBe("u1-name");
  });

  it("falls back to the email address when the account has no name", async () => {
    // The account page can clear a name down to nothing server-side; the
    // sidebar must still have something to render.
    getSession.mockResolvedValue({
      data: { user: { id: "u1", name: null, email: "u1@x.test", role: "user" } },
      error: null,
    });
    const auth = useAuth();

    await auth.check();

    expect(auth.userLabel.value).toBe("u1@x.test");
  });

  it("treats a null session as signed out rather than an error", async () => {
    const auth = useAuth();
    await auth.check();

    expect(auth.isAuthenticated.value).toBe(false);
    expect(auth.checked.value).toBe(true);
  });

  it("survives the client throwing", async () => {
    getSession.mockRejectedValue(new Error("network down"));
    const auth = useAuth();

    await auth.check();

    expect(auth.isAuthenticated.value).toBe(false);
    expect(auth.checked.value).toBe(true);
  });

  it("shares one request between concurrent callers", async () => {
    // A page mounting several components must not fire several session
    // requests. Without the single-flight promise this is five.
    const auth = useAuth();
    await Promise.all([auth.check(), auth.check(), auth.check()]);

    expect(getSession).toHaveBeenCalledTimes(1);
  });

  it("shares one request between DIFFERENT useAuth() instances", async () => {
    // The real topology: the router guard, the settings page and three
    // components each call useAuth() separately. With the in-flight promise
    // private to a closure this is three requests, and the last one to land
    // wins — which is the same defect as the logout race, seen from the
    // performance side.
    const guard = useAuth();
    const settings = useAuth();
    const sidebar = useAuth();
    await Promise.all([guard.check(), settings.check(), sidebar.check()]);

    expect(getSession).toHaveBeenCalledTimes(1);
  });

  it("does nothing once the session has already been resolved", async () => {
    const auth = useAuth();
    await auth.check();
    await auth.check();

    expect(getSession).toHaveBeenCalledTimes(1);
  });
});

describe("refresh()", () => {
  it("re-reads a session that check() has already cached", async () => {
    // Renaming yourself changes the session's contents without changing who is
    // signed in. check() short-circuits on `checked`, so without refresh() the
    // sidebar keeps rendering the old name until a full page load.
    getSession.mockResolvedValue(session("u1"));
    const auth = useAuth();
    await auth.check();
    expect(auth.userName.value).toBe("u1-name");

    getSession.mockResolvedValue({
      data: { user: { id: "u1", name: "Renamed", email: "u1@x.test", role: "user" } },
      error: null,
    });
    await auth.refresh();

    expect(getSession).toHaveBeenCalledTimes(2);
    expect(auth.userName.value).toBe("Renamed");
  });
});

describe("logout()", () => {
  it("does not let an in-flight check() sign the user back in", async () => {
    // THE RACE: check() reads the session, logout() happens while that request
    // is still open, then the stale response lands and repopulates state. The
    // user watches themselves get logged back in. The generation counter is
    // what makes the late response a no-op.
    let resolveSession!: (value: unknown) => void;
    getSession.mockReturnValue(
      new Promise((resolve) => {
        resolveSession = resolve;
      }),
    );

    const auth = useAuth();
    const inFlight = auth.check();

    await auth.logout();
    expect(auth.isAuthenticated.value).toBe(false);

    resolveSession(session("u1"));
    await inFlight;

    expect(auth.isAuthenticated.value).toBe(false);
    expect(auth.userId.value).toBeNull();
  });

  it("cancels a check() started by a DIFFERENT useAuth() instance", async () => {
    // The production shape of the race above, and the one the single-instance
    // test could never catch. useUpdateProfile.onSuccess calls refresh() on
    // useAccountMutations' own useAuth(); the user then clicks Logout in the
    // settings navbar, which is settings.vue's useAuth(). Two closures, one
    // store. Move the generation counter back inside useAuth() and the late
    // response writes u1 back over the sign-out.
    let resolveSession!: (value: unknown) => void;
    getSession.mockReturnValue(
      new Promise((resolve) => {
        resolveSession = resolve;
      }),
    );

    const mutationInstance = useAuth();
    const navbarInstance = useAuth();

    const inFlight = mutationInstance.check();
    await navbarInstance.logout();

    resolveSession(session("u1", "admin"));
    await inFlight;

    // Asserted through the OTHER instance too: the state is shared, so a
    // resurrection is visible from everywhere.
    expect(navbarInstance.isAuthenticated.value).toBe(false);
    expect(mutationInstance.isAuthenticated.value).toBe(false);
    expect(mutationInstance.userId.value).toBeNull();
    expect(mutationInstance.isAdmin.value).toBe(false);
  });

  it("leaves no stale promise for a later check() to await", async () => {
    // The other half of the fix: dropping the in-flight promise. If logout()
    // bumped the generation but left the promise in place, the next check()
    // would hand back the pre-logout request and resolve to nothing — the app
    // would sit on `checked === false` believing a session lookup is running.
    let resolveSession!: (value: unknown) => void;
    getSession.mockReturnValueOnce(
      new Promise((resolve) => {
        resolveSession = resolve;
      }),
    );

    const first = useAuth();
    const stale = first.check();
    await useAuth().logout();

    getSession.mockResolvedValue(session("u2"));
    const second = useAuth();
    second.checked.value = false;
    await second.check();

    expect(second.userId.value).toBe("u2");

    resolveSession(session("u1"));
    await stale;
    // And the corpse still does not get a vote.
    expect(second.userId.value).toBe("u2");
  });

  it("clears the query cache so the next user sees no stale data", async () => {
    const auth = useAuth();
    await auth.logout();

    expect(signOut).toHaveBeenCalled();
    expect(cancelQueries).toHaveBeenCalled();
  });
});

describe("login()", () => {
  it("signs in with email and password, then resolves the session", async () => {
    getSession.mockResolvedValue(session("u1"));
    const auth = useAuth();

    await auth.login("reader@example.test", "correct-horse-battery-staple");

    expect(signInEmail).toHaveBeenCalledWith({
      email: "reader@example.test",
      password: "correct-horse-battery-staple",
    });
    expect(auth.isAuthenticated.value).toBe(true);
    expect(auth.userId.value).toBe("u1");
  });

  it("clears the query cache so the previous user's data is not reused", async () => {
    const auth = useAuth();
    await auth.login("reader@example.test", "pw");

    expect(cancelQueries).toHaveBeenCalled();
  });

  it("surfaces bad credentials as an error the login page can show", async () => {
    signInEmail.mockResolvedValue({ data: null, error: { message: "Invalid email or password" } });
    const auth = useAuth();

    await expect(auth.login("reader@example.test", "wrong")).rejects.toThrow(/invalid/i);
    expect(auth.isAuthenticated.value).toBe(false);
  });

  it("does not adopt a session request issued for the previous user", async () => {
    // Sign out, sign in as someone else, same tab. If login() reused the
    // in-flight promise left behind by the previous identity's check(), the
    // second user would be shown the first user's name, role and id — with the
    // second user's cookie.
    let resolveOld!: (value: unknown) => void;
    getSession.mockReturnValueOnce(
      new Promise((resolve) => {
        resolveOld = resolve;
      }),
    );

    const guard = useAuth();
    const stale = guard.check();

    getSession.mockResolvedValue(session("bob"));
    await useAuth().login("bob@example.test", "pw");

    expect(guard.userId.value).toBe("bob");
    expect(guard.isAdmin.value).toBe(false);

    resolveOld(session("alice", "admin"));
    await stale;

    expect(guard.userId.value).toBe("bob");
    expect(guard.isAdmin.value).toBe(false);
  });

  it("distinguishes a network failure from a rejected password", async () => {
    // The login page tells the user to check their password in one case and to
    // try again in the other; collapsing them sends people chasing the wrong
    // problem.
    signInEmail.mockRejectedValue(new Error("fetch failed"));
    const auth = useAuth();

    await expect(auth.login("reader@example.test", "pw")).rejects.toThrow(/network/i);
  });
});

describe("verifySession()", () => {
  it("preserves authenticated state on transient errors and does not clear authenticated before returning invalid", async () => {
    getSession.mockResolvedValueOnce(session("u1"));
    const auth = useAuth();
    await auth.check();
    expect(auth.isAuthenticated.value).toBe(true);

    getSession.mockRejectedValueOnce(new Error("network"));
    expect(await auth.verifySession()).toBe("error");
    expect(auth.isAuthenticated.value).toBe(true);

    getSession.mockResolvedValueOnce({ data: null, error: { message: "503", status: 503 } });
    expect(await auth.verifySession()).toBe("error");
    expect(auth.isAuthenticated.value).toBe(true);

    getSession.mockResolvedValueOnce({ data: null, error: null });
    expect(await auth.verifySession()).toBe("invalid");
    expect(auth.isAuthenticated.value).toBe(true);
  });

  it("preserves authenticated state on transient refresh errors but clears on 401", async () => {
    getSession.mockResolvedValueOnce(session("u1"));
    const auth = useAuth();
    await auth.check();
    expect(auth.isAuthenticated.value).toBe(true);

    getSession.mockResolvedValueOnce({ data: null, error: { message: "503", status: 503 } });
    await auth.refresh();
    expect(auth.isAuthenticated.value).toBe(true);

    getSession.mockRejectedValueOnce(new Error("network"));
    await auth.refresh();
    expect(auth.isAuthenticated.value).toBe(true);

    getSession.mockResolvedValueOnce({ data: null, error: { message: "Unauthorized", status: 401 } });
    await auth.refresh();
    expect(auth.isAuthenticated.value).toBe(false);
  });

  it("logout({ localOnly: true }) clears local state without calling signOut", async () => {
    getSession.mockResolvedValueOnce(session("u1"));
    const auth = useAuth();
    await auth.check();
    expect(auth.isAuthenticated.value).toBe(true);

    signOut.mockClear();
    await auth.logout({ localOnly: true });
    expect(auth.isAuthenticated.value).toBe(false);
    expect(signOut).not.toHaveBeenCalled();
  });
});
