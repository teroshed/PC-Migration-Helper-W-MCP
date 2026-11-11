import assert from 'node:assert/strict';
import test from 'node:test';
import { BUSY_FOLDER_READ, isBusyRead, retryBusyRead } from '../src/busy-read.ts';

const noWait = async () => {};

test('a busy database read is retried and then succeeds without showing anything', async () => {
  let calls = 0;
  const waits: number[] = [];
  const value = await retryBusyRead(async () => {
    calls += 1;
    if (calls < 3) throw new Error('database is locked');
    return 'listing';
  }, BUSY_FOLDER_READ, [10, 20, 30], async ms => { waits.push(ms); });
  assert.equal(value, 'listing');
  assert.equal(calls, 3);
  assert.deepEqual(waits, [10, 20]);
});

test('a read that stays busy reads as a plain sentence, never the raw database text', async () => {
  let calls = 0;
  await assert.rejects(retryBusyRead(async () => { calls += 1; throw 'database is locked'; }, BUSY_FOLDER_READ, [1, 1, 1], noWait),
    (error: Error) => error.message === BUSY_FOLDER_READ);
  assert.equal(calls, 4);
  assert.equal(BUSY_FOLDER_READ, 'Still reading this folder while the scan is busy. Try again.');
});

test('other failures are not retried and keep their message', async () => {
  let calls = 0;
  await assert.rejects(retryBusyRead(async () => { calls += 1; throw new Error('Access is denied.'); }, BUSY_FOLDER_READ, [1], noWait),
    /Access is denied/);
  assert.equal(calls, 1);
  assert.equal(isBusyRead(new Error('database table is locked')), true);
  assert.equal(isBusyRead('SQLITE_BUSY: database is busy'), true);
  assert.equal(isBusyRead('Directory listing incomplete'), false);
});
