// When the displayed review question is replaced, was it the owner's own action in this window?
// A replacement the owner did not cause must never be acted on by a click meant for the earlier
// question (pure, unit tested).

/** How long after a question appears or is replaced a click on it is ignored. */
export const QUESTION_CLICK_GUARD_MS = 600;
/** After the owner's action succeeded, a question change within this interval is attributed to it. */
export const OWNER_ACTION_SETTLE_MS = 3000;

/** The owner's action in this window (an answer, skip, scope or scan change) succeeded while
 *  question `fromId` was shown (null when none was); it explains a change until `until`. */
export interface OwnerAction { fromId: string | null; until: number }

export type QuestionChange = 'same' | 'owner' | 'appeared' | 'cleared' | 'swapped';

/** Record the outcome of an owner action; a failed action explains nothing. */
export function ownerActionFinished(fromId: string | null, succeeded: boolean, now: number): OwnerAction | null {
  return succeeded ? { fromId, until: now + OWNER_ACTION_SETTLE_MS } : null;
}

export function classifyQuestionChange(previous: string | null, next: string | null,
  action: OwnerAction | null, now: number): QuestionChange {
  if (previous === next) return 'same';
  if (action && action.fromId === previous && now <= action.until) return 'owner';
  if (next === null) return 'cleared';
  if (previous === null) return 'appeared';
  return 'swapped';
}

/** Until when clicks on the question are ignored after this change (0: not guarded). */
export function clickGuardUntil(change: QuestionChange, now: number, current: number): number {
  if (change === 'same') return current;
  return change === 'appeared' || change === 'swapped' ? now + QUESTION_CLICK_GUARD_MS : 0;
}

export function clickAllowed(guardUntil: number, now: number): boolean {
  return now >= guardUntil;
}

/** The one line shown after a question was replaced without the owner's action. */
export function questionChangedNote(path: string): string {
  const name = path.replace(/[\\/]+$/, '').split(/[\\/]/).pop() || path;
  return `The question changed. This is now about ${name}.`;
}
