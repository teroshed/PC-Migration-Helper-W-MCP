import type { CopyState, Operation } from './model.ts';
// Small pure UI decisions kept out of the components so they can be unit tested.

export interface NoteEditState { editable: boolean; reason: string | null }

// The note box may be edited only when the saved note for the selected path was actually
// loaded, or when the user already has unsaved typing for it (never freeze mid-edit).
export function noteEditState(input: { readOnly: boolean; selectedPath: string | null; detailsPath: string | null | undefined; detailsLoading: boolean; hasDraft: boolean }): NoteEditState {
  if (input.readOnly || !input.selectedPath) return { editable: false, reason: null };
  if (input.hasDraft) return { editable: true, reason: null };
  if (input.detailsPath === input.selectedPath) return { editable: true, reason: null };
  if (input.detailsLoading) return { editable: false, reason: null };
  return { editable: false, reason: 'Note unavailable: details could not be read. Retry by reselecting the item.' };
}

// Undo is plain Ctrl+Z only: not Ctrl+Shift+Z (redo), not Alt/Meta combinations, not held-key repeat.
export function isUndoShortcut(event: { ctrlKey: boolean; shiftKey: boolean; altKey: boolean; metaKey: boolean; repeat: boolean; key: string }): boolean {
  return event.ctrlKey && !event.shiftKey && !event.altKey && !event.metaKey && !event.repeat && event.key.toLowerCase() === 'z';
}

// Toast messages are either a confirmation (`success`, auto-dismissed) or something the
// user must read (`notice`: did not happen, needs action, or failed; stays until dismissed).
export type MessageKind = 'success' | 'notice';
export const SUCCESS_TOAST_MS = 6000;
// Delay before a toast dismisses itself, or null when it must not (notice, or hovered/focused).
export function toastDismissDelay(kind: MessageKind, held: boolean): number | null {
  return kind === 'success' && !held ? SUCCESS_TOAST_MS : null;
}

// Lists that render only the first part of a larger set must say so.
export function cappedListNote(shown: number, total: number, noun: string, fullListPath = ''): string | null {
  if (shown <= 0 || !(total > shown)) return null;
  const note = `Showing the first ${shown.toLocaleString()} of ${total.toLocaleString()} ${noun}.`;
  return fullListPath ? `${note} Full list: ${fullListPath}` : note;
}

// An entry whose name the app cannot handle is listed but cannot be marked, group-selected,
// previewed as a folder or given a note; it can still be selected so its details show why.
export interface EntryActionState { canMark: boolean; canGroupSelect: boolean; canPreview: boolean; canNote: boolean; reason: string | null }
export const UNSUPPORTED_NAME_REASON = 'This name cannot be reviewed or saved. It needs attention outside the app.';
export function entryActionState(entry: { unsupportedName?: boolean; problem?: string | null } | null | undefined): EntryActionState {
  if (!entry?.unsupportedName) return { canMark: true, canGroupSelect: true, canPreview: true, canNote: true, reason: null };
  return { canMark: false, canGroupSelect: false, canPreview: false, canNote: false, reason: entry.problem || UNSUPPORTED_NAME_REASON };
}

// Copy panel: failures and deliberate policy skips are reported apart, so a pass that skipped
// links, cloud-only files or app files never reads as "everything copied".
export interface CopyCounts { copied: number; skipped: number; failed: number; skippedByPolicy?: number }
export function copyCountsLine(counts: CopyCounts): string {
  const policy = counts.skippedByPolicy ?? 0;
  return `${counts.copied} copied · ${counts.skipped} already present${policy > 0 ? ` · ${policy} skipped by policy` : ''} · ${counts.failed} failed`;
}
// Files copied without their Windows "downloaded from the internet" label. Not an issue and not a skip.
export function zoneLabelsLine(count: number): string | null {
  if (!(count > 0)) return null;
  return count === 1
    ? "1 downloaded file was copied without its Windows 'from the internet' label."
    : `${count.toLocaleString('en-US')} downloaded files were copied without their Windows 'from the internet' label.`;
}
// Entries listed under "issues" are failures plus policy skips.
export function copyIssueTotal(failed: number, skippedByPolicy = 0): number {
  return failed + skippedByPolicy;
}
// The backend's in-memory issue entries carry no kind; these are its three exact skip messages
// (LINK_SKIP, APP_SKIP_PLAN, APP_SKIP_COPY in copy_queue.rs). An explicit kind on an entry wins.
export const POLICY_SKIP_MESSAGES = [
  'Links, reparse paths and offline data are outside the copy scope',
  'App artifacts are outside the copy scope',
  'This entry is excluded from migration copying.',
];
export function copyIssueKind(entry: { kind?: string | null; problem: string }): 'skipped' | 'failed' {
  if (entry.kind === 'skipped' || entry.kind === 'failed') return entry.kind;
  return POLICY_SKIP_MESSAGES.includes(entry.problem) ? 'skipped' : 'failed';
}
// Plain statement shown once a pass has finished with policy skips; null when nothing was skipped.
export function copyFinishedNote(phase: string, skippedByPolicy: number, failed: number): string | null {
  if ((phase !== 'complete' && phase !== 'partial') || !(skippedByPolicy > 0)) return null;
  const lead = phase === 'partial' || failed > 0 ? 'Finished with failures.' : 'Finished.';
  return `${lead} ${skippedByPolicy.toLocaleString()} ${plural(skippedByPolicy, 'entry was', 'entries were')} skipped on purpose (links, cloud-only files, app files) and ${plural(skippedByPolicy, 'is', 'are')} listed in the log.`;
}

// After a pass the bar shows one summary line; the longer informational lines live in the details popover.
export interface CopyPassStatus {
  phase: string; copied: number; skipped: number; failed: number; skippedByPolicy: number;
  issueLog?: string; issueLogProblem?: string; pauseReason?: string;
}
export function copyPassSummary(status: CopyPassStatus): { text: string; warning: boolean; title?: string } | null {
  const { phase, copied, skipped, failed, skippedByPolicy } = status;
  if (phase !== 'complete' && phase !== 'partial' && phase !== 'paused' && phase !== 'failed') return null;
  const warning = phase === 'partial' || phase === 'failed' || failed > 0;
  const reason = phase === 'paused' ? status.pauseReason : undefined;
  const lead = phase === 'paused' ? (reason ? 'Paused: a decision inside this copy changed' : 'Paused') : warning ? 'Finished with failures' : 'Finished';
  const parts = [lead, `${copied.toLocaleString('en-US')} copied`, `${skipped.toLocaleString('en-US')} already present`];
  if (skippedByPolicy > 0) parts.push(`${skippedByPolicy.toLocaleString('en-US')} skipped on purpose`);
  parts.push(`${failed.toLocaleString('en-US')} failed`);
  const text = parts.join(' · ');
  return reason ? { text, warning, title: `${text} · ${reason}` } : { text, warning };
}
// Informational lines that used to sit in the bar after a pass; each is null when it does not apply.
// The "downloaded files copied without their label" line is already in the popover (zoneLabelsLine).
export function copyPassDetailLines(status: CopyPassStatus, copying: boolean, hasProblem: boolean) {
  return {
    finishedNote: copyFinishedNote(status.phase, status.skippedByPolicy, status.failed),
    pausedNote: status.phase === 'paused' && !hasProblem ? status.pauseReason || 'Copy paused. You can start another pass or close the window.' : null,
    logPath: status.issueLog && copyIssueTotal(status.failed, status.skippedByPolicy) > 0 && !copying ? status.issueLog : null,
    logProblem: status.issueLogProblem || null,
  };
}
// The backend's note for a job with no worker status; it is long, so the bar keeps it to one line.
export const RESTART_NOTICE_PREFIX = 'This job has no current worker status.';
export function isRestartNotice(problem: string | null | undefined): boolean {
  return Boolean(problem?.startsWith(RESTART_NOTICE_PREFIX));
}

// Known-folder search returns at most this many results (see the Search known folders button).
export const KNOWN_SEARCH_LIMIT = 500;
export function knownResultsFooter(count: number | null): string {
  if (count === null) return 'Searching…';
  if (count >= KNOWN_SEARCH_LIMIT) return `First ${KNOWN_SEARCH_LIMIT.toLocaleString()} results`;
  return `${count.toLocaleString()} ${plural(count, 'result', 'results')}`;
}

// Singular/plural noun for a count: "1 entry", "2 entries". Callers format the number themselves.
export function plural(count: number, one: string, many: string): string {
  return count === 1 ? one : many;
}

// Listings are paged 100 entries at a time (the pager in FolderColumns uses the same size).
export const LISTING_PAGE_SIZE = 100;
// A listing that came back empty although matching entries exist means the requested page is past
// the end (the result set shrank). Returns the last valid page to move to, or null to stay put.
export function clampedPage(requestedPage: number, entryCount: number, total: number, pageSize = LISTING_PAGE_SIZE): number | null {
  if (entryCount > 0 || !(total > 0) || !(requestedPage > 0)) return null;
  const lastPage = Math.ceil(total / pageSize) - 1;
  return requestedPage > lastPage ? lastPage : null;
}

// EZ review: the app may suggest To Redownload / To be ERASED, but must never pre-select them,
// so a bare click on the primary button cannot save a destructive-sounding decision nobody picked.
export const NEVER_PRESELECT = ['redownload', 'erase'] as const;
// What is selected when a question is shown: a past answer, else the owner's own pick, else the
// suggestion (unless it is one of NEVER_PRESELECT). null means nothing is selected.
export function initialSelection<T extends string>(suggested: T | null | undefined, pastChoice: T | null | undefined, draft: T | null | undefined): T | null {
  if (pastChoice) return pastChoice;
  if (draft) return draft;
  if (!suggested || (NEVER_PRESELECT as readonly string[]).includes(suggested)) return null;
  return suggested;
}

export interface EzPrimaryState {
  working: boolean; locked: boolean; past: boolean; live: boolean; manualConfirmation: boolean;
  choice: string | null; choiceLabel: string | null;
}
// Label and disabled state of the EZ review primary button; the label says what the click does.
export function ezPrimaryButton(state: EzPrimaryState): { label: string; disabled: boolean } {
  if (state.past) return { label: 'Next question', disabled: state.working };
  if (!state.live) return { label: 'Next', disabled: true };
  if (state.manualConfirmation) return { label: 'Compare backup', disabled: state.working || state.locked };
  if (!state.choice) return { label: 'Choose a decision', disabled: true };
  const label = state.choice === 'children' ? 'Queue children for review and continue'
    : 'Save “' + (state.choiceLabel ?? state.choice) + '” and continue';
  return { label, disabled: state.working || state.locked };
}

// "N handled" in EZ review counts every answered question, not just the capped history list.
export function ezHandledLabel(handled: number): string {
  return handled > 0 ? handled.toLocaleString() + ' handled' : 'One question at a time';
}

// Visible text of the AI Assistance approve button; also used as its aria-label/title.
export function approveButtonText(statusLabel: string, adaptive: boolean): string {
  return adaptive ? `Approve keep: ${statusLabel}` : `Approve: ${statusLabel}`;
}

// Plain-words description of a queued edit, used to confirm discarding a save that keeps failing.
export interface OperationDescription { kind: 'mark' | 'note' | 'view position' | 'group mark' | 'undo' | 'other'; summary: string; paths: string[]; detail: string | null }
export const NOTE_PREVIEW_CHARS = 120;
export function describeOperation(operation: Operation, statusLabel: (status: string) => string): OperationDescription {
  switch (operation.type) {
    case 'classify':
      return { kind: 'mark', summary: `Mark “${statusLabel(operation.status)}”`, paths: [operation.path], detail: null };
    case 'assistAnswer':
      return { kind: 'mark', summary: `Mark “${statusLabel(operation.status)}” (answer in assisted review)`, paths: [operation.path], detail: null };
    case 'note': {
      const text = operation.notes;
      return { kind: 'note', summary: text ? 'Note' : 'Cleared note', paths: [operation.path],
        detail: text ? (text.length > NOTE_PREVIEW_CHARS ? text.slice(0, NOTE_PREVIEW_CHARS) + '…' : text) : null };
    }
    case 'view':
      return { kind: 'view position', summary: 'View position (scroll, selection or filter); it carries no decision', paths: [], detail: null };
    case 'bulkClassify':
      return { kind: 'group mark', summary: `Group mark “${statusLabel(operation.status)}” on ${operation.targets.length} ${plural(operation.targets.length, 'entry', 'entries')}`,
        paths: operation.targets.map(target => target.path), detail: null };
    case 'undoGroup':
      return { kind: 'undo', summary: 'Undo of a group mark', paths: [], detail: null };
    case 'undo':
      return { kind: 'undo', summary: 'Undo of the latest change', paths: [], detail: null };
    default: {
      const path = 'path' in operation && typeof operation.path === 'string' ? [operation.path] : [];
      return { kind: 'other', summary: `Other change (${operation.type})`, paths: path, detail: null };
    }
  }
}

// Suffix (and tooltip) after a "Migrate now" label. Only a known copy state may be stated:
// when the backend sent none, the app does not know and must not claim "pending".
// A link or junction that only inherits its folder's mark was skipped on purpose by the copy, so it
// never reads "copy checked" (or "pending").
export const LINK_NOT_COPIED_TOOLTIP = 'Links and junctions are not followed or copied. This one is listed in the copy pass log as skipped.';
export function migrateNowCopySuffix(copyState: CopyState | undefined, context?: { kind?: string; inheritedFrom?: string | null }): { suffix: string; tooltip: string | null } {
  if (context?.kind === 'link' && context.inheritedFrom) return { suffix: ' · link, not copied', tooltip: LINK_NOT_COPIED_TOOLTIP };
  if (copyState === 'checked') return { suffix: ' · checked in last pass', tooltip: 'The last pass checked this mark. Later edits at the destination need a fresh comparison. Use a manual copy pass before retiring the source.' };
  if (copyState === 'policy-gaps') return { suffix: ' · skipped items', tooltip: 'Some items were excluded by copy policy. Review the skipped paths before relying on this copy.' };
  if (copyState === 'checking') return { suffix: ' · checking', tooltip: 'A copy or comparison is in progress. The result is pending.' };
  if (copyState === 'incomplete') return { suffix: ' · incomplete copy', tooltip: 'The latest copy attempt left work unresolved. Review the copy issues and retry.' };
  if (copyState === 'recheck-required') return { suffix: ' · recheck needed', tooltip: 'The previous pass cannot establish current coverage. Run a fresh copy check.' };
  if (copyState === 'pending') return { suffix: ' · pending', tooltip: null };
  return { suffix: '', tooltip: null };
}

// "Already on F:" and manual confirmations on a folder are rechecked by names, sizes and dates;
// generated folders the app deliberately does not read are outside that check, and the panel says so.
export const GENERATED_FOLDERS_NOTE = 'Checked by names, sizes and dates. Generated folders (node_modules, caches, build output) are not read and not part of this check.';
export function showsGeneratedFoldersNote(status: string, kind: string | null | undefined): boolean {
  return kind === 'folder' && (status === 'on-external' || status === 'manual-confirmed');
}

// Row button name: an entry that cannot be previewed (unsupported name) is only selected by its row
// button, so it must not be announced as "Preview folder".
export function entryRowActionName(kind: string, canPreview: boolean): string {
  return kind === 'folder' && canPreview ? 'Preview folder' : kind === 'folder' ? 'Review folder' : 'Review file';
}
// Full text of the "Unsupported name" marker (its visible text can be cut short by the row width).
export function unsupportedMarkerLabel(reason: string): string {
  return `Unsupported name: ${reason}`;
}

// The saved review state and decisions can only name paths the backend normalizer accepts. This
// mirrors it (filesystem::normalize): a path with a "." or ".." segment, a segment ending in a
// space or a period, or a ":" after the drive prefix is rejected there, so it must never be sent
// in a view operation, get_details or any other invoke.
export function isPersistablePath(path: string | null | undefined): path is string {
  if (typeof path !== 'string') return false;
  const p = path.replaceAll('/', '\\');
  if (p.length < 3 || p[1] !== ':' || p[2] !== '\\' || !/^[a-z]$/i.test(p.charAt(0))) return false;
  if (p.slice(2).includes(':')) return false;
  return !p.split('\\').some(segment => segment === '..' || segment === '.' || segment.endsWith(' ') || segment.endsWith('.'));
}
export function persistablePathOrNull(path: string | null | undefined): string | null {
  return isPersistablePath(path) ? path : null;
}
// May this listing entry be written to the saved view, marked or fetched from the backend?
export function canPersistEntry(entry: { path: string; unsupportedName?: boolean }): boolean {
  return !entry.unsupportedName && isPersistablePath(entry.path);
}
// Removes every unpersistable path from a saved-view patch. An unpersistable selection is dropped
// (the saved view keeps its previous selection), or cleared when the patch also changes folder.
export interface PersistableViewPatch { path?: string; selectedPath?: string | null; revealPath?: string | null; previewColumns?: { path: string }[]; recentPaths?: string[] }
export function persistableViewPatch<T extends PersistableViewPatch>(patch: T): T {
  const next: T = { ...patch };
  if (typeof next.selectedPath === 'string' && !isPersistablePath(next.selectedPath)) {
    if (next.path !== undefined) next.selectedPath = null;
    else delete next.selectedPath;
  }
  if (typeof next.revealPath === 'string' && !isPersistablePath(next.revealPath)) next.revealPath = null;
  if (next.previewColumns) {
    const bad = next.previewColumns.findIndex(column => !isPersistablePath(column.path));
    if (bad >= 0) next.previewColumns = next.previewColumns.slice(0, bad);
  }
  if (next.recentPaths) next.recentPaths = next.recentPaths.filter(isPersistablePath);
  return next;
}
// The path whose details are read from the backend, or null when none may be requested.
export function detailsFetchPath(selectedPath: string | null | undefined): string | null {
  return persistablePathOrNull(selectedPath);
}
// What the details panel shows for a selected entry whose name the app cannot save: read from the
// listing entry itself, never from the backend.
export function unsupportedSelectionPanel(entry: { name: string; kind: string; unsupportedName?: boolean; problem?: string | null } | null | undefined): { name: string; kind: string; problem: string } | null {
  if (!entry?.unsupportedName) return null;
  return { name: entry.name, kind: entry.kind, problem: entry.problem || UNSUPPORTED_NAME_REASON };
}

// The copy queue is polled; the visible listings and the selected entry's details carry the
// copy state (checked / pending), so they are re-read once when a pass stops, never per poll.
const COPY_RUNNING_PHASES: readonly string[] = ['planning', 'running', 'copying', 'stopping'];
const COPY_FINISHED_PHASES: readonly string[] = ['complete', 'partial', 'paused', 'failed'];
export function copyPassFinished(previousPhase: string | null | undefined, nextPhase: string | null | undefined): boolean {
  return Boolean(previousPhase && nextPhase) && COPY_RUNNING_PHASES.includes(previousPhase as string) && COPY_FINISHED_PHASES.includes(nextPhase as string);
}
