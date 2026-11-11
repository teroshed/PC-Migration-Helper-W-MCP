import assert from 'node:assert/strict';
import test from 'node:test';
import { copyPassFinished } from '../src/ui-rules.ts';

test('listings are re-read when a running copy pass reaches a finished phase', () => {
  for (const running of ['planning', 'running', 'copying', 'stopping']) {
    for (const finished of ['complete', 'partial', 'paused', 'failed']) assert.equal(copyPassFinished(running, finished), true, `${running} -> ${finished}`);
  }
});

test('polls that do not change a running phase into a finished one never refresh', () => {
  assert.equal(copyPassFinished('running', 'running'), false);
  assert.equal(copyPassFinished('planning', 'copying'), false);
  assert.equal(copyPassFinished('complete', 'complete'), false);
  assert.equal(copyPassFinished('complete', 'running'), false);
  assert.equal(copyPassFinished('idle', 'complete'), false);
  assert.equal(copyPassFinished('running', 'idle'), false);
  assert.equal(copyPassFinished('paused', 'failed'), false);
  assert.equal(copyPassFinished('', 'complete'), false);
  assert.equal(copyPassFinished(null, 'complete'), false);
  assert.equal(copyPassFinished('running', undefined), false);
});
