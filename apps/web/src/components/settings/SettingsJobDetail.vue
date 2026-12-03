<script setup lang="ts">
import type { JobItemDto } from "@libris/api-client";

const { open, job } = defineProps<{
  open: boolean;
  job: JobItemDto | null;
}>();

const emit = defineEmits<{
  "update:open": [value: boolean];
}>();

function statusColor(status: string) {
  if (status === "failed") return "error";
  if (status === "active") return "info";
  if (status === "delayed") return "warning";
  if (status === "waiting") return "neutral";
  return "neutral";
}

function formatTimestamp(ts: string | null | undefined) {
  if (!ts) return "-";
  return new Date(ts).toLocaleString();
}

function formatPayload(payload: string) {
  try {
    return JSON.stringify(JSON.parse(payload), null, 2);
  } catch {
    return payload;
  }
}

function formatQueueName(name: string) {
  return name.replace(/-/g, " ").replace(/\b\w/g, (c) => c.toUpperCase());
}
</script>

<template>
  <USlideover
    :open="open"
    side="right"
    :title="job ? `Job ${job.id}` : 'Job Detail'"
    :description="job ? formatQueueName(job.queueName) : ''"
    data-testid="job-detail-slideover"
    @update:open="emit('update:open', $event)"
  >
    <template #body>
      <div v-if="job" class="space-y-5 p-1">
        <!-- Status + Meta -->
        <div class="flex items-center gap-2 flex-wrap">
          <UBadge
            :color="statusColor(job.status)"
            :label="job.status.toUpperCase()"
            variant="subtle"
            data-testid="job-detail-status"
          />
          <UBadge
            :label="formatQueueName(job.queueName)"
            color="neutral"
            variant="subtle"
            size="xs"
          />
          <UBadge
            :label="`${job.attempts} attempt(s)`"
            color="warning"
            variant="subtle"
            size="xs"
          />
        </div>

        <!-- Timestamps -->
        <div class="space-y-1">
          <h3 class="text-sm font-semibold">Timestamps</h3>
          <div class="grid grid-cols-2 gap-x-4 gap-y-1 text-xs text-muted">
            <span>Created</span>
            <span class="text-default" data-testid="job-detail-created">{{
              formatTimestamp(job.createdAt)
            }}</span>
          </div>
        </div>

        <!-- Job Payload -->
        <div class="space-y-1">
          <h3 class="text-sm font-semibold">Payload</h3>
          <pre
            class="rounded-md bg-elevated/50 p-3 text-xs font-mono overflow-x-auto max-h-96 overflow-y-auto"
            data-testid="job-detail-payload"
            >{{ formatPayload(job.payload) }}</pre>
        </div>
      </div>
    </template>
  </USlideover>
</template>
