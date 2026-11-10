import assert from 'node:assert/strict';
import test from 'node:test';
import { KNOWN_SEARCH_LIMIT, SUCCESS_TOAST_MS, cappedListNote, clampedPage, isUndoShortcut, knownResultsFooter, noteEditState, plural, toastDismissDelay } from '../src/ui-rules.ts';

const base = { readOnly: false, selectedPath: 'E:\Work', detailsPath: 'E:\Work', detailsLoading: false, hasDraft: false };

test('note box is editable only once details for the selected path are loaded', () => {
  assert.deepEqual(noteEditState(base), { editable: true, reason: null });
  assert.equal(noteEditState({ ...base, detailsPath: null }).editable, false);
  assert.equal(noteEditState({ ...base, detailsPath: 'E:\Other' }).editable, false);
});

test('a failed details read explains why the note box is disabled', () => {
  assert.match(noteEditState({ ...base, detailsPath: null }).reason ?? '', /Note unavailable/);
  assert.equal(noteEditState({ ...base, detailsPath: null, detailsLoading: true }).reason, null);
});

test('unsaved typing keeps the note box editable even if a refresh drops the details', () => {
  assert.deepEqual(noteEditState({ ...base, detailsPath: null, hasDraft: true }), { editable: true, reason: null });
});

test('read-only mode and no selection never allow note edits', () => {
  assert.equal(noteEditState({ ...base, readOnly: true, hasDraft: true }).editable, false);
  assert.equal(noteEditState({ ...base, selectedPath: null, detailsPath: null }).editable, false);
  assert.equal(noteEditState({ ...base, selectedPath: null, detailsPath: null }).reason, null);
});

const ctrlZ = { ctrlKey: true, shiftKey: false, altKey: false, metaKey: false, repeat: false, key: 'z' };
test('undo fires for Ctrl+Z only, not redo chords, Alt combos or key repeat', () => {
  assert.equal(isUndoShortcut(ctrlZ), true);
  assert.equal(isUndoShortcut({ ...ctrlZ, key: 'Z' }), true);
  assert.equal(isUndoShortcut({ ...ctrlZ, shiftKey: true, key: 'Z' }), false);
  assert.equal(isUndoShortcut({ ...ctrlZ, altKey: true }), false);
  assert.equal(isUndoShortcut({ ...ctrlZ, repeat: true }), false);
  assert.equal(isUndoShortcut({ ...ctrlZ, ctrlKey: false }), false);
  assert.equal(isUndoShortcut({ ...ctrlZ, key: 'y' }), false);
});

test('success toasts dismiss after 6 seconds unless held; notices never dismiss themselves', () => {
  assert.equal(SUCCESS_TOAST_MS, 6000);
  assert.equal(toastDismissDelay('success', false), 6000);
  assert.equal(toastDismissDelay('success', true), null);
  assert.equal(toastDismissDelay('notice', false), null);
  assert.equal(toastDismissDelay('notice', true), null);
});

test('capped lists say they are capped and name the full list when one exists', () => {
  assert.equal(cappedListNote(24, 24, 'issues'), null);
  assert.equal(cappedListNote(0, 5, 'issues'), null);
  assert.equal(cappedListNote(24, 31, 'issues'), 'Showing the first 24 of 31 issues.');
  assert.equal(cappedListNote(24, 31, 'issues', 'E:\logs\issues.log'), 'Showing the first 24 of 31 issues. Full list: E:\logs\issues.log');
  assert.equal(cappedListNote(24, 1234, 'issues'), `Showing the first 24 of ${(1234).toLocaleString()} issues.`);
  assert.equal(cappedListNote(24, 31, 'issues', ''), 'Showing the first 24 of 31 issues.');
});

test('known-folder search footer shows the result count and the 500 cap', () => {
  assert.equal(KNOWN_SEARCH_LIMIT, 500);
  assert.equal(knownResultsFooter(null), 'Searching…');
  assert.equal(knownResultsFooter(0), '0 results');
  assert.equal(knownResultsFooter(1), '1 result');
  assert.equal(knownResultsFooter(499), '499 results');
  assert.equal(knownResultsFooter(500), 'First 500 results');
});

test('plural picks the singular form only for exactly one', () => {
  assert.equal(plural(1, 'entry', 'entries'), 'entry');
  assert.equal(plural(0, 'entry', 'entries'), 'entries');
  assert.equal(plural(2, 'entry', 'entries'), 'entries');
  assert.equal(plural(1001, 'issue', 'issues'), 'issues');
});

test('an empty page past the end of a non-empty result set clamps to the last page', () => {
  assert.equal(clampedPage(1, 0, 100), 0);
  assert.equal(clampedPage(1, 0, 101), null);
  assert.equal(clampedPage(5, 0, 101), 1);
  assert.equal(clampedPage(2, 0, 1), 0);
  assert.equal(clampedPage(2, 0, 200), 1);
});

test('page clamping never fires for real pages, empty results or page zero, and cannot loop', () => {
  assert.equal(clampedPage(2, 40, 240), null);
  assert.equal(clampedPage(3, 0, 0), null);
  assert.equal(clampedPage(0, 0, 0), null);
  assert.equal(clampedPage(0, 0, 50), null);
  let page = 9;
  for (let step = 0; step < 3; step++) { const next = clampedPage(page, 0, 250); if (next === null) break; assert.ok(next < page); page = next; }
  assert.equal(clampedPage(page, 0, 250), null);
});
