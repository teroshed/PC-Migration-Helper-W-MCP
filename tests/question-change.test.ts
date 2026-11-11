import assert from 'node:assert/strict';
import test from 'node:test';
import { classifyQuestionChange, clickAllowed, clickGuardUntil, ownerActionFinished, questionChangedNote,
  OWNER_ACTION_SETTLE_MS, QUESTION_CLICK_GUARD_MS } from '../src/question-change.ts';
import { initialSelection } from '../src/ui-rules.ts';

test('a question replaced without the owner acting here is a swap', () => {
  assert.equal(classifyQuestionChange('A', 'A', null, 0), 'same');
  assert.equal(classifyQuestionChange('A', 'B', null, 0), 'swapped');
  assert.equal(classifyQuestionChange(null, 'B', null, 0), 'appeared');
  assert.equal(classifyQuestionChange('A', null, null, 0), 'cleared');
});

test("the owner's own successful action explains the next question for a short while", () => {
  const done = ownerActionFinished('A', true, 1000);
  assert.equal(classifyQuestionChange('A', 'B', done, 1500), 'owner');
  assert.equal(classifyQuestionChange('A', null, done, 1500), 'owner');
  assert.equal(classifyQuestionChange('A', 'B', done, 1000 + OWNER_ACTION_SETTLE_MS + 1), 'swapped', 'too late to be its result');
  assert.equal(classifyQuestionChange('C', 'B', done, 1500), 'swapped', 'an action on another question explains nothing');
  // Starting the review or a scan from an empty view: the first question is the owner's doing.
  assert.equal(classifyQuestionChange(null, 'B', ownerActionFinished(null, true, 1000), 1200), 'owner');
});

test('a refused action explains nothing, so the refreshed question counts as replaced', () => {
  assert.equal(ownerActionFinished('A', false, 1000), null);
  assert.equal(classifyQuestionChange('A', 'B', ownerActionFinished('A', false, 1000), 1100), 'swapped');
});

test('clicks are ignored briefly after a question appears or is replaced, never after the owner moves on', () => {
  const now = 10_000;
  const swapped = clickGuardUntil('swapped', now, 0);
  assert.equal(swapped, now + QUESTION_CLICK_GUARD_MS);
  assert.equal(clickAllowed(swapped, now + 100), false, 'a click already on its way is ignored');
  assert.equal(clickAllowed(swapped, now + QUESTION_CLICK_GUARD_MS), true);
  assert.equal(clickGuardUntil('appeared', now, 0), now + QUESTION_CLICK_GUARD_MS);
  assert.equal(clickGuardUntil('owner', now, swapped), 0);
  assert.equal(clickGuardUntil('cleared', now, swapped), 0);
  assert.equal(clickGuardUntil('same', now, swapped), swapped, 'an unchanged question keeps its guard');
});

test('after a swap nothing is pre-selected until the owner picks', () => {
  // The window passes no suggestion for a swapped question; the suggestion marker still shows it.
  assert.equal(initialSelection<string>(null, null, null), null);
  assert.equal(initialSelection<string>(null, null, 'erase'), 'erase', "the owner's own pick");
  assert.equal(initialSelection<string>('last-moment', null, null), 'last-moment', 'without a swap the keep suggestion is selected');
});

test('the swap line names the folder now asked about', () => {
  assert.equal(questionChangedNote('C:\\Data\\LeafB'), 'The question changed. This is now about LeafB.');
  assert.equal(questionChangedNote('C:\\Data\\LeafB\\'), 'The question changed. This is now about LeafB.');
  assert.equal(questionChangedNote('report.txt'), 'The question changed. This is now about report.txt.');
});
