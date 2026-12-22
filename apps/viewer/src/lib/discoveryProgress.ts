import { providerLabel } from "./state";
import type { SessionIndexProgress } from "./types";

/** Paths are not necessarily sessions. Only show a denominator once the
 * directory walk has finished, and count sessions after their commit. */
export function discoveryProgress(progress: SessionIndexProgress | null) {
  const scan = progress?.catalog.discovery;
  const provider = progress?.catalog.active_provider;
  if (!scan || !provider || progress.activity !== "catalog") return null;
  const { total_files, checked_files, available_sessions } = scan;
  const label = available_sessions
    ? `${available_sessions.toLocaleString()} ${providerLabel(provider)} ${available_sessions === 1 ? "session" : "sessions"} available`
    : `Finding ${providerLabel(provider)} sessions`;
  const detail = total_files === null
    ? "Finding files"
    : checked_files === total_files
      ? "Verifying sessions and projects"
      : `${checked_files.toLocaleString()} of ${total_files.toLocaleString()} files checked`;
  return { label, detail, total_files, checked_files };
}

/** Keep an active import visible during short checks for live changes. */
export function loadingDetails(progress: SessionIndexProgress) {
  if (progress.worker_error) return false;
  if (progress.activity === "body") return true;
  return progress.activity === "catalog"
    && !progress.catalog.discovery
    && progress.catalog.pending_providers.length === 0
    && progress.body.providers.some(row => row.in_progress);
}

export function detailTotals(progress: SessionIndexProgress) {
  let completed = 0, total = 0;
  for (const row of progress.body.providers) {
    completed += row.completed_jobs;
    total += row.total_jobs;
  }
  return { completed, total };
}

/** Keep the same progress line between commits. Ordinary appends should
 * never push the inbox down for a fraction of a second. */
export function detailBacklog(progress: SessionIndexProgress | null) {
  if (!progress || !loadingDetails(progress)) return null;
  const { batch_size, pending_jobs, failed_jobs } = progress.body;
  if (pending_jobs <= batch_size || failed_jobs === pending_jobs) return null;
  const { completed, total } = detailTotals(progress);
  if (!total || completed >= total) return null;
  return { completed, total, detail: `${completed.toLocaleString()} of ${total.toLocaleString()} sessions checked` };
}
