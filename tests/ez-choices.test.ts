import assert from 'node:assert/strict';
import test from 'node:test';
import { ALREADY_ANSWERED, childDecisionNote, choicesFor, parseChildDecisions, QUESTION_CHANGED, SAVED_MEANWHILE, staleAnswerNote } from '../src/ez-choices.ts';
import { initialSelection } from '../src/ui-rules.ts';

const label = (status: string): string => ({ 'migrate-now': 'Migrate now', 'manual-pending': 'Manual backup', erase: 'To be ERASED' } as Record<string, string>)[status] ?? status;

test('every question offers the full set of decisions, early and model-suggested folders included', () => {
  const full = ['migrate-now', 'last-moment', 'redownload', 'erase', 'on-external', 'manual-pending'];
  assert.deepEqual(choicesFor({ manualConfirmation: false, kind: 'file' }), full);
  assert.deepEqual(choicesFor({ manualConfirmation: false, kind: 'folder' }), [...full, 'children']);
  assert.deepEqual(choicesFor({ manualConfirmation: true, kind: 'folder' }), []);
});

test('To be ERASED and To Redownload are offered but never pre-selected', () => {
  assert.equal(initialSelection('erase', null, null), null);
  assert.equal(initialSelection('redownload', null, null), null);
  assert.equal(initialSelection('erase', null, 'erase'), 'erase', 'the owner’s own pick stays');
});

test('decisions saved inside a folder that a folder answer will not replace are named', () => {
  const children = parseChildDecisions({ total: 4, statuses: { 'migrate-now': 2, 'manual-pending': 1, erase: 1, junk: 9 } });
  assert.deepEqual(children, { total: 4, statuses: { 'migrate-now': 2, 'manual-pending': 1, erase: 1 } });
  assert.equal(childDecisionNote('erase', children, label), '3 entries inside keep their own decisions: 2 Migrate now, 1 Manual backup.');
  assert.equal(childDecisionNote('manual-pending', { total: 1, statuses: { erase: 1 } }, label), '1 entry inside keeps its own decision: 1 To be ERASED.');
  assert.equal(childDecisionNote('erase', { total: 1, statuses: { erase: 1 } }, label), null, 'the same decision needs no note');
  assert.equal(childDecisionNote('children', children, label), null);
  assert.equal(childDecisionNote(null, children, label), null);
  assert.equal(childDecisionNote('erase', null, label), null);
  assert.equal(parseChildDecisions('nope'), null);
});

test('a refused stale answer reads as one plain sentence', () => {
  assert.equal(staleAnswerNote(`Error: ${QUESTION_CHANGED}`), QUESTION_CHANGED);
  assert.equal(staleAnswerNote(ALREADY_ANSWERED), ALREADY_ANSWERED);
  assert.equal(staleAnswerNote('Mark rejected before save: access denied'), null);
});

test('an answer refused for a newer saved state says what happened to the question', () => {
  assert.equal(staleAnswerNote(SAVED_MEANWHILE), SAVED_MEANWHILE);
  assert.equal(staleAnswerNote(`Error: ${ALREADY_ANSWERED}`), ALREADY_ANSWERED);
  // Other save paths keep their own message.
  assert.equal(staleAnswerNote('The app has newer saved state. Reload before editing; your edit was not applied.'), null);
});
