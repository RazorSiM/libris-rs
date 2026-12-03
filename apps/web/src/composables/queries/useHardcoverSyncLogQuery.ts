import { useQuery } from "@pinia/colada";
import { syncLog } from "@libris/api-client";
import { ensureApiClientConfigured, unwrapApiResult } from "~/composables/useApiClient";

export function useHardcoverSyncLogQuery(enabled: Ref<boolean>) {
  ensureApiClientConfigured();

  return useQuery({
    key: ["settings", "hardcover-sync-log"],
    query: async () => unwrapApiResult(await syncLog({ query: { limit: "20" } } as never)),
    enabled: () => enabled.value,
    staleTime: 30_000,
  });
}
