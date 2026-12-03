import {
  ban,
  changePassword,
  destroy,
  index,
  listSessions,
  revokeOtherSessions,
  revokeSession,
  session,
  setPassword,
  setRole,
  signIn,
  signOut,
  store,
  unban,
  updateProfile,
  updateUser,
} from "@libris/api-client";
import { ensureApiClientConfigured } from "~/composables/useApiClient";

export class AuthRequestError extends Error {
  constructor(
    message: string,
    public readonly status: number,
    public readonly code?: string,
  ) {
    super(message);
    this.name = "AuthRequestError";
  }
}

type AuthEnvelope<T> = {
  data: T | null;
  error: { message?: string; error?: string; status?: number; code?: string } | null;
};

function toAuthError(error: unknown, status = 500) {
  if (error && typeof error === "object") {
    const rec = error as Record<string, unknown>;
    const message =
      (typeof rec.error === "string" && rec.error) ||
      (typeof rec.message === "string" && rec.message) ||
      `Request failed (${status})`;
    const code = typeof rec.code === "string" ? rec.code : undefined;
    return { message, status, code };
  }
  return {
    message: typeof error === "string" && error.length > 0 ? error : `Request failed (${status})`,
    status,
  };
}

async function wrapSdk<T>(
  fn: () => Promise<{ data?: T; error?: unknown; response?: Response }>,
): Promise<AuthEnvelope<T>> {
  ensureApiClientConfigured();
  const result = await fn();
  const status = result.response?.status ?? 500;
  if (result.error !== undefined || (result.response && !result.response.ok)) {
    return { data: null, error: toAuthError(result.error, status) };
  }
  return { data: (result.data ?? null) as T | null, error: null };
}

export function unwrapAuthResult<T>(result: AuthEnvelope<T>): T {
  if (result.error) {
    throw new AuthRequestError(
      result.error.message ?? result.error.error ?? "Request failed",
      result.error.status ?? 500,
      result.error.code,
    );
  }
  return result.data as T;
}

export const authClient = {
  async getSession() {
    ensureApiClientConfigured();
    const result = await session();
    if (result.response?.status === 401) {
      return { data: null, error: null };
    }
    if (result.error !== undefined || (result.response && !result.response.ok)) {
      return {
        data: null,
        error: toAuthError(result.error, result.response?.status ?? 500),
      };
    }
    return { data: result.data ?? null, error: null };
  },

  signIn: {
    email(body: { email: string; password: string }) {
      return wrapSdk(() => signIn({ body }));
    },
  },

  signOut() {
    return wrapSdk(() => signOut());
  },

  updateUser(body: { name: string }) {
    return wrapSdk(() => updateProfile({ body }));
  },

  changePassword(body: {
    currentPassword: string;
    newPassword: string;
    revokeOtherSessions?: boolean;
  }) {
    return wrapSdk(() => changePassword({ body }));
  },

  async listSessions() {
    return wrapSdk(() => listSessions());
  },

  revokeSession({ token }: { token: string }) {
    return wrapSdk(() => revokeSession({ path: { id: token } }));
  },

  revokeOtherSessions() {
    return wrapSdk(() => revokeOtherSessions());
  },

  admin: {
    async listUsers(_opts?: unknown) {
      const res = await wrapSdk(() => index());
      if (res.error) return { data: null, error: res.error };
      return { data: { users: res.data ?? [] }, error: null };
    },
    createUser(body: { email: string; name: string; password: string; role?: string }) {
      return wrapSdk(() => store({ body }));
    },
    setRole({ userId, role }: { userId: string; role: string }) {
      return wrapSdk(() => setRole({ path: { id: Number(userId) }, body: { role } }));
    },
    banUser({ userId, banReason }: { userId: string; banReason?: string | null }) {
      return wrapSdk(() => ban({ path: { id: Number(userId) }, body: { reason: banReason ?? null } }));
    },
    unbanUser({ userId }: { userId: string }) {
      return wrapSdk(() => unban({ path: { id: Number(userId) } }));
    },
    updateUser({ userId, data }: { userId: string; data: { name?: string | null; email?: string | null } }) {
      return wrapSdk(() => updateUser({ path: { id: Number(userId) }, body: data }));
    },
    setUserPassword({ userId, newPassword }: { userId: string; newPassword: string }) {
      return wrapSdk(() => setPassword({ path: { id: Number(userId) }, body: { newPassword } }));
    },
    removeUser({ userId }: { userId: string }) {
      return wrapSdk(() => destroy({ path: { id: Number(userId) } }));
    },
  },
};
