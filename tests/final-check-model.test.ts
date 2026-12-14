import { test } from 'node:test';
import assert from 'node:assert/strict';
import { headline, parseReport, reviewableSourceIssue } from '../src/final-check-model.ts';

const complete = {
  phase: 'complete', runId: 'fixture', startedAt: '2026-11-20T00:00:00Z', finishedAt: '2026-11-20T01:00:00Z',
  destination: { root: 'E:\\fixture-dest', id: 'test', available: true }, verdict: 'ready', fixture: true, physicalDestination: 'fixture', basisRevision: 3, issues: [], exclusions: [], volumeRoots: ['E:\\fixture'],
  journalExport: { state: 'matched', detail: 'Journal export matched' },
  transferSummary: { scopeNotes: 'Main file streams only', alternatesChecked: 1, alternateSamples: [{ path: 'source', destinationPath: 'backup-alt' }], zoneLabelsExcluded: 1 },
  counts: { issues: 0, blockers: 0, manualAssertions: 0, manualVerified: 0, redownload: 0, erase: 0,
    files: 1, directories: 1, transferFiles: 1, filesChecked: 1, bytesCompared: 3 },
};
test('final check accepts a complete bounded point-in-time report', () => {
  const report = parseReport(complete);
  assert.equal(headline(report), 'Checks passed at that time');
  assert.equal(report.journalExport?.state, 'matched');
  assert.equal(report.transferSummary?.zoneLabelsExcluded, 1);
  assert.equal(report.transferSummary?.alternateSamples[0]?.destinationPath, 'backup-alt');
  assert.equal(headline(parseReport({ ...complete, phase: 'stale' })), 'Check is out of date');
});
test('only safe source issue paths expose review navigation', () => {
  const issue = { kind: 'undecided', path: 'E:\\Source\\child.txt', detail: '', action: '' };
  assert.equal(reviewableSourceIssue(issue, ['e:\\source']), true);
  assert.equal(reviewableSourceIssue({ ...issue, path: 'E:\\Source-other\\child.txt' }, ['E:\\Source']), false);
  assert.equal(reviewableSourceIssue({ ...issue, path: 'E:\\Source\\..\\other' }, ['E:\\Source']), false);
  assert.equal(reviewableSourceIssue({ ...issue, kind: 'destination' }, ['E:\\Source']), false);
  assert.equal(reviewableSourceIssue({ ...issue, kind: 'journal-export' }, ['E:\\Source']), false);
});
test('final check fails closed for missing evidence or a contradictory ready verdict', () => {
  assert.throws(() => parseReport({ ...complete, counts: { ...complete.counts, filesChecked: undefined } }), /incomplete/);
  assert.throws(() => parseReport({ ...complete, journalExport: undefined }), /incomplete/);
  assert.throws(() => parseReport({ ...complete, transferSummary: { ...complete.transferSummary, zoneLabelsExcluded: undefined } }), /incomplete/);
  assert.throws(() => parseReport({ ...complete, counts: { ...complete.counts, blockers: 1 } }), /conflicts/);
  assert.throws(() => parseReport({ ...complete, counts: { ...complete.counts, manualAssertions: 1 } }), /conflicts/);
  assert.throws(() => parseReport({ ...complete, journalExport: { state: 'unverified', detail: 'Not found' } }), /journal export/);
  assert.throws(() => parseReport({ ...complete, fixture: false, physicalDestination: 'unverified' }), /separate destination/);
});
