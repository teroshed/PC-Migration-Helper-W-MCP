import assert from 'node:assert/strict';
import test from 'node:test';
import { INTERVIEW_PHASES, interviewPhaseText, NO_FURTHER_QUESTIONS, RESCAN_REASON, scanActionLabel } from '../src/interview-phase.ts';
import type { InventoryPhase, PhaseInput } from '../src/interview-phase.ts';

const base: PhaseInput = { phase: 'complete', scanPhase: 'complete', scanProblem: null, hasQuestion: false, itemsRemain: false };
const SOURCE_CHANGED = 'Source observations changed or monitoring was interrupted after this inventory. Scan this folder again before continuing the interview.';

test('every phase the app sends has a stage and never says "Waiting for inventory" unless one runs', () => {
  const scans: InventoryPhase[] = ['running', 'paused', 'complete', 'error', null];
  for (const phase of INTERVIEW_PHASES) {
    for (const scanPhase of scans) {
      for (const scanProblem of [null, SOURCE_CHANGED]) {
        const text = interviewPhaseText({ ...base, phase, scanPhase, scanProblem });
        assert.ok(text.stage, `${phase}/${scanPhase}`);
        assert.ok(!/waiting for inventory/i.test(text.stage + ' ' + (text.detail ?? '')), `${phase}/${scanPhase}: ${text.stage}`);
      }
    }
  }
  assert.equal(interviewPhaseText({ ...base, phase: 'question', hasQuestion: true }).stage, 'Question ready');
});

test('a scope that changed or outlived a restart says why and offers the rescan', () => {
  const text = interviewPhaseText({ ...base, phase: 'needs-scan', scanProblem: SOURCE_CHANGED });
  assert.deepEqual(text, { stage: 'Rescan needed', detail: RESCAN_REASON, action: 'rescan', showProblem: false });
  assert.equal(RESCAN_REASON, 'This scope changed or the app was restarted since it was scanned. Rescan it to continue reviewing.');
  assert.equal(scanActionLabel('rescan'), 'Rescan this folder');
});

test('the other needs-scan cases name their reason and the next step', () => {
  const needs = (scanPhase: InventoryPhase, scanProblem: string | null = null) =>
    interviewPhaseText({ ...base, phase: 'needs-scan', scanPhase, scanProblem });
  assert.equal(needs(null).detail, 'This folder has not been scanned yet. Scan it to start reviewing.');
  assert.equal(needs(null).action, 'scan');
  assert.equal(needs('complete').detail, 'The last inventory did not cover this folder. Scan it to start reviewing.');
  assert.equal(needs('error').action, 'scan');
  assert.equal(needs('paused').action, 'scan', 'a paused inventory keeps its place; this folder is scanned first');
  assert.equal(needs('running').action, 'scan', 'scanning joins the running inventory');
  assert.equal(interviewPhaseText({ ...base, phase: 'other-scan', scanPhase: 'running' }).action, 'scan');
  const verifying = interviewPhaseText({ ...base, phase: 'scanning', scanPhase: 'complete', verifying: true });
  assert.equal(verifying.stage, 'Checking folders after restart');
  assert.equal(verifying.action, null, 'no new scan is offered while folders are checked');
  const generated = needs('complete', 'This folder was skipped as generated. Scan including generated folders to review it.');
  assert.equal(generated.action, 'scan-generated');
  assert.equal(generated.showProblem, false);
  assert.equal(scanActionLabel('scan-generated'), 'Scan including generated folders');
  const unknown = needs('error', 'Inventory stopped: access denied');
  assert.equal(unknown.showProblem, true, 'an unrecognized reason is shown too');
});

test('with no further question the review says so', () => {
  assert.match(interviewPhaseText(base).detail ?? '', new RegExp('^' + NO_FURTHER_QUESTIONS));
  assert.equal(interviewPhaseText(base).stage, 'Review complete');
  assert.equal(interviewPhaseText({ ...base, itemsRemain: true }).stage, 'Questions finished · items remain');
  assert.equal(interviewPhaseText({ ...base, phase: 'question' }).detail, NO_FURTHER_QUESTIONS);
  assert.equal(interviewPhaseText({ ...base, phase: 'scanning', scanPhase: 'running' }).stage, 'Scanning review scope');
  assert.equal(interviewPhaseText({ ...base, phase: 'other-scan', scanPhase: 'running' }).stage, 'Another folder is scanning');
  assert.equal(interviewPhaseText({ ...base, phase: 'paused', scanPhase: 'paused' }).stage, 'Scan paused');
  assert.equal(interviewPhaseText({ ...base, phase: 'idle', scanPhase: null }).stage, 'Choose a folder');
});

test('EZ labels completed inventory separately from background review work', async () => {
  const { ezInventoryLabel } = await import('../src/interview-phase.ts');
  assert.equal(ezInventoryLabel('complete', 'scanning', true), 'Inventory finished · checking folders after restart');
  assert.equal(ezInventoryLabel('complete', 'scanning', false), 'Last inventory finished · review still preparing');
  assert.equal(ezInventoryLabel('complete', 'complete', false), 'Inventory finished');
});
