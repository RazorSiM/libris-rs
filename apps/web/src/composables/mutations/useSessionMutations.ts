import { useMutation, useQuery, useQueryCache } from "@pinia/colada";
import { authClient, unwrapAuthResult } from "~/lib/auth-client";

/**
 * The browsers and devices signed in to this account.
 *
 * Everything goes through the `/api/auth/sessions` endpoints so revoking a
 * session deletes it from PostgreSQL immediately and broadcasts `.session.revoked`.
 */

/**
 * Exported, not local: anything that ends a session has to invalidate this, and
 * useChangePassword lives in another file. Two copies of the literal is how the
 * device list came to survive a password change still listing revoked devices.
 */
export const SESSIONS_KEY = ["account", "sessions"];

interface ListedSession {
  id: string;
  token?: string;
  isCurrent?: boolean;
  createdAt: Date | string;
  expiresAt: Date | string;
  ipAddress?: string | null | undefined;
  userAgent?: string | null | undefined;
}

export interface DeviceSession extends Omit<ListedSession, "token" | "isCurrent"> {
  token: string;
  /** Whether this row is the browser doing the asking. */
  isCurrent: boolean;
}

/**
 * Every session on the account, with the caller's own marked.
 */
export function useSessionsQuery() {
  const { isAuthenticated } = useAuth();

  return useQuery({
    key: SESSIONS_KEY,
    query: async (): Promise<DeviceSession[]> => {
      const listed = await authClient.listSessions();
      return (unwrapAuthResult(listed) as ListedSession[])
        .map((session) => ({
          ...session,
          token: session.token ?? session.id,
          isCurrent: Boolean(session.isCurrent),
        }))
        .sort((a, b) => Number(b.isCurrent) - Number(a.isCurrent));
    },
    enabled: () => isAuthenticated.value,
    // No staleTime. A device revoked from somewhere else must not still be
    // listed as signed in, and this list is small and read rarely.
    staleTime: 0,
  });
}

export function useRevokeSession() {
  const queryCache = useQueryCache();

  return useMutation({
    mutation: async (token: string) => unwrapAuthResult(await authClient.revokeSession({ token })),
    onSettled: () => queryCache.invalidateQueries({ key: SESSIONS_KEY }),
  });
}

export function useRevokeOtherSessions() {
  const queryCache = useQueryCache();

  return useMutation({
    mutation: async () => unwrapAuthResult(await authClient.revokeOtherSessions()),
    onSettled: () => queryCache.invalidateQueries({ key: SESSIONS_KEY }),
  });
}
