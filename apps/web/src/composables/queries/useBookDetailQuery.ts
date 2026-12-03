import { useQuery } from "@pinia/colada";
import { candidates, progress, show4 } from "@libris/api-client";
import { ensureApiClientConfigured, unwrapApiResult } from "~/composables/useApiClient";

export function useBookDetailQuery(id: Ref<string>) {
  ensureApiClientConfigured();

  return useQuery({
    key: () => ["library", id.value],
    query: async () => unwrapApiResult(await show4({ path: { id: id.value } })),
    staleTime: 30_000,
  });
}

/**
 * Metadata candidates fetched for a book from external sources.
 *
 * Event-triggered rather than key-driven: nothing wants these until the
 * pipeline announces `book:metadata-ready`, so the query stays disabled and the
 * caller drives it with `refetch()`. It is still a query, so the response is
 * cached under the book's own key and dropped by the same
 * `invalidateQueries({ key: ["library", id] })` that every book mutation
 * already issues — rather than sitting in a component-local ref that nothing
 * can invalidate and no second caller can share.
 */
export function useBookCandidatesQuery(id: MaybeRefOrGetter<string>) {
  ensureApiClientConfigured();

  return useQuery({
    key: () => ["library", toValue(id), "candidates"],
    query: async () => unwrapApiResult(await candidates({ path: { id: toValue(id) } })),
    enabled: false,
  });
}

export function useBookProgressQuery(id: Ref<string>) {
  ensureApiClientConfigured();

  return useQuery({
    key: () => ["library", id.value, "progress"],
    query: async () => unwrapApiResult(await progress({ path: { id: id.value } })),
    staleTime: 30_000,
  });
}
