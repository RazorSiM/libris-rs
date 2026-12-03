import { useQuery } from "@pinia/colada";
import { show3 } from "@libris/api-client";
import { ensureApiClientConfigured, unwrapApiResult } from "~/composables/useApiClient";
import type { MetadataSource } from "~/types/book";
import { inboxKeys } from "./inboxKeys";

export function useInboxDetailQuery(id: string, enabled: Readonly<Ref<boolean>> = ref(true)) {
  ensureApiClientConfigured();

  return useQuery({
    key: () => inboxKeys.detail(id),
    query: async () => {
      const json = unwrapApiResult(await show3({ path: { id } }));
      return {
        ...json,
        candidates: json.candidates.map((c) => ({
          ...c,
          source: c.source as MetadataSource,
          normalized: c.normalized as Record<string, unknown>,
        })),
      };
    },
    enabled: () => enabled.value,
    staleTime: 30_000,
  });
}
