import { STATUSES } from './model.ts';
import type { Status } from './model.ts';
// EZ review answers: which decisions a question offers, what the owner is told about decisions
// already saved inside a folder, and how a refused stale answer reads (pure, unit tested).

export type Choice = Status | 'children';
export interface ChildDecisions { total: number; statuses: Partial<Record<Status, number>> }

// Every question offers the same decisions, including one asked while the inventory still runs
// and a model-suggested folder: Needs attention is not an answer, and a confirmed manual
// backup has its own question. A folder can also send its children for review.
export function choicesFor(question: { manualConfirmation: boolean; kind: 'file' | 'folder' }): Choice[] {
  if (question.manualConfirmation) return [];
  const choices: Choice[] = STATUSES.filter(status => status !== 'attention' && status !== 'manual-confirmed');
  if (question.kind === 'folder') choices.push('children');
  return choices;
}

export function parseChildDecisions(value: unknown): ChildDecisions | null {
  if (typeof value !== 'object' || value === null || Array.isArray(value)) return null;
  const data = value as Record<string, unknown>;
  const statuses: Partial<Record<Status, number>> = {};
  const counts = typeof data.statuses === 'object' && data.statuses !== null ? data.statuses as Record<string, unknown> : {};
  for (const status of STATUSES) {
    const count = counts[status];
    if (typeof count === 'number' && Number.isSafeInteger(count) && count > 0) statuses[status] = count;
  }
  const total = typeof data.total === 'number' && Number.isSafeInteger(data.total) && data.total > 0 ? data.total : 0;
  return { total, statuses };
}

// Decisions saved inside a folder keep winning over a folder answer. Before and after a folder
// answer the owner is told which of them differ from the chosen decision; null when none do.
export function childDecisionNote(choice: Choice | null, children: ChildDecisions | null | undefined,
  label: (status: Status) => string): string | null {
  if (!choice || choice === 'children' || !children) return null;
  const differing = STATUSES.flatMap(status => {
    const count = children.statuses[status] ?? 0;
    return status !== choice && count > 0 ? [{ status, count }] : [];
  });
  const total = differing.reduce((sum, item) => sum + item.count, 0);
  if (!total) return null;
  const parts = differing.map(item => `${item.count.toLocaleString()} ${label(item.status)}`).join(', ');
  return `${total === 1 ? '1 entry inside keeps its own decision' : `${total.toLocaleString()} entries inside keep their own decisions`}: ${parts}.`;
}

// The native refusals for an answer to a question that changed or was answered meanwhile. Nothing
// was saved and the refreshed question is shown, so the owner reads one plain sentence.
export const QUESTION_CHANGED = 'This folder changed while the question was open; here is the updated question.';
export const ALREADY_ANSWERED = 'This question was already answered, so nothing was changed. Here is the next question.';
// An answer sent while something else was saved (an agent's decision, another window's edit):
// the revision check refused it and the window re-reads the interview without retrying.
export const SAVED_MEANWHILE = 'Something else was saved while this question was open, so your answer was not applied. Here is the current question.';
export function staleAnswerNote(error: string): string | null {
  if (error.includes(QUESTION_CHANGED)) return QUESTION_CHANGED;
  if (error.includes(ALREADY_ANSWERED)) return ALREADY_ANSWERED;
  if (error.includes(SAVED_MEANWHILE)) return SAVED_MEANWHILE;
  return null;
}
