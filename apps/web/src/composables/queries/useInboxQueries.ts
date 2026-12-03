import { useQuery } from "@pinia/colada";
import { index3, processing } from "@libris/api-client";
import { ensureApiClientConfigured, unwrapApiResult } from "~/composables/useApiClient";
import { inboxKeys } from "./inboxKeys";

export function useInboxListQuery(params: {
  page: Ref<number>;
  search: Ref<string>;
  sort: Ref<string>;
  limit: number;
}) {
  ensureApiClientConfigured();

  return useQuery({
    key: () => [
      ...inboxKeys.list(),
      {
        page: params.page.value,
        search: params.search.value,
        sort: params.sort.value,
      },
    ],
    query: async () =>
      unwrapApiResult(
        await index3({
          query: {
            page: String(params.page.value),
            limit: String(params.limit),
            q: params.search.value || "",
            sort: params.sort.value,
          } as never,
        }),
      ),
    staleTime: 30_000,
  });
}

export function useInboxProcessingQuery(enabled: Ref<boolean>) {
  ensureApiClientConfigured();

  return useQuery({
    key: inboxKeys.processing(),
    query: async () => {
      const data = unwrapApiResult(await processing());
      return data.processing;
    },
    enabled: () => enabled.value,
    staleTime: 10_000,
  });
}
