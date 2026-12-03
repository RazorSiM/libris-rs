import { useMutation, useQueryCache } from "@pinia/colada";
import { destroy4, update } from "@libris/api-client";
import { ensureApiClientConfigured, unwrapApiResult } from "~/composables/useApiClient";

// No "opds": OPDS clients use app passwords now (useApiKeyMutations), not a
// row in service_credentials.
type CredentialService = "kosync" | "hardcover";

export function usePutCredential() {
  ensureApiClientConfigured();
  const queryCache = useQueryCache();

  return useMutation({
    mutation: async (vars: { service: CredentialService; username: string; password: string }) => {
      unwrapApiResult(
        await update({
          path: { service: vars.service },
          body: { username: vars.username, password: vars.password },
        }),
      );
    },
    onSettled: () => queryCache.invalidateQueries({ key: ["settings"] }),
  });
}

export function useDeleteCredential() {
  ensureApiClientConfigured();
  const queryCache = useQueryCache();

  return useMutation({
    mutation: async (service: CredentialService) => {
      unwrapApiResult(await destroy4({ path: { service } }));
    },
    onSettled: () => queryCache.invalidateQueries({ key: ["settings"] }),
  });
}
