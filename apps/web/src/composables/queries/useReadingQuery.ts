import { useQuery } from "@pinia/colada";
import { byStatus } from "@libris/api-client";
import { ensureApiClientConfigured, unwrapApiResult } from "~/composables/useApiClient";

export function useReadingQuery(params: {
  status: Ref<string>;
  page: Ref<number>;
  search: Ref<string>;
  sort: Ref<string>;
  limit: number;
  parseSortParam: (value: string) => { sort: string; order: string };
}) {
  ensureApiClientConfigured();

  return useQuery({
    key: () => [
      "reading",
      params.status.value,
      {
        page: params.page.value,
        search: params.search.value,
        sort: params.sort.value,
      },
    ],
    query: async () => {
      const { sort: sortField, order } = params.parseSortParam(params.sort.value);
      return unwrapApiResult(
        await byStatus({
          path: { status: params.status.value },
          query: {
            page: String(params.page.value),
            limit: String(params.limit),
            search: params.search.value || "",
            sort: sortField,
            order,
          } as never,
        }),
      );
    },
    staleTime: 30_000,
  });
}
