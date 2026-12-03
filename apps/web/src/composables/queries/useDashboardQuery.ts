import { useQuery } from "@pinia/colada";
import { show2 } from "@libris/api-client";
import { ensureApiClientConfigured, unwrapApiResult } from "~/composables/useApiClient";

export function useDashboardQuery() {
  ensureApiClientConfigured();

  return useQuery({
    key: ["dashboard"],
    query: async () => unwrapApiResult(await show2()),
    staleTime: 30_000,
  });
}
