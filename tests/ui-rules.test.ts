import assert from 'node:assert/strict';
import test from 'node:test';
import { KNOWN_SEARCH_LIMIT, UNSUPPORTED_NAME_REASON, entryActionState, POLICY_SKIP_MESSAGES, copyCountsLine, zoneLabelsLine, copyFinishedNote, copyPassSummary, copyPassDetailLines, isRestartNotice, copyIssueKind, copyIssueTotal, NOTE_PREVIEW_CHARS, SUCCESS_TOAST_MS, describeOperation, cappedListNote, approveButtonText, migrateNowCopySuffix, showsGeneratedFoldersNote, entryRowActionName, unsupportedMarkerLabel, clampedPage, ezHandledLabel, ezPrimaryButton, initialSelection, isUndoShortcut, knownResultsFooter, noteEditState, plural, toastDismissDelay } from '../src/ui-rules.ts';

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

test('EZ review never pre-selects redownload or erase but keeps other suggestions and explicit picks', () => {
  assert.equal(initialSelection('redownload', null, null), null);
  assert.equal(initialSelection('erase', undefined, undefined), null);
  assert.equal(initialSelection('migrate-now', null, null), 'migrate-now');
  assert.equal(initialSelection('children', null, null), 'children');
  assert.equal(initialSelection(undefined, null, null), null);
  assert.equal(initialSelection('erase', null, 'erase'), 'erase');
  assert.equal(initialSelection('erase', null, 'last-moment'), 'last-moment');
  assert.equal(initialSelection('migrate-now', 'erase', 'redownload'), 'erase');
});

test('EZ review primary button says what it will do', () => {
  const base = { working: false, locked: false, past: false, live: true, manualConfirmation: false, choice: null, choiceLabel: null };
  assert.deepEqual(ezPrimaryButton(base), { label: 'Choose a decision', disabled: true });
  assert.deepEqual(ezPrimaryButton({ ...base, choice: 'erase', choiceLabel: 'To be ERASED' }), { label: 'Save “To be ERASED” and continue', disabled: false });
  assert.deepEqual(ezPrimaryButton({ ...base, choice: 'erase', choiceLabel: 'To be ERASED', locked: true }), { label: 'Save “To be ERASED” and continue', disabled: true });
  assert.deepEqual(ezPrimaryButton({ ...base, choice: 'children', choiceLabel: 'Review children' }), { label: 'Queue children for review and continue', disabled: false });
  assert.deepEqual(ezPrimaryButton({ ...base, manualConfirmation: true }), { label: 'Compare backup', disabled: false });
  assert.deepEqual(ezPrimaryButton({ ...base, manualConfirmation: true, locked: true }), { label: 'Compare backup', disabled: true });
  assert.deepEqual(ezPrimaryButton({ ...base, past: true, locked: true }), { label: 'Next question', disabled: false });
  assert.deepEqual(ezPrimaryButton({ ...base, past: true, working: true }), { label: 'Next question', disabled: true });
  assert.deepEqual(ezPrimaryButton({ ...base, live: false }), { label: 'Next', disabled: true });
});

test('EZ handled label keeps counting past the history cap', () => {
  assert.equal(ezHandledLabel(0), 'One question at a time');
  assert.equal(ezHandledLabel(128), '128 handled');
  assert.equal(ezHandledLabel(300), '300 handled');
});

test('approve button names the decision it approves', () => {
  assert.equal(approveButtonText('To Redownload', false), 'Approve: To Redownload');
  assert.equal(approveButtonText('Migrate now', true), 'Approve keep: Migrate now');
});

test('describeOperation says in plain words what a queued edit does', () => {
  const label = (status: string) => 'L:' + status;
  assert.deepEqual(describeOperation({ type: 'classify', path: 'E:\a', status: 'erase' }, label), { kind: 'mark', summary: 'Mark \u201cL:erase\u201d', paths: ['E:\a'], detail: null });
  assert.equal(describeOperation({ type: 'assistAnswer', path: 'E:\a', questionId: 'q', status: 'redownload' }, label).kind, 'mark');
  const long = 'x'.repeat(300);
  const note = describeOperation({ type: 'note', path: 'E:\a', notes: long }, label);
  assert.equal(note.kind, 'note');
  assert.equal(note.detail, 'x'.repeat(NOTE_PREVIEW_CHARS) + '\u2026');
  assert.equal(describeOperation({ type: 'note', path: 'E:\a', notes: 'short' }, label).detail, 'short');
  assert.equal(describeOperation({ type: 'note', path: 'E:\a', notes: '' }, label).detail, null);
  const view = describeOperation({ type: 'view', patch: {} }, label);
  assert.equal(view.kind, 'view position');
  assert.deepEqual(view.paths, []);
  const group = describeOperation({ type: 'bulkClassify', targets: [{ path: 'E:\a', volumeId: 'v', relativePath: 'a' }, { path: 'E:\b', volumeId: 'v', relativePath: 'b' }], status: 'migrate-now', confirmed: true, acknowledgeQueueEffects: true }, label);
  assert.equal(group.kind, 'group mark');
  assert.deepEqual(group.paths, ['E:\a', 'E:\b']);
  assert.match(group.summary, /2 entries/);
  assert.equal(describeOperation({ type: 'undo' }, label).kind, 'undo');
  assert.deepEqual(describeOperation({ type: 'assist', action: 'defer', path: 'E:\a', questionId: 'q' }, label), { kind: 'other', summary: 'Other change (assist)', paths: ['E:\a'], detail: null });
  assert.deepEqual(describeOperation({ type: 'inventoryPriority', deferMarked: true }, label).paths, []);
});

test('copy counts line reports failures and policy skips apart', () => {
  assert.equal(copyCountsLine({ copied: 3, skipped: 2, failed: 0 }), '3 copied · 2 already present · 0 failed');
  assert.equal(copyCountsLine({ copied: 3, skipped: 2, failed: 1, skippedByPolicy: 0 }), '3 copied · 2 already present · 1 failed');
  assert.equal(copyCountsLine({ copied: 3, skipped: 2, failed: 4, skippedByPolicy: 1 }), '3 copied · 2 already present · 1 skipped by policy · 4 failed');
  assert.equal(copyCountsLine({ copied: 0, skipped: 0, failed: 0, skippedByPolicy: 9 }), '0 copied · 0 already present · 9 skipped by policy · 0 failed');
});

test('zone label line: none for 0, singular for 1, grouped count for many', () => {
  assert.equal(zoneLabelsLine(0), null);
  assert.equal(zoneLabelsLine(1), "1 downloaded file was copied without its Windows 'from the internet' label.");
  assert.equal(zoneLabelsLine(1204), "1,204 downloaded files were copied without their Windows 'from the internet' label.");
});

test('copy issue kind: explicit kind wins, else the three exact skip messages', () => {
  for (const message of POLICY_SKIP_MESSAGES) assert.equal(copyIssueKind({ problem: message }), 'skipped');
  assert.equal(POLICY_SKIP_MESSAGES.length, 3);
  assert.equal(copyIssueKind({ problem: 'Access is denied.' }), 'failed');
  assert.equal(copyIssueKind({ problem: 'Access is denied.', kind: 'skipped' }), 'skipped');
  assert.equal(copyIssueKind({ problem: POLICY_SKIP_MESSAGES[0], kind: 'failed' }), 'failed');
  assert.equal(copyIssueKind({ problem: POLICY_SKIP_MESSAGES[0], kind: 'other' }), 'skipped');
  assert.equal(copyIssueKind({ problem: '', kind: null }), 'failed');
});

test('copy issue total and capped note count failures plus policy skips', () => {
  assert.equal(copyIssueTotal(2, 3), 5);
  assert.equal(copyIssueTotal(2), 2);
  assert.equal(cappedListNote(24, copyIssueTotal(0, 30), 'issues', 'E:\\log.jsonl'), 'Showing the first 24 of 30 issues. Full list: E:\\log.jsonl');
  assert.equal(cappedListNote(24, copyIssueTotal(0, 24), 'issues'), null);
});

test('finished note says plainly that entries were skipped on purpose', () => {
  assert.equal(copyFinishedNote('complete', 0, 0), null);
  assert.equal(copyFinishedNote('copying', 5, 0), null);
  assert.equal(copyFinishedNote('complete', 1, 0), 'Finished. 1 entry was skipped on purpose (links, cloud-only files, app files) and is listed in the log.');
  assert.equal(copyFinishedNote('complete', 2, 0), 'Finished. 2 entries were skipped on purpose (links, cloud-only files, app files) and are listed in the log.');
  assert.match(copyFinishedNote('partial', 2, 1) ?? '', /^Finished with failures\. 2 entries were/);
});

test('entries with an unsupported name cannot be marked, group-selected, previewed or noted', () => {
  const free = { canMark: true, canGroupSelect: true, canPreview: true, canNote: true, reason: null };
  assert.deepEqual(entryActionState(null), free);
  assert.deepEqual(entryActionState({ problem: null }), free);
  assert.deepEqual(entryActionState({ unsupportedName: false, problem: 'Access denied' }), free);
  const blocked = entryActionState({ unsupportedName: true, problem: 'This name cannot be reviewed or saved: streams are not supported.' });
  assert.deepEqual(blocked, { canMark: false, canGroupSelect: false, canPreview: false, canNote: false, reason: 'This name cannot be reviewed or saved: streams are not supported.' });
  assert.equal(entryActionState({ unsupportedName: true, problem: null }).reason, UNSUPPORTED_NAME_REASON);
});

test('Migrate now suffix states only the copy state the backend reported', () => {
  assert.deepEqual(migrateNowCopySuffix('pending'), { suffix: ' · pending', tooltip: null });
  const checked = migrateNowCopySuffix('checked');
  assert.equal(checked.suffix, ' · checked in last pass');
  assert.match(checked.tooltip ?? '', /Later edits at the destination need a fresh comparison/);
  assert.match(migrateNowCopySuffix('incomplete').suffix, /incomplete/);
  assert.match(migrateNowCopySuffix('policy-gaps').suffix, /skipped items/);
  assert.deepEqual(migrateNowCopySuffix(undefined), { suffix: '', tooltip: null });
});

test('the generated-folders sentence shows for on-external and manual-confirmed folders only', () => {
  assert.equal(showsGeneratedFoldersNote('on-external', 'folder'), true);
  assert.equal(showsGeneratedFoldersNote('manual-confirmed', 'folder'), true);
  for (const status of ['manual-pending', 'migrate-now', 'attention', 'skip']) assert.equal(showsGeneratedFoldersNote(status, 'folder'), false);
  for (const kind of ['file', 'link', '', null, undefined]) assert.equal(showsGeneratedFoldersNote('on-external', kind), false);
});

test('unsupported-name rows are not announced as previewable and keep the full marker text', () => {
  assert.equal(entryRowActionName('folder', true), 'Preview folder');
  assert.equal(entryRowActionName('folder', false), 'Review folder');
  assert.equal(entryRowActionName('file', true), 'Review file');
  assert.equal(entryRowActionName('file', false), 'Review file');
  assert.equal(unsupportedMarkerLabel(UNSUPPORTED_NAME_REASON), 'Unsupported name: This name cannot be reviewed or saved. It needs attention outside the app.');
  assert.equal(entryActionState({ unsupportedName: true, kind: 'folder' } as never).canPreview, false);
});

test('pass summary is one line built from the status', () => {
  const st = { phase: 'complete', copied: 3, skipped: 300, failed: 0, skippedByPolicy: 1 };
  assert.deepEqual(copyPassSummary(st), { text: 'Finished · 3 copied · 300 already present · 1 skipped on purpose · 0 failed', warning: false });
  assert.equal(copyPassSummary({ ...st, skippedByPolicy: 0 })?.text, 'Finished · 3 copied · 300 already present · 0 failed');
  assert.equal(copyPassSummary({ ...st, copied: 0, skipped: 0, skippedByPolicy: 2 })?.text, 'Finished · 0 copied · 0 already present · 2 skipped on purpose · 0 failed');
  assert.equal(copyPassSummary({ ...st, copied: 1234, skippedByPolicy: 0 })?.text, 'Finished · 1,234 copied · 300 already present · 0 failed');
  assert.deepEqual(copyPassSummary({ ...st, phase: 'partial', failed: 2 }), { text: 'Finished with failures · 3 copied · 300 already present · 1 skipped on purpose · 2 failed', warning: true });
  assert.equal(copyPassSummary({ ...st, failed: 1 })?.warning, true);
  assert.equal(copyPassSummary({ ...st, phase: 'failed', failed: 1 })?.text.startsWith('Finished with failures'), true);
  assert.deepEqual(copyPassSummary({ ...st, phase: 'paused' }), { text: 'Paused · 3 copied · 300 already present · 1 skipped on purpose · 0 failed', warning: false });
  for (const phase of ['idle', 'copying', 'running', 'planning', 'stopping', '']) assert.equal(copyPassSummary({ ...st, phase }), null);
  const why = 'A decision inside this copy changed. Start another pass to use the current marks.';
  assert.deepEqual(copyPassSummary({ ...st, phase: 'paused', pauseReason: why }), { text: 'Paused: a decision inside this copy changed · 3 copied · 300 already present · 1 skipped on purpose · 0 failed', warning: false, title: `Paused: a decision inside this copy changed · 3 copied · 300 already present · 1 skipped on purpose · 0 failed · ${why}` });
  assert.equal(copyPassSummary({ ...st, phase: 'paused', pauseReason: '' })?.text.startsWith('Paused · 3 copied'), true);
  assert.equal(copyPassSummary({ ...st, phase: 'paused' })?.title, undefined);
  assert.equal(copyPassSummary({ ...st, pauseReason: why })?.text, 'Finished · 3 copied · 300 already present · 1 skipped on purpose · 0 failed');
  assert.equal(copyPassSummary({ ...st, pauseReason: why })?.title, undefined);
});

test('detail lines carry what the bar no longer shows', () => {
  const none = { finishedNote: null, pausedNote: null, logPath: null, logProblem: null };
  const st = { phase: 'complete', copied: 3, skipped: 0, failed: 0, skippedByPolicy: 0 };
  assert.deepEqual(copyPassDetailLines(st, false, false), none);
  const skipped = copyPassDetailLines({ ...st, skippedByPolicy: 1, issueLog: 'C:\logs\issues.log' }, false, false);
  assert.equal(skipped.finishedNote, copyFinishedNote('complete', 1, 0));
  assert.equal(skipped.logPath, 'C:\logs\issues.log');
  assert.equal(copyPassDetailLines({ ...st, failed: 2, issueLog: 'L' }, false, false).logPath, 'L');
  assert.equal(copyPassDetailLines({ ...st, issueLog: 'L' }, false, false).logPath, null);
  assert.equal(copyPassDetailLines({ ...st, failed: 2, issueLog: 'L' }, true, false).logPath, null);
  assert.equal(copyPassDetailLines({ ...st, issueLogProblem: 'Could not write the log.' }, false, false).logProblem, 'Could not write the log.');
  assert.equal(copyPassDetailLines({ ...st, phase: 'paused' }, false, false).pausedNote, 'Copy paused. You can start another pass or close the window.');
  assert.equal(copyPassDetailLines({ ...st, phase: 'paused' }, false, true).pausedNote, null);
  const why = 'A decision inside this copy changed. Start another pass to use the current marks.';
  assert.equal(copyPassDetailLines({ ...st, phase: 'paused', pauseReason: why }, false, false).pausedNote, why);
  assert.equal(copyPassDetailLines({ ...st, phase: 'paused', pauseReason: why }, false, true).pausedNote, null);
  assert.equal(copyPassDetailLines({ ...st, phase: 'complete', pauseReason: why }, false, false).pausedNote, null);
  assert.equal(copyPassDetailLines({ ...st, phase: 'partial', skippedByPolicy: 2, failed: 1 }, false, false).finishedNote?.startsWith('Finished with failures.'), true);
});

test('restart notice is recognised by its opening sentence', () => {
  assert.equal(isRestartNotice('This job has no current worker status. Its earlier effects may exist; inspect the destination.'), true);
  assert.equal(isRestartNotice('Destination already contains a different file.'), false);
  assert.equal(isRestartNotice(undefined), false);
  assert.equal(isRestartNotice(''), false);
});
