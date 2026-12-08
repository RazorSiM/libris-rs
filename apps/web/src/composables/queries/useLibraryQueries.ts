import { useQuery } from "@pinia/colada";
import { facets, index5 } from "@libris/api-client";
import { ensureApiClientConfigured, unwrapApiResult } from "~/composables/useApiClient";

export function useLibraryFacetsQuery() {
  ensureApiClientConfigured();

  return useQuery({
    key: ["library", "facets"],
    query: async () => unwrapApiResult(await facets()),
    staleTime: 30_000,
  });
}

export function useLibraryListQuery(params: {
  page: Ref<number>;
  limit: number;
  debouncedSearch: Ref<string>;
  author: Ref<string | undefined>;
  genre: Ref<string | undefined>;
  language: Ref<string | undefined>;
  series: Ref<string | undefined>;
  uploaderId: Ref<string | undefined>;
  sort: Ref<string>;
}) {
  ensureApiClientConfigured();

  return useQuery({
    key: () => [
      "library",
      {
        page: params.page.value,
        q: params.debouncedSearch.value,
        author: params.author.value,
        genre: params.genre.value,
        language: params.language.value,
        series: params.series.value,
        uploaderId: params.uploaderId.value,
        sort: params.sort.value,
      },
    ],
    query: async () =>
      unwrapApiResult(
        await index5({
          query: {
            page: String(params.page.value),
            limit: String(params.limit),
            q: params.debouncedSearch.value || "",
            author: params.author.value || "",
            genre: params.genre.value || "",
            language: params.language.value || "",
            series: params.series.value || "",
            uploaderId: params.uploaderId.value || undefined,
            sort: params.sort.value,
          } as never,
        }),
      ),
    staleTime: 30_000,
  });
}
