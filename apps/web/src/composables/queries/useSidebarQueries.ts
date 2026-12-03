import { useQuery } from "@pinia/colada";
import { count, counts, failed } from "@libris/api-client";
import { ensureApiClientConfigured, unwrapApiResult } from "~/composables/useApiClient";
import { inboxKeys } from "./inboxKeys";

export function useInboxCountQuery() {
  ensureApiClientConfigured();
  const { isAuthenticated } = useAuth();

  return useQuery({
    key: inboxKeys.count(),
    query: async () => unwrapApiResult(await count()),
    enabled: () => isAuthenticated.value,
    staleTime: 30_000,
  });
}

export function useFailedJobsCountQuery() {
  ensureApiClientConfigured();
  const { isAdmin } = useAuth();

  return useQuery({
    key: ["jobs", "failed"],
    query: async () => unwrapApiResult(await failed()),
    enabled: () => isAdmin.value,
    staleTime: 30_000,
  });
}

export function useReadingCountsQuery() {
  ensureApiClientConfigured();
  const { isAuthenticated } = useAuth();

  return useQuery({
    key: ["reading", "counts"],
    query: async () => unwrapApiResult(await counts()),
    enabled: () => isAuthenticated.value,
    staleTime: 30_000,
  });
}
