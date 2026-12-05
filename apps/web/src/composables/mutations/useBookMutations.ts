import { useMutation, useQueryCache } from "@pinia/colada";
import {
  applyMetadata,
  approve,
  clearReadingStatus,
  destroy3,
  refetch,
  reorganize,
  rescan,
  setReadingStatus,
  update2,
  uploadCover,
} from "@libris/api-client";
import { ensureApiClientConfigured, unwrapApiResult } from "~/composables/useApiClient";
import type { ApproveBookBody, ReadingStatusOverrideBody } from "~/types/book";
import { inboxKeys } from "../queries/inboxKeys";

export function useApproveBook() {
  ensureApiClientConfigured();
  const queryCache = useQueryCache();

  return useMutation({
    mutation: async (vars: { id: string; body: ApproveBookBody }) =>
      unwrapApiResult(
        await approve({
          path: { id: vars.id },
          body: vars.body as never,
        }),
      ),
    onSettled: () =>
      Promise.all([
        queryCache.invalidateQueries({ key: inboxKeys.list() }),
        queryCache.invalidateQueries({ key: inboxKeys.count() }),
        queryCache.invalidateQueries({ key: ["library"] }),
        queryCache.invalidateQueries({ key: ["series"] }),
      ]),
  });
}

export function useDeleteBook() {
  ensureApiClientConfigured();
  const queryCache = useQueryCache();

  return useMutation({
    mutation: async (id: string) => {
      unwrapApiResult(await destroy3({ path: { id } }));
    },
    onSettled: () =>
      Promise.all([
        queryCache.invalidateQueries({ key: ["library"] }),
        queryCache.invalidateQueries({ key: inboxKeys.list() }),
        queryCache.invalidateQueries({ key: inboxKeys.count() }),
        queryCache.invalidateQueries({ key: ["series"] }),
      ]),
  });
}

export function useEditBook() {
  ensureApiClientConfigured();
  const queryCache = useQueryCache();

  return useMutation({
    mutation: async (vars: {
      id: string;
      data: {
        title?: string | null;
        author?: string | null;
        description?: string | null;
        publisher?: string | null;
        publishedYear?: number | null;
        language?: string | null;
        pageCount?: number | null;
        isbn10?: string | null;
        isbn13?: string | null;
        genres?: string[];
        tags?: string[];
        series?: string | null;
        seriesIndex?: number | null;
        coverUrl?: string | null;
      };
    }) => {
      unwrapApiResult(
        await update2({
          path: { id: vars.id },
          body: vars.data,
        }),
      );
    },
    onSettled: (_data, _error, vars) =>
      Promise.all([
        queryCache.invalidateQueries({ key: ["library", vars.id] }),
        queryCache.invalidateQueries({ key: ["library"] }),
        queryCache.invalidateQueries({ key: ["series"] }),
      ]),
  });
}

export function useUploadBookCover() {
  ensureApiClientConfigured();
  const queryCache = useQueryCache();

  return useMutation({
    mutation: async ({ id, file }: { id: string; file: File }) =>
      unwrapApiResult(await uploadCover({ path: { id }, body: { file } })),
    onSuccess: () =>
      Promise.all([
        queryCache.invalidateQueries({ key: ["library"] }),
        queryCache.invalidateQueries({ key: ["series"] }),
      ]),
  });
}

export function useReorganizeBook() {
  ensureApiClientConfigured();

  return useMutation({
    mutation: async (id: string) => {
      unwrapApiResult(await reorganize({ path: { id } }));
    },
  });
}

export function useRescanBook() {
  ensureApiClientConfigured();

  return useMutation({
    mutation: async (id: string) => {
      unwrapApiResult(await rescan({ path: { id } }));
    },
  });
}

export function useRefetchMetadata() {
  ensureApiClientConfigured();

  return useMutation({
    mutation: async (id: string) => {
      unwrapApiResult(await refetch({ path: { id } }));
    },
  });
}

export function useSetReadingStatus() {
  ensureApiClientConfigured();
  const queryCache = useQueryCache();

  return useMutation({
    mutation: async (vars: { id: string; body: ReadingStatusOverrideBody }) =>
      unwrapApiResult(
        await setReadingStatus({
          path: { id: vars.id },
          body: vars.body as never,
        }),
      ),
    onSettled: (_data, _error, vars) =>
      Promise.all([
        queryCache.invalidateQueries({ key: ["library", vars.id] }),
        queryCache.invalidateQueries({ key: ["library"] }),
        queryCache.invalidateQueries({ key: ["reading"] }),
      ]),
  });
}

export function useClearReadingStatus() {
  ensureApiClientConfigured();
  const queryCache = useQueryCache();

  return useMutation({
    mutation: async (id: string) =>
      unwrapApiResult(await clearReadingStatus({ path: { id } })),
    onSettled: (_data, _error, id) =>
      Promise.all([
        queryCache.invalidateQueries({ key: ["library", id] }),
        queryCache.invalidateQueries({ key: ["library"] }),
        queryCache.invalidateQueries({ key: ["reading"] }),
      ]),
  });
}

export function useApplyMetadata() {
  ensureApiClientConfigured();
  const queryCache = useQueryCache();

  return useMutation({
    mutation: async (vars: {
      id: string;
      fields: Record<
        string,
        { source: string; value: string | number | boolean | string[] | null }
      >;
    }) => {
      unwrapApiResult(
        await applyMetadata({
          path: { id: vars.id },
          body: { fields: vars.fields },
        }),
      );
    },
    onSettled: (_data, _error, vars) =>
      Promise.all([
        queryCache.invalidateQueries({ key: ["library", vars.id] }),
        queryCache.invalidateQueries({ key: ["library"] }),
        queryCache.invalidateQueries({ key: ["series"] }),
      ]),
  });
}
