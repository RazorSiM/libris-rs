import { useQuery } from "@pinia/colada";
import { index6, show5 } from "@libris/api-client";
import { ensureApiClientConfigured, unwrapApiResult } from "~/composables/useApiClient";

export function useSeriesListQuery(params: { q: Ref<string> }) {
  ensureApiClientConfigured();

  return useQuery({
    key: () => ["series", { q: params.q.value }],
    query: async () =>
      unwrapApiResult(
        await index6({
          query: {
            q: params.q.value || "",
          } as never,
        }),
      ),
    staleTime: 30_000,
  });
}

export function useSeriesDetailQuery(name: Ref<string>) {
  ensureApiClientConfigured();

  return useQuery({
    key: () => ["series", name.value],
    query: async () => unwrapApiResult(await show5({ path: { name: name.value } })),
    staleTime: 30_000,
  });
}
