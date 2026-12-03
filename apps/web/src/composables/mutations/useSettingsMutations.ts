import { useMutation, useQueryCache } from "@pinia/colada";
import { sync, update3 } from "@libris/api-client";
import { ensureApiClientConfigured, unwrapApiResult } from "~/composables/useApiClient";

type PatchSettingsBody = {
  hardcoverMetadataEnabled?: boolean;
  hardcoverSyncEnabled?: boolean;
};

export function usePatchSettings() {
  ensureApiClientConfigured();
  const queryCache = useQueryCache();

  return useMutation({
    mutation: async (data: PatchSettingsBody) => {
      unwrapApiResult(await update3({ body: data }));
    },
    onSettled: () => queryCache.invalidateQueries({ key: ["settings"] }),
  });
}

export function useTriggerHardcoverSync() {
  ensureApiClientConfigured();
  const queryCache = useQueryCache();

  return useMutation({
    mutation: async () => {
      unwrapApiResult(await sync());
    },
    onSettled: () => queryCache.invalidateQueries({ key: ["settings", "hardcover-status"] }),
  });
}
