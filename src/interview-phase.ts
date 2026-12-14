// What the review says about each interview phase the app sends (assistance.rs: idle, needs-scan,
// scanning, other-scan, paused, question, complete): a short stage label, one sentence saying what
// is true, and the scan action that continues the review (pure, unit tested). "Waiting for
// inventory" is never said unless an inventory is actually running.

export const INTERVIEW_PHASES = ['idle', 'needs-scan', 'scanning', 'other-scan', 'paused', 'question', 'complete'] as const;
export type InterviewPhase = typeof INTERVIEW_PHASES[number];
export type InventoryPhase = 'running' | 'paused' | 'complete' | 'error' | null;
export function ezInventoryLabel(scan: InventoryPhase, phase: InterviewPhase | undefined, verifying: boolean): string {
  if (scan === 'running') return 'Discovering folders';
  if (scan === 'paused') return 'Inventory paused';
  if (scan === 'error') return 'Inventory needs attention';
  if (scan === 'complete') {
    if (verifying) return 'Inventory finished · checking folders after restart';
    if (phase === 'scanning' || phase === 'other-scan') return 'Last inventory finished · review still preparing';
    return 'Inventory finished';
  }
  return 'Inventory idle';
}
/** rescan / scan: scan the review scope; scan-generated: scan it including generated folders. */
export type ScanAction = 'rescan' | 'scan' | 'scan-generated' | null;

export interface PhaseInput {
  phase: InterviewPhase;
  scanPhase: InventoryPhase;
  /** The reason the app gives with the phase, if any. */
  scanProblem: string | null;
  hasQuestion: boolean;
  itemsRemain: boolean;
  /** Folders are being checked again after the app was closed. */
  verifying?: boolean;
}
export interface PhaseText {
  stage: string;
  detail: string | null;
  action: ScanAction;
  /** The app's own reason is not covered by `detail` and is shown as well. */
  showProblem: boolean;
}

// Native reasons for a needs-scan phase (assistance.rs snapshot).
const SOURCE_CHANGED = 'Source observations changed or monitoring was interrupted';
const SKIPPED_GENERATED = 'skipped as generated';

export const RESCAN_REASON = 'This scope changed or the app was restarted since it was scanned. Rescan it to continue reviewing.';
export const NO_FURTHER_QUESTIONS = 'No further questions right now.';
// One shared inventory queue: scanning this folder joins the running inventory and goes first.
const VERIFYING = 'The app was closed, so each folder is read again and compared in the background. Questions appear for folders already checked; no new scan is needed.';
const OTHER_SCANNING ='Another folder is being inventoried. Scan this folder to read it first; the other folder continues afterwards.';

function needsScan(input: PhaseInput): PhaseText {
  const problem = input.scanProblem ?? '';
  if (problem.includes(SOURCE_CHANGED)) {
    return { stage: 'Rescan needed', detail: RESCAN_REASON, action: 'rescan', showProblem: false };
  }
  if (problem.includes(SKIPPED_GENERATED)) {
    return { stage: 'Scan needed', detail: 'This folder was skipped as generated data. Scan it including generated folders to review it.',
      action: 'scan-generated', showProblem: false };
  }
  const known = { stage: 'Scan needed', action: 'scan' as ScanAction, showProblem: Boolean(problem) };
  switch (input.scanPhase) {
    case 'running': return { ...known, stage: 'Another folder is scanning', detail: OTHER_SCANNING };
    case 'paused': return { ...known, stage: 'Another inventory is paused', detail: 'Another folder’s inventory is paused. Scan this folder to review it; the paused inventory keeps its place and can be resumed afterwards.' };
    case 'error': return { ...known, detail: 'The last inventory stopped before it finished. Scan this folder again to continue reviewing.' };
    case 'complete': return { ...known, detail: 'The last inventory did not cover this folder. Scan it to start reviewing.' };
    default: return { ...known, detail: 'This folder has not been scanned yet. Scan it to start reviewing.' };
  }
}

export function interviewPhaseText(input: PhaseInput): PhaseText {
  const plain = (stage: string, detail: string | null): PhaseText => ({ stage, detail, action: null, showProblem: false });
  if (input.hasQuestion) return plain('Question ready', null);
  switch (input.phase) {
    case 'idle':
      if (input.scanPhase === 'running') return plain('Background inventory running', 'Choose a folder to review while the inventory continues.');
      if (input.scanPhase === 'paused') return plain('Background inventory paused', 'Choose a folder to review.');
      return plain('Choose a folder', 'Start with the folder open in the explorer.');
    case 'needs-scan': return needsScan(input);
    case 'scanning': return input.verifying
      ? plain('Checking folders after restart', VERIFYING)
      : plain('Scanning review scope', 'Questions appear as soon as a finished branch has enough coverage to review. Folders that just changed are read again first.');
    case 'other-scan': return { stage: 'Another folder is scanning', detail: OTHER_SCANNING, action: 'scan', showProblem: false };
    case 'paused': return plain('Scan paused', 'The inventory is paused. Resume it to continue the interview.');
    case 'question': return plain('No question ready', NO_FURTHER_QUESTIONS);
    case 'complete': return input.itemsRemain
      ? plain('Questions finished · items remain', NO_FURTHER_QUESTIONS + ' Pending manual backups, coverage gaps or skipped items still need attention.')
      : plain('Review complete', NO_FURTHER_QUESTIONS + ' The review is complete for this inventory.');
  }
}

export function scanActionLabel(action: Exclude<ScanAction, null>): string {
  return action === 'rescan' ? 'Rescan this folder' : action === 'scan' ? 'Scan this folder' : 'Scan including generated folders';
}
