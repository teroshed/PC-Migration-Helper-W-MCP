import assert from 'node:assert/strict';
import test from 'node:test';
import { UNSUPPORTED_NAME_REASON, canPersistEntry, detailsFetchPath, isPersistablePath, persistablePathOrNull, persistableViewPatch, unsupportedSelectionPanel } from '../src/ui-rules.ts';

test('paths the backend normalizer rejects are not persistable', () => {
  for (const path of ['E:\\Work', 'E:\\', 'e:/Work/a.txt', 'E:\\My Files\\a b.txt']) assert.equal(isPersistablePath(path), true, path);
  for (const path of ['E:\\Work\\notes.', 'E:\\Work\\folder ', 'E:\\Work\\folder \\child.txt', 'E:\\Work\\..\\x', 'E:\\Work\\.\\x', 'E:\\Work\\a.txt:stream', 'relative\\x', 'E:', '', null, undefined]) {
    assert.equal(isPersistablePath(path), false, String(path));
  }
  assert.equal(persistablePathOrNull('E:\\Work\\notes.'), null);
  assert.equal(persistablePathOrNull('E:\\Work'), 'E:\\Work');
  assert.equal(detailsFetchPath('E:\\Work\\folder '), null);
  assert.equal(detailsFetchPath('E:\\Work'), 'E:\\Work');
  assert.equal(detailsFetchPath(null), null);
});

test('an entry is persistable only without the unsupported flag and with a persistable path', () => {
  assert.equal(canPersistEntry({ path: 'E:\\Work\\a.txt' }), true);
  assert.equal(canPersistEntry({ path: 'E:\\Work\\a.txt', unsupportedName: true }), false);
  assert.equal(canPersistEntry({ path: 'E:\\Work\\a.' }), false);
});

test('a saved-view patch never carries an unpersistable path', () => {
  const bad = 'E:\\Work\\folder ';
  assert.deepEqual(persistableViewPatch({ selectedPath: bad }), {});
  assert.deepEqual(persistableViewPatch({ path: 'E:\\Work', selectedPath: bad }), { path: 'E:\\Work', selectedPath: null });
  assert.deepEqual(persistableViewPatch({ selectedPath: null }), { selectedPath: null });
  assert.deepEqual(persistableViewPatch({ selectedPath: 'E:\\Work\\ok' }), { selectedPath: 'E:\\Work\\ok' });
  assert.deepEqual(persistableViewPatch({ revealPath: 'E:\\Work\\notes.' }), { revealPath: null });
  assert.deepEqual(persistableViewPatch({ previewColumns: [{ path: 'E:\\A' }, { path: bad }, { path: 'E:\\B' }] }), { previewColumns: [{ path: 'E:\\A' }] });
  assert.deepEqual(persistableViewPatch({ recentPaths: ['E:\\A', bad, 'E:\\B'] }), { recentPaths: ['E:\\A', 'E:\\B'] });
  const original = { selectedPath: bad };
  persistableViewPatch(original);
  assert.equal(original.selectedPath, bad);
});

test('the details panel for an unsupported entry comes from the listing entry', () => {
  assert.equal(unsupportedSelectionPanel(null), null);
  assert.equal(unsupportedSelectionPanel({ name: 'a.txt', kind: 'file' }), null);
  assert.deepEqual(unsupportedSelectionPanel({ name: 'notes.', kind: 'file', unsupportedName: true, problem: 'This name cannot be reviewed or saved: x' }),
    { name: 'notes.', kind: 'file', problem: 'This name cannot be reviewed or saved: x' });
  assert.deepEqual(unsupportedSelectionPanel({ name: 'dir ', kind: 'folder', unsupportedName: true, problem: null }),
    { name: 'dir ', kind: 'folder', problem: UNSUPPORTED_NAME_REASON });
});
