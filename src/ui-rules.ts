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
