import assert from 'node:assert/strict';
import test from 'node:test';
import { noteEditState } from '../src/ui-rules.ts';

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
