import { computed, onScopeDispose, shallowRef, watch, type Ref } from "vue";
import { api, listenForProjectSync } from "@/api";
import { reportFrontendWarning } from "@/logging";
import type { ProjectSyncState, SyncReport } from "@/types";

export function useProjectSync(projectId: Readonly<Ref<number>>) {
  const report = shallowRef<SyncReport | null>(null);
  const pending = shallowRef<ProjectSyncState | null>(null);
  const completed = shallowRef(false);
  let hideSuccess: ReturnType<typeof setTimeout> | undefined;
  let lastEvent: ProjectSyncState | undefined;

  function showReport(result: SyncReport | null, recent = false) {
    clearTimeout(hideSuccess);
    pending.value = null;
    report.value = result;
    completed.value = recent && !!result && !result.project_path_missing && !result.conflicts?.length;
    if (completed.value) {
      hideSuccess = setTimeout(() => { completed.value = false; }, 3000);
    }
  }

  function applySync(state: ProjectSyncState) {
    // A fast sync (including a zero-second delay) can finish before the IPC
    // response that tells the page which job belongs to the latest edit.
    const event = lastEvent?.job_id === state.job_id ? lastEvent : undefined;
    const current = event ?? state;
    showReport(current.report, !!event);
    if (current.job_id !== null && !current.report) pending.value = current;
  }

  watch(projectId, () => {
    lastEvent = undefined;
    showReport(null);
  });

  const listening = listenForProjectSync((event) => {
    if (event.project_id !== projectId.value || event.job_id === null) return;
    if (event.job_id < (lastEvent?.job_id ?? 0)) return;
    lastEvent = event;
    if (pending.value?.job_id === event.job_id) applySync(event);
  }).catch((error) => {
    reportFrontendWarning("Could not listen for project sync events", error, "useProjectSync");
    return null;
  });

  // A full sync triggered elsewhere can clear the queue without a timer event.
  // Only check the saved state if a job is still outstanding.
  watch(pending, (job, _, onCleanup) => {
    if (!job || job.error) return;
    let stopped = false;
    let timeout: ReturnType<typeof setTimeout>;
    const check = async () => {
      try {
        const state = await api.getProjectSyncState(job.project_id);
        if (stopped || pending.value !== job) return;
        if (state.job_id !== job.job_id || state.error) {
          lastEvent = undefined;
          applySync(state);
          return;
        }
      } catch (error) {
        reportFrontendWarning("Could not refresh project sync state", error, "useProjectSync");
      }
      if (!stopped) timeout = setTimeout(check, 5000);
    };
    timeout = setTimeout(check, 10000);
    onCleanup(() => {
      stopped = true;
      clearTimeout(timeout);
    });
  });

  async function loadSync(id: number) {
    await listening;
    return api.getProjectSyncState(id);
  }

  onScopeDispose(() => {
    clearTimeout(hideSuccess);
    void listening.then((unlisten) => unlisten?.());
  });

  const needsRetry = computed(() =>
    !!(pending.value?.error || report.value?.project_path_missing || report.value?.conflicts?.length),
  );
  return { report, pending, completed, needsRetry, showReport, applySync, loadSync };
}
