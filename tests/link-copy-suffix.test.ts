import assert from 'node:assert/strict';
import test from 'node:test';
import { LINK_NOT_COPIED_TOOLTIP, migrateNowCopySuffix } from '../src/ui-rules.ts';

test('an inherited link never reads copy checked or pending', () => {
  const expected = { suffix: ' · link, not copied', tooltip: 'Links and junctions are not followed or copied. This one is listed in the copy pass log as skipped.' };
  assert.equal(LINK_NOT_COPIED_TOOLTIP, expected.tooltip);
  for (const state of ['checked', 'pending', undefined] as const) {
    assert.deepEqual(migrateNowCopySuffix(state, { kind: 'link', inheritedFrom: 'E:\Mixed' }), expected);
  }
});

test('other entries keep the copy-state suffix', () => {
  assert.equal(migrateNowCopySuffix('checked', { kind: 'link', inheritedFrom: null }).suffix, ' · checked in last pass');
  assert.equal(migrateNowCopySuffix('checked', { kind: 'folder', inheritedFrom: 'E:\Mixed' }).suffix, ' · checked in last pass');
  assert.equal(migrateNowCopySuffix('pending', { kind: 'file', inheritedFrom: 'E:\Mixed' }).suffix, ' · pending');
  assert.equal(migrateNowCopySuffix('pending', {}).suffix, ' · pending');
  assert.deepEqual(migrateNowCopySuffix(undefined, { kind: 'file', inheritedFrom: null }), { suffix: '', tooltip: null });
});
