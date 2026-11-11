import assert from 'node:assert/strict';
import test from 'node:test';
import {
  categoryLabel, expiredNote, expiresLabel, parseApprovalCounts, parseApprovalList, reasonExcerpt,
  sameCounts, shouldAutoOpen, waitingLabel, REASON_PREVIEW_CHARS, answerFollowUp, outcomeLine, OUTCOME_LINE_MS,
} from '../src/agent-approval.ts';
import type { AgentApproval } from '../src/agent-approval.ts';

const request = (id: string, createdAt: string): AgentApproval => ({
  approvalId: id, method: 'mutate', category: 'erase-mark', summary: `Mark as "To be ERASED": E:\\Work\\${id} (folder)`,
  details: [], reason: 'The user asked', createdAt, expiresAt: '2026-11-11T10:10:00Z',
});

test('the poll count reads get_boot and an app without it shows nothing waiting', () => {
  assert.deepEqual(parseApprovalCounts({ agentApprovals: { pending: 2, revision: 7 } }), { pending: 2, revision: 7 });
  assert.deepEqual(parseApprovalCounts({}), { pending: 0, revision: null });
  assert.deepEqual(parseApprovalCounts({ agentApprovals: { pending: -1, revision: 'x' } }), { pending: 0, revision: null });
  assert.equal(sameCounts({ pending: 1, revision: 3 }, { pending: 1, revision: 3 }), true);
  assert.equal(sameCounts({ pending: 1, revision: 3 }, { pending: 1, revision: 4 }), false, 'a replaced request changes the revision');
});

test('the list keeps complete requests only, oldest first', () => {
  const list = parseApprovalList({ requests: [
    request('b', '2026-11-11T10:01:00Z'), request('a', '2026-11-11T10:00:00Z'),
    { approvalId: 'no-summary', expiresAt: '2026-11-11T10:10:00Z' }, 'junk',
    { ...request('c', '2026-11-11T10:00:00Z'), details: ['E:\\One', 4] },
  ] });
  assert.deepEqual(list.map(item => item.approvalId), ['a', 'c', 'b']);
  assert.deepEqual(list[1]!.details, ['E:\\One']);
  assert.throws(() => parseApprovalList(null), /not understood/);
});

test('wording: indicator, category and expiry', () => {
  assert.equal(waitingLabel(1), '1 AI request waiting');
  assert.equal(waitingLabel(3), '3 AI requests waiting');
  assert.equal(categoryLabel('journal-recovery'), 'Journal recovery');
  assert.equal(categoryLabel('redownload-mark'), 'Redownload mark');
  assert.equal(categoryLabel('something-new'), 'Sensitive change');
  const now = Date.parse('2026-11-11T10:00:00Z');
  assert.equal(expiresLabel('2026-11-11T10:10:00Z', now), 'Expires in 10 minutes');
  assert.equal(expiresLabel('2026-11-11T10:00:30Z', now), 'Expires in less than a minute');
  assert.equal(expiresLabel('2026-11-11T10:00:59Z', now), 'Expires in less than a minute');
  assert.equal(expiresLabel('2026-11-11T10:01:00Z', now), 'Expires in 1 minute');
  assert.equal(expiresLabel('2026-11-11T10:01:59Z', now), 'Expires in 1 minute');
  assert.equal(expiresLabel('2026-11-11T10:09:59Z', now), 'Expires in 9 minutes');
  assert.equal(expiresLabel('2026-11-11T10:00:00Z', now), 'Expiring now');
  // A 10-minute lifetime read as 11 minutes when rounded up.
  assert.equal(expiresLabel('2026-11-11T10:10:00Z', now - 1), 'Expires in 10 minutes');
  assert.equal(expiresLabel('2026-11-11T09:59:00Z', now), 'Expiring now');
  assert.equal(expiresLabel('not a time', now), 'Expires in a few minutes');
});

test('the assistant’s reason is shortened, never rewritten', () => {
  assert.equal(reasonExcerpt('  The user asked.  '), 'The user asked.');
  const long = '猫'.repeat(REASON_PREVIEW_CHARS + 5);
  const excerpt = reasonExcerpt(long);
  assert.equal(Array.from(excerpt).length, REASON_PREVIEW_CHARS + 1);
  assert.ok(excerpt.endsWith('…'));
});

test('the dialog opens by itself only for a new request while the owner is not typing or in another dialog', () => {
  const base = { unannounced: 1, open: false, editing: false, otherDialogOpen: false };
  assert.equal(shouldAutoOpen(base), true);
  assert.equal(shouldAutoOpen({ ...base, unannounced: 0 }), false, 'requests already shown stay behind the indicator');
  assert.equal(shouldAutoOpen({ ...base, editing: true }), false);
  assert.equal(shouldAutoOpen({ ...base, otherDialogOpen: true }), false);
  assert.equal(shouldAutoOpen({ ...base, open: true }), false);
});

test('a request that leaves the list unanswered is reported as expired', () => {
  const a = request('a', '2026-11-11T10:00:00Z'), b = request('b', '2026-11-11T10:01:00Z');
  assert.equal(expiredNote([a, b], [a, b], new Set()), null);
  assert.equal(expiredNote([a, b], [b], new Set(['a'])), null, 'an answered request is not an expiry');
  assert.equal(expiredNote([a, b], [b], new Set()), 'An AI request expired before it was answered. Nothing was changed by it.');
  assert.equal(expiredNote([a, b], [], new Set()), '2 AI requests expired before they were answered. Nothing was changed by them.');
});

test('answering the last request closes the dialog with a toast; Denied is a notice', () => {
  assert.deepEqual(answerFollowUp({ allow: true, summary: 'Start copying', remainingIds: [] }), { closeDialog: true, toast: { text: 'Allowed once: Start copying', kind: 'success' } });
  assert.deepEqual(answerFollowUp({ allow: false, summary: 'Start copying', remainingIds: [] }), { closeDialog: true, toast: { text: 'Denied: Start copying', kind: 'notice' } });
  assert.equal(answerFollowUp({ allow: true, summary: 'Start copying', remainingIds: ['b'] }).closeDialog, false);
  assert.equal(answerFollowUp({ allow: false, summary: '  ', remainingIds: [] }).toast.text, 'Denied: AI request');
});

test('the outcome line shows only for the unchanged list, never beside a different request, for 6 seconds', () => {
  const outcome = { approvalId: 'a', allow: true, at: 1000, pendingIds: ['b'], summary: 'Start copying to F:' };
  assert.equal(outcomeLine(null, ['b'], 1000), null);
  assert.equal(outcomeLine(outcome, ['b'], 1000), 'Allowed once: Start copying to F:. The assistant can repeat exactly that request one time.');
  assert.equal(outcomeLine({ ...outcome, allow: false }, ['b'], 1000 + OUTCOME_LINE_MS - 1), 'Denied: Start copying to F:. Nothing was changed.');
  assert.equal(outcomeLine({ ...outcome, summary: undefined }, ['b'], 1000), 'Allowed once: AI request. The assistant can repeat exactly that request one time.');
  assert.equal(outcomeLine({ ...outcome, summary: 'x'.repeat(300) }, ['b'], 1000), `Allowed once: ${'x'.repeat(120)}…. The assistant can repeat exactly that request one time.`);
  assert.equal(outcomeLine({ ...outcome, summary: 'x'.repeat(120) }, ['b'], 1000), `Allowed once: ${'x'.repeat(120)}. The assistant can repeat exactly that request one time.`);
  assert.equal(outcomeLine(outcome, ['b'], 1000 + OUTCOME_LINE_MS), null);
  assert.equal(outcomeLine(outcome, ['b', 'c'], 1500), null);
  assert.equal(outcomeLine(outcome, ['c'], 1500), null);
  assert.equal(outcomeLine(outcome, [], 1500), null);
  assert.equal(outcomeLine(outcome, ['a', 'b'], 1500), null);
});
