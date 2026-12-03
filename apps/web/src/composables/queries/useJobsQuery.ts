import { defineQuery, useQuery } from "@pinia/colada";
import { index4 } from "@libris/api-client";
import { ensureApiClientConfigured, unwrapApiResult } from "~/composables/useApiClient";

export interface JobFilters {
  queue?: string;
  status?: string;
  page: number;
  pageSize: number;
}

export const useJobsQuery = defineQuery(() => {
  ensureApiClientConfigured();
  const { isAdmin } = useAuth();

  const filters = reactive<JobFilters>({
    queue: undefined,
    status: undefined,
    page: 1,
    pageSize: 20,
  });

  const { state, refresh, refetch, ...rest } = useQuery({
    key: () => [
      "jobs",
      "list",
      filters.queue ?? "all",
      filters.status ?? "all",
      filters.page,
      filters.pageSize,
    ],
    query: async () => {
      const query: Record<string, string> = {
        page: String(filters.page),
        limit: String(filters.pageSize),
      };
      if (filters.queue) query.queue = filters.queue;
      if (filters.status) query.status = filters.status;
      return unwrapApiResult(await index4({ query } as never));
    },
    enabled: () => isAdmin.value,
    staleTime: 15_000,
  });

  return {
    ...rest,
    state,
    refresh,
    refetch,
    filters,
  };
});
