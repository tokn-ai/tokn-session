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

/** Keep the same progress line between batches. An ordinary append fits in
 * one batch and should never push the inbox down for a fraction of a second. */
export function detailBacklog(progress: SessionIndexProgress | null) {
  if (!progress || progress.worker_error || progress.activity === "waiting_for_indexer") return null;
  const { batch_size, pending_jobs, failed_jobs, providers } = progress.body;
  if (pending_jobs <= batch_size || failed_jobs === pending_jobs) return null;
  let completed = 0, total = 0;
  for (const row of providers) {
    completed += row.completed_jobs;
    total += row.total_jobs;
  }
  if (!total || completed >= total) return null;
  return { completed, total, detail: `${completed.toLocaleString()} of ${total.toLocaleString()} sessions checked` };
}
