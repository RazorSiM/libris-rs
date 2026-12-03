import { useMutation, useQuery, useQueryCache } from "@pinia/colada";
import { destroy2, index2, store2, store3 } from "@libris/api-client";
import { ensureApiClientConfigured, unwrapApiResult } from "~/composables/useApiClient";

/**
 * App passwords — the credential an e-reader, OPDS client or script uses.
 *
 * A credential belongs to a person and is managed by that person: there is no
 * admin gate on creating one, and the list only ever contains your own.
 * Creating accounts for other people is admin user management instead.
 *
 * The query key is "api-keys" rather than "app-passwords" so that every
 * invalidation call site agrees on one string.
 */

export function useApiKeysQuery() {
  ensureApiClientConfigured();
  const { isAuthenticated } = useAuth();

  return useQuery({
    key: ["api-keys"],
    query: async () => unwrapApiResult(await index2()),
    enabled: () => isAuthenticated.value,
    staleTime: 30_000,
  });
}

export function useCreateApiKey() {
  ensureApiClientConfigured();
  const queryCache = useQueryCache();

  return useMutation({
    // Returns the plaintext credential, and this is the only time it exists —
    // the server stores a hash. The caller must show it to the user now.
    mutation: async (name: string) => unwrapApiResult(await store2({ body: { name } })),
    onSettled: () => queryCache.invalidateQueries({ key: ["api-keys"] }),
  });
}

export function useDeleteApiKey() {
  ensureApiClientConfigured();
  const queryCache = useQueryCache();

  return useMutation({
    mutation: async (id: string) => {
      unwrapApiResult(await destroy2({ path: { id } }));
    },
    onSettled: () => queryCache.invalidateQueries({ key: ["api-keys"] }),
  });
}

/**
 * First-run bootstrap: create the first admin on an empty install.
 *
 * Takes an account rather than a key label now — the endpoint creates a person
 * who then signs in, instead of minting a credential that WAS the person. It
 * 409s once any user exists, so it is safe to leave wired up.
 */
export function useSetup() {
  ensureApiClientConfigured();
  const queryCache = useQueryCache();

  return useMutation({
    mutation: async (vars: { email: string; password: string; name: string }) =>
      unwrapApiResult(await store3({ body: vars })),
    onSettled: () =>
      Promise.all([
        queryCache.invalidateQueries({ key: ["api-keys"] }),
        queryCache.invalidateQueries({ key: ["settings"] }),
      ]),
  });
}
