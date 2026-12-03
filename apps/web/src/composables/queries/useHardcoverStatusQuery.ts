import { useQuery } from "@pinia/colada";
import { status } from "@libris/api-client";
import { ensureApiClientConfigured, unwrapApiResult } from "~/composables/useApiClient";

export function useHardcoverStatusQuery(credentialConfigured: Ref<boolean>) {
  ensureApiClientConfigured();

  return useQuery({
    key: ["settings", "hardcover-status"],
    query: async () => unwrapApiResult(await status()),
    enabled: () => credentialConfigured.value,
    staleTime: 60_000,
  });
}
