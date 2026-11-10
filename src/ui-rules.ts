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
