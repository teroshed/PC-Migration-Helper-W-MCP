import { test } from 'node:test';
import assert from 'node:assert/strict';
import { startVisiblePolling } from '../src/visible-polling.ts';

test('visual polling pauses hidden and refreshes immediately on return', () => {
  const oldDocument = globalThis.document;
  const doc = new EventTarget() as EventTarget & { hidden: boolean };
  doc.hidden = false;
  Object.defineProperty(globalThis, 'document', { configurable: true, value: doc });
  let calls = 0;
  const stop = startVisiblePolling(() => { calls++; }, 60_000);
  try {
    assert.equal(calls, 1);
    doc.hidden = true;
    doc.dispatchEvent(new Event('visibilitychange'));
    assert.equal(calls, 1);
    doc.hidden = false;
    doc.dispatchEvent(new Event('visibilitychange'));
    assert.equal(calls, 2);
    stop();
    doc.dispatchEvent(new Event('visibilitychange'));
    assert.equal(calls, 2);
  } finally {
    stop();
    Object.defineProperty(globalThis, 'document', { configurable: true, value: oldDocument });
  }
});
