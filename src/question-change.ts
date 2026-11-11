// When the displayed review question is replaced, was it the owner's own action in this window?
// A replacement the owner did not cause must never be acted on by a click meant for the earlier
// question, while a question appearing where none was shown is not a change (pure, unit tested).

/** How long after a question appears or is replaced a click on it is ignored. */
export const QUESTION_CLICK_GUARD_MS = 600;
/** After the owner's action succeeded, a question change within this interval is attributed to it. */
export const OWNER_ACTION_SETTLE_MS = 3000;

/** The owner's action in this window (an answer, skip, scope or scan change) succeeded while
 *  question `fromId` was shown (null when none was); it explains a change until `until`. */
export interface OwnerAction { fromId: string | null; until: number }
export interface ShownQuestion { id: string; path: string }

/**
 * same: nothing changed. owner: the owner's own action here caused it. appeared: a question
 * shows where none was visible. refreshed: the same entry is asked again under a new identity.
 * cleared: no question is shown now. swapped: another entry's question replaced the one shown.
 */
export type QuestionChange = 'same' | 'owner' | 'appeared' | 'refreshed' | 'cleared' | 'swapped';

export interface QuestionTracker {
  shown: ShownQuestion | null;
  /** The question that disappeared without the owner's action, and when. */
  vanished: { question: ShownQuestion; at: number } | null;
  /** Clicks on the question are ignored until then. */
  guardUntil: number;
}
export const NO_QUESTION_TRACKED: QuestionTracker = { shown: null, vanished: null, guardUntil: 0 };

/** Record the outcome of an owner action; a failed action explains nothing. */
export function ownerActionFinished(fromId: string | null, succeeded: boolean, now: number): OwnerAction | null {
  return succeeded ? { fromId, until: now + OWNER_ACTION_SETTLE_MS } : null;
}

function samePath(left: string, right: string): boolean {
  return left.replace(/[\\/]+$/, '').toLowerCase() === right.replace(/[\\/]+$/, '').toLowerCase();
}

export function classifyQuestionChange(tracker: QuestionTracker, next: ShownQuestion | null,
  action: OwnerAction | null, now: number): QuestionChange {
  const previous = tracker.shown;
  if ((previous?.id ?? null) === (next?.id ?? null)) return 'same';
  if (action && action.fromId === (previous?.id ?? null) && now <= action.until) return 'owner';
  if (next === null) return 'cleared';
  if (previous === null) {
    // A question that vanished for less than the click guard and came back as another entry's
    // question was never visibly gone: that is a replacement. A longer gap was visible to the owner.
    const blink = tracker.vanished && now - tracker.vanished.at < QUESTION_CLICK_GUARD_MS;
    return blink && tracker.vanished && !samePath(tracker.vanished.question.path, next.path) ? 'swapped' : 'appeared';
  }
  return samePath(previous.path, next.path) ? 'refreshed' : 'swapped';
}

/** Follow the live question: what kind of change this is and the tracker that results. */
export function trackQuestion(tracker: QuestionTracker, next: ShownQuestion | null, action: OwnerAction | null,
  now: number): { change: QuestionChange; tracker: QuestionTracker } {
  const change = classifyQuestionChange(tracker, next, action, now);
  if (change === 'same') return { change, tracker };
  const guarded = change === 'appeared' || change === 'refreshed' || change === 'swapped';
  return {
    change,
    tracker: {
      shown: next,
      vanished: change === 'cleared' && tracker.shown ? { question: tracker.shown, at: now } : null,
      guardUntil: guarded ? now + QUESTION_CLICK_GUARD_MS : 0,
    },
  };
}

/** Only a replacement by another entry's question is announced and clears the pre-selection. */
export function announcesChange(change: QuestionChange): boolean {
  return change === 'swapped';
}

export function clickAllowed(guardUntil: number, now: number): boolean {
  return now >= guardUntil;
}

/** The one line shown after a question was replaced without the owner's action. */
export function questionChangedNote(path: string): string {
  const name = path.replace(/[\\/]+$/, '').split(/[\\/]/).pop() || path;
  return `The question changed. This is now about ${name}.`;
}
