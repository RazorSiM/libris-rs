import { useMutation, useQueryCache } from "@pinia/colada";
import { clear, forgetFailed, pause, resume, retry } from "@libris/api-client";
import { ensureApiClientConfigured, unwrapApiResult } from "~/composables/useApiClient";

export function usePauseQueue() {
  ensureApiClientConfigured();
  const queryCache = useQueryCache();

  return useMutation({
    mutation: async (name: string) => {
      unwrapApiResult(await pause({ path: { name } }));
    },
    onSettled: () => queryCache.invalidateQueries({ key: ["settings", "status"] }),
  });
}

export function useResumeQueue() {
  ensureApiClientConfigured();
  const queryCache = useQueryCache();

  return useMutation({
    mutation: async (name: string) => {
      unwrapApiResult(await resume({ path: { name } }));
    },
    onSettled: () => queryCache.invalidateQueries({ key: ["settings", "status"] }),
  });
}

export function useCleanQueue() {
  ensureApiClientConfigured();
  const queryCache = useQueryCache();

  return useMutation({
    mutation: async (name: string) => {
      unwrapApiResult(await clear({ path: { name } }));
      return {
        success: true,
        queue: name,
        removed: 0,
      };
    },
    onSettled: () =>
      Promise.all([
        queryCache.invalidateQueries({ key: ["settings", "status"] }),
        queryCache.invalidateQueries({ key: ["jobs", "list"] }),
        queryCache.invalidateQueries({ key: ["jobs", "failed"] }),
      ]),
  });
}

export function useDrainQueue() {
  ensureApiClientConfigured();
  const queryCache = useQueryCache();

  return useMutation({
    mutation: async (name: string) => {
      unwrapApiResult(await clear({ path: { name } }));
    },
    onSettled: () =>
      Promise.all([
        queryCache.invalidateQueries({ key: ["settings", "status"] }),
        queryCache.invalidateQueries({ key: ["jobs", "list"] }),
        queryCache.invalidateQueries({ key: ["jobs", "failed"] }),
      ]),
  });
}

export function useRetryJob() {
  ensureApiClientConfigured();
  const queryCache = useQueryCache();

  return useMutation({
    mutation: async (args: { id: string; queueName?: string }) => {
      unwrapApiResult(await retry({ path: { id: args.id } }));
    },
    onSettled: () =>
      Promise.all([
        queryCache.invalidateQueries({ key: ["settings", "status"] }),
        queryCache.invalidateQueries({ key: ["jobs", "list"] }),
        queryCache.invalidateQueries({ key: ["jobs", "failed"] }),
      ]),
  });
}

export function useForgetFailedJob() {
  ensureApiClientConfigured();
  const queryCache = useQueryCache();

  return useMutation({
    mutation: async (id: string) => {
      unwrapApiResult(await forgetFailed({ path: { id } }));
    },
    onSettled: () =>
      Promise.all([
        queryCache.invalidateQueries({ key: ["settings", "status"] }),
        queryCache.invalidateQueries({ key: ["jobs", "failed"] }),
      ]),
  });
}
