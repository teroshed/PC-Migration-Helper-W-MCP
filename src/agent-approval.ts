// AI requests that wait for the owner's click (erase marks, backup assertions, mirror
// confirmation, copy start/resume, Auto-copy on, journal recovery): the reply shapes of
// get_boot.agentApprovals and list_agent_approvals, and the small pure decisions around
// the window's indicator and dialog (kept out of App.tsx so they can be unit tested).

export interface ApprovalCounts { pending: number; revision: number | null }
export interface AgentApproval {
  approvalId: string; method: string; category: string; summary: string; details: string[];
  reason: string; createdAt: string; expiresAt: string;
}

export const NO_APPROVALS: ApprovalCounts = { pending: 0, revision: null };
export const REASON_PREVIEW_CHARS = 300;

function record(value: unknown): Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value) ? value as Record<string, unknown> : {};
}

// The count rides on the regular get_boot poll; an older app without it reads as none waiting.
export function parseApprovalCounts(boot: unknown): ApprovalCounts {
  const counts = record(record(boot).agentApprovals);
  const pending = typeof counts.pending === 'number' && Number.isSafeInteger(counts.pending) && counts.pending > 0 ? counts.pending : 0;
  return { pending, revision: typeof counts.revision === 'number' ? counts.revision : null };
}

export function sameCounts(a: ApprovalCounts, b: ApprovalCounts): boolean {
  return a.pending === b.pending && a.revision === b.revision;
}

// Only complete entries are shown; an entry the window cannot describe is never offered for Allow.
// Oldest first, so the request the agent has waited on longest is answered first.
export function parseApprovalList(value: unknown): AgentApproval[] {
  const requests = record(value).requests;
  if (!Array.isArray(requests)) throw new Error('The list of waiting AI requests was not understood.');
  const text = (v: unknown): string => typeof v === 'string' ? v : '';
  return requests.map(record).filter(item => text(item.approvalId) && text(item.summary) && text(item.expiresAt))
    .map(item => ({
      approvalId: text(item.approvalId), method: text(item.method), category: text(item.category), summary: text(item.summary),
      details: Array.isArray(item.details) ? item.details.filter((line): line is string => typeof line === 'string') : [],
      reason: text(item.reason), createdAt: text(item.createdAt), expiresAt: text(item.expiresAt),
    }))
    .sort((a, b) => a.createdAt.localeCompare(b.createdAt) || a.approvalId.localeCompare(b.approvalId));
}

export function waitingLabel(count: number): string {
  return count === 1 ? '1 AI request waiting' : `${count.toLocaleString()} AI requests waiting`;
}

export function categoryLabel(category: string): string {
  switch (category) {
    case 'erase-mark': return 'Erase mark';
    case 'redownload-mark': return 'Redownload mark';
    case 'backup-assertion': return 'Backup assertion';
    case 'mirror-confirmation': return 'Mirror confirmation';
    case 'copy': return 'Copying';
    case 'journal-recovery': return 'Journal recovery';
    default: return 'Sensitive change';
  }
}

// The assistant's stated reason is its own words: shown quoted and shortened, never as the summary.
export function reasonExcerpt(reason: string, limit = REASON_PREVIEW_CHARS): string {
  const characters = Array.from(reason.trim());
  return characters.length > limit ? characters.slice(0, limit).join('').trimEnd() + '…' : characters.join('');
}

export function expiresLabel(expiresAt: string, now: number): string {
  const at = Date.parse(expiresAt);
  if (!Number.isFinite(at)) return 'Expires in a few minutes';
  const remaining = at - now;
  if (remaining <= 0) return 'Expiring now';
  // Rounded down, so a request never claims more time than it has left.
  const minutes = Math.floor(remaining / 60_000);
  if (minutes < 1) return 'Expires in less than a minute';
  return minutes === 1 ? 'Expires in 1 minute' : `Expires in ${minutes} minutes`;
}

// The dialog opens by itself for a request it has not announced yet, unless the owner is
// typing in a field or another dialog is open: then only the header indicator shows it.
export function shouldAutoOpen(input: { unannounced: number; open: boolean; editing: boolean; otherDialogOpen: boolean }): boolean {
  return input.unannounced > 0 && !input.open && !input.editing && !input.otherDialogOpen;
}

// Requests that left the list without the owner answering them in this window expired.
export function expiredNote(previous: readonly AgentApproval[], current: readonly AgentApproval[], answered: ReadonlySet<string>): string | null {
  const remaining = new Set(current.map(item => item.approvalId));
  const expired = previous.filter(item => !remaining.has(item.approvalId) && !answered.has(item.approvalId)).length;
  if (!expired) return null;
  return expired === 1 ? 'An AI request expired before it was answered. Nothing was changed by it.'
    : `${expired} AI requests expired before they were answered. Nothing was changed by them.`;
}

// What the owner's answer does to the dialog. Answering the last waiting request closes it and
// reports the outcome in the toast; with others still waiting the dialog stays open.
export function answerFollowUp(input: { allow: boolean; summary: string; remainingIds: readonly string[] }):
  { closeDialog: boolean; toast: { text: string; kind: 'success' | 'notice' } } {
  const summary = input.summary.trim() || 'AI request';
  return { closeDialog: input.remainingIds.length === 0,
    toast: input.allow ? { text: `Allowed once: ${summary}`, kind: 'success' } : { text: `Denied: ${summary}`, kind: 'notice' } };
}

// The outcome line of an answered request stays only while the list of waiting requests is still
// exactly the one seen when it was set (so it can never sit above a different request) and for 6 seconds.
export const OUTCOME_LINE_MS = 6000;
export interface AnsweredOutcome { approvalId: string; allow: boolean; at: number; pendingIds: readonly string[]; summary?: string }
export const OUTCOME_SUMMARY_CHARS = 120;
export function outcomeLine(outcome: AnsweredOutcome | null, currentIds: readonly string[], now: number): string | null {
  if (!outcome || now - outcome.at >= OUTCOME_LINE_MS || currentIds.includes(outcome.approvalId)) return null;
  if (currentIds.length !== outcome.pendingIds.length || currentIds.some(id => !outcome.pendingIds.includes(id))) return null;
  // The line names the answered request: it sits above the requests that are still waiting.
  const summary = reasonExcerpt(outcome.summary ?? '', OUTCOME_SUMMARY_CHARS) || 'AI request';
  return outcome.allow ? `Allowed once: ${summary}. The assistant can repeat exactly that request one time.` : `Denied: ${summary}. Nothing was changed.`;
}
