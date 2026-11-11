import assert from 'node:assert/strict';
import test from 'node:test';
import { announcesChange, classifyQuestionChange, clickAllowed, NO_QUESTION_TRACKED, ownerActionFinished, questionChangedNote,
  trackQuestion, OWNER_ACTION_SETTLE_MS, QUESTION_CLICK_GUARD_MS } from '../src/question-change.ts';
import type { QuestionTracker } from '../src/question-change.ts';
import { initialSelection } from '../src/ui-rules.ts';

const A = { id: 'a1', path: 'C:\\Data\\LeafA' };
const B = { id: 'b1', path: 'C:\\Data\\LeafB' };
const showing = (question: typeof A): QuestionTracker => ({ shown: question, vanished: null, guardUntil: 0 });
// What the window pre-selects for a question whose suggestion is Last Moment.
const selection = (announced: boolean) => initialSelection<string>(announced ? null : 'last-moment', null, null);

test('a first question where none was shown is not a change: no notice, normal pre-selection, clicks guarded', () => {
  const now = 10_000;
  const { change, tracker } = trackQuestion(NO_QUESTION_TRACKED, B, null, now);
  assert.equal(change, 'appeared');
  assert.equal(announcesChange(change), false, 'no notice');
  assert.equal(selection(announcesChange(change)), 'last-moment', 'the keep suggestion may be pre-selected');
  assert.equal(initialSelection<string>('erase', null, null), null, 'never erase or redownload');
  assert.equal(clickAllowed(tracker.guardUntil, now + 100), false, 'a click already in flight is ignored');
  assert.equal(clickAllowed(tracker.guardUntil, now + QUESTION_CLICK_GUARD_MS), true);
});

test('another entry replacing the shown question without the owner is announced and selects nothing', () => {
  const now = 10_000;
  const { change, tracker } = trackQuestion(showing(A), B, null, now);
  assert.equal(change, 'swapped');
  assert.equal(announcesChange(change), true);
  assert.equal(selection(true), null, 'nothing selected until the owner picks');
  assert.equal(clickAllowed(tracker.guardUntil, now + 100), false);
  assert.equal(questionChangedNote(B.path), 'The question changed. This is now about LeafB.');
});

test('A, then no question, then B: a replacement only when the gap was too short to see', () => {
  const start = 10_000;
  const gone = trackQuestion(showing(A), null, null, start);
  assert.equal(gone.change, 'cleared');
  // Back within the click guard as another entry: the owner never saw it go.
  assert.equal(trackQuestion(gone.tracker, B, null, start + QUESTION_CLICK_GUARD_MS - 1).change, 'swapped');
  // Visibly gone first (no question, needs-scan or complete shown): B simply appears.
  assert.equal(trackQuestion(gone.tracker, B, null, start + QUESTION_CLICK_GUARD_MS).change, 'appeared');
  // The same entry coming straight back is not a replacement.
  assert.equal(trackQuestion(gone.tracker, { ...A, id: 'a2' }, null, start + 10).change, 'appeared');
});

test('the same entry asked again under a new identity is not announced but is guarded', () => {
  const now = 10_000;
  const { change, tracker } = trackQuestion(showing(A), { id: 'a2', path: 'c:\\data\\leafa\\' }, null, now);
  assert.equal(change, 'refreshed');
  assert.equal(announcesChange(change), false);
  assert.equal(clickAllowed(tracker.guardUntil, now + 100), false);
});

test("the owner's own successful action explains the next question for a short while", () => {
  const done = ownerActionFinished('a1', true, 1000);
  assert.equal(classifyQuestionChange(showing(A), B, done, 1500), 'owner');
  assert.equal(classifyQuestionChange(showing(A), null, done, 1500), 'owner');
  assert.equal(classifyQuestionChange(showing(A), B, done, 1000 + OWNER_ACTION_SETTLE_MS + 1), 'swapped', 'too late to be its result');
  assert.equal(classifyQuestionChange(showing({ id: 'c1', path: 'C:\\C' }), B, done, 1500), 'swapped');
  // After the owner's answer empties the view, the next question just appears, however soon.
  const answered = trackQuestion(showing(A), null, done, 1500);
  assert.equal(answered.change, 'owner');
  assert.equal(trackQuestion(answered.tracker, B, null, 1510).change, 'appeared');
  assert.equal(trackQuestion(showing(A), B, done, 1500).tracker.guardUntil, 0, 'no guard after the owner moves on');
});

test('a refused action explains nothing, so the refreshed question counts as replaced', () => {
  assert.equal(ownerActionFinished('a1', false, 1000), null);
  assert.equal(classifyQuestionChange(showing(A), B, ownerActionFinished('a1', false, 1000), 1100), 'swapped');
});

test('the swap line names the folder now asked about', () => {
  assert.equal(questionChangedNote('C:\\Data\\LeafB\\'), 'The question changed. This is now about LeafB.');
  assert.equal(questionChangedNote('report.txt'), 'The question changed. This is now about report.txt.');
});
