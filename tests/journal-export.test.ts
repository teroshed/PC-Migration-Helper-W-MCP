import assert from 'node:assert/strict';
import test from 'node:test';
import { exportButtonState, exportKeepNote, exportStatusLine, exportTimeLabel, parseJournalExport, readLastExport, rememberLastExport } from '../src/journal-export.ts';

const reply = {
  folder: 'F:\\PC Migration Helper journal export\\2026-11-10', destination: 'F:\\', journalFile: 'migration_master_data.json',
  hashFile: 'migration_master_data.json.sha256', listFile: 'decisions.tsv', sha256: 'ab12', journalBytes: 4096,
  revision: 1280, decisionCount: 7, noteOnlyCount: 2, verifiedByReadback: true, exportedAt: '2026-11-10T14:02:00.000Z',
};

test('parseJournalExport reads the export reply and refuses incomplete ones', () => {
  assert.deepEqual(parseJournalExport(reply), reply);
  assert.throws(() => parseJournalExport(null));
  assert.throws(() => parseJournalExport([]));
  assert.throws(() => parseJournalExport({ ...reply, folder: '' }), /export folder/);
  assert.throws(() => parseJournalExport({ ...reply, sha256: undefined }), /SHA-256/);
  assert.throws(() => parseJournalExport({ ...reply, revision: '1280' }), /revision/);
  assert.equal(parseJournalExport({ ...reply, verifiedByReadback: 'yes' }).verifiedByReadback, false);
  assert.equal(parseJournalExport({ ...reply, noteOnlyCount: undefined }).noteOnlyCount, 0);
});

test('exportTimeLabel shows local HH:MM and keeps unreadable text', () => {
  assert.equal(exportTimeLabel(new Date(2026, 10, 10, 14, 2).toISOString()), '14:02');
  assert.equal(exportTimeLabel(new Date(2026, 10, 10, 9, 5).toISOString()), '09:05');
  assert.equal(exportTimeLabel('not a time'), 'not a time');
});

test('exportStatusLine reports the last export and whether the journal revision moved since', () => {
  const last = { exportedAt: new Date(2026, 10, 10, 14, 2).toISOString(), revision: 1280 };
  assert.equal(exportStatusLine(null, 1300), null);
  assert.match(exportStatusLine(last, 1280) ?? '', /revision 1280.*backup and journal identity not rechecked/);
  assert.match(exportStatusLine(last, 1281) ?? '', /journal has changed since.*1281/);
  assert.match(exportStatusLine(last, 1200) ?? '', /current revision is older/);

});

test('exportKeepNote states the time and that later decisions are not included', () => {
  assert.equal(exportKeepNote(new Date(2026, 10, 10, 14, 2).toISOString()),
    'Keep this folder on the backup drive; it is a copy made at 14:02, and later decisions are not in it until you export again.');
});

test('exportButtonState disables with a reason in recovery or closing, and while running', () => {
  assert.deepEqual(exportButtonState({ readOnly: false, recovery: false, busy: false }), { disabled: false, label: 'Export journal to backup drive', reason: null });
  assert.deepEqual(exportButtonState({ readOnly: false, recovery: false, busy: true }), { disabled: true, label: 'Exporting…', reason: null });
  assert.match(exportButtonState({ readOnly: true, recovery: true, busy: false }).reason ?? '', /recovered/);
  assert.match(exportButtonState({ readOnly: true, recovery: false, busy: true }).reason ?? '', /closing/);
  assert.equal(exportButtonState({ readOnly: true, recovery: true, busy: false }).disabled, true);
});

test('last export is scoped to journal location and rejects malformed storage', () => {
  const values = new Map<string, string>();
  const storage = { getItem: (key: string) => values.get(key) ?? null,
    setItem: (key: string, value: string) => { values.set(key, value); } } as Storage;
  const receipt = { exportedAt: reply.exportedAt, revision: reply.revision };
  assert.equal(rememberLastExport(storage, 'E:\\one.json', receipt), true);
  assert.deepEqual(readLastExport(storage, 'e:/one.json'), receipt);
  assert.equal(readLastExport(storage, 'E:\\two.json'), null);
  values.set('pcmh.last-export:e:\\one.json', '{bad');
  assert.equal(readLastExport(storage, 'E:\\one.json'), null);
  const denied = { setItem: () => { throw new Error('denied'); } } as unknown as Storage;
  assert.equal(rememberLastExport(denied, 'E:\\one.json', receipt), false);
});
