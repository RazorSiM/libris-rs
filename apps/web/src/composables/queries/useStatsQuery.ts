import { useQuery } from "@pinia/colada";
import { show7 } from "@libris/api-client";
import type { MaybeRef } from "vue";
import { ensureApiClientConfigured, unwrapApiResult } from "~/composables/useApiClient";

export function useStatsQuery(year?: MaybeRef<number | undefined>) {
  ensureApiClientConfigured();
  const yearRef = ref(year);

  return useQuery({
    key: () => ["stats", yearRef.value ?? "current"],
    query: async () => {
      const y = yearRef.value;
      return unwrapApiResult(
        await show7(y ? ({ query: { year: String(y) } } as never) : undefined),
      );
    },
    staleTime: 30_000,
  });
}
