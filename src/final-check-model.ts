import { record } from './model.ts';
import { isPersistablePath } from './ui-rules.ts';

type Phase = 'idle' | 'running' | 'complete' | 'cancelled' | 'error' | 'stale';
export type Issue = { kind: string; path: string; detail: string; action: string };
export type Report = {
  phase: Phase; runId: string | null; startedAt: string | null; finishedAt: string | null;
  stage: string | null; currentPath: string | null; entriesReviewed: number; filesChecked: number; bytesCompared: number;
  destination: { root: string; id: string; available: boolean } | null;
  verdict: 'ready' | 'attention' | 'manual-review' | null;
  counts: Record<string, number>; issues: Issue[]; problem: string | null; basisRevision: number | null;
  exclusions: string[]; volumeRoots: string[];
  journalExport: { state: 'matched' | 'unverified'; detail: string; path: string | null } | null;
  fixture: boolean; physicalDestination: string | null;
  transferSummary: { scopeNotes: string; alternatesChecked: number; alternateSamples: { path: string; destinationPath: string }[]; zoneLabelsExcluded: number | null } | null;
};
export type IssuePage = { items: Issue[]; offset: number; nextOffset: number | null; total: number };
const PHASES: Phase[] = ['idle', 'running', 'complete', 'cancelled', 'error', 'stale'];
export const count = (value: unknown): number => typeof value === 'number' && Number.isSafeInteger(value) && value >= 0 ? value : 0;
export function reviewableSourceIssue(item: Issue, roots: readonly string[]): boolean {
  if (item.kind === 'destination' || item.kind === 'journal-export' || !isPersistablePath(item.path)) return false;
  const path = item.path.replaceAll('/', '\\').replace(/\\+$/, '').toLowerCase();
  return roots.some(root => {
    const base = root.replaceAll('/', '\\').replace(/\\+$/, '').toLowerCase();
    return isPersistablePath(root) && (path === base || path.startsWith(base + '\\'));
  });
}
const text = (value: unknown): string | null => typeof value === 'string' ? value : null;
export function issues(value: unknown): Issue[] {
  if (!Array.isArray(value)) return [];
  return value.map(record).filter(item => typeof item.kind === 'string' && typeof item.path === 'string' &&
    typeof item.detail === 'string' && typeof item.action === 'string')
    .map(item => ({ kind: item.kind as string, path: item.path as string, detail: item.detail as string, action: item.action as string }));
}
function strings(value: unknown): string[] { return Array.isArray(value) ? value.filter((item): item is string => typeof item === 'string') : []; }
export function parseReport(value: unknown): Report {
  const data = record(value);
  const phase = PHASES.find(item => item === data.phase);
  if (!phase) throw new Error('Final check status was not understood. Run the check again.');
  const optionalRecord = (item: unknown): Record<string, unknown> =>
    item && typeof item === 'object' && !Array.isArray(item) ? item as Record<string, unknown> : {};
  const destination = optionalRecord(data.destination);
  const counts = optionalRecord(data.counts);
  const journal = optionalRecord(data.journalExport);
  const transfer = optionalRecord(data.transferSummary);
  const alternateSamples = Array.isArray(transfer.alternateSamples) ? transfer.alternateSamples.map(optionalRecord)
    .filter(item => typeof item.path === 'string' && typeof item.destinationPath === 'string')
    .map(item => ({ path: item.path as string, destinationPath: item.destinationPath as string })) : [];
  const verdict = data.verdict === 'ready' || data.verdict === 'attention' || data.verdict === 'manual-review' ? data.verdict : null;
  if (phase === 'complete') {
    const names = ['issues', 'blockers', 'manualAssertions', 'manualVerified', 'redownload', 'erase', 'files', 'directories', 'transferFiles', 'filesChecked', 'bytesCompared'];
    if (!verdict || typeof data.runId !== 'string' || typeof data.basisRevision !== 'number' ||
        typeof data.fixture !== 'boolean' || typeof data.physicalDestination !== 'string' ||
        typeof transfer.scopeNotes !== 'string' || !Array.isArray(transfer.alternateSamples) ||
        alternateSamples.length !== transfer.alternateSamples.length || typeof transfer.alternatesChecked !== 'number' ||
        !Number.isSafeInteger(transfer.alternatesChecked) || transfer.alternatesChecked < 0 ||
        typeof transfer.zoneLabelsExcluded !== 'number' || !Number.isSafeInteger(transfer.zoneLabelsExcluded) || transfer.zoneLabelsExcluded < 0 ||
        !(journal.state === 'matched' || journal.state === 'unverified') || typeof journal.detail !== 'string' ||
        !Array.isArray(data.issues) || issues(data.issues).length !== data.issues.length ||
        !Array.isArray(data.exclusions) || strings(data.exclusions).length !== data.exclusions.length ||
        !Array.isArray(data.volumeRoots) || strings(data.volumeRoots).length !== data.volumeRoots.length ||
        names.some(name => typeof counts[name] !== 'number' || !Number.isSafeInteger(counts[name]) || (counts[name] as number) < 0)) {
      throw new Error('The completed final-check report is incomplete. Do not rely on it; run the check again.');
    }
    if (verdict === 'ready' && (count(counts.blockers) > 0 || count(counts.manualAssertions) > 0)) {
      throw new Error('The final-check verdict conflicts with its counts. Do not rely on it.');
    }
    if (verdict === 'ready' && (journal.state !== 'matched' || destination.available !== true ||
        !data.fixture && data.physicalDestination !== 'separate')) {
      throw new Error('The final-check verdict does not establish a current journal export and an available separate destination. Do not rely on it.');
    }
  }
  return { phase, runId: text(data.runId), startedAt: text(data.startedAt), finishedAt: text(data.finishedAt),
    stage: text(data.stage), currentPath: text(data.currentPath), entriesReviewed: count(data.entriesReviewed),
    filesChecked: count(data.filesChecked), bytesCompared: count(data.bytesCompared),
    destination: typeof destination.root === 'string' && typeof destination.id === 'string'
      ? { root: destination.root, id: destination.id, available: destination.available === true } : null,
    verdict, counts: Object.fromEntries(Object.entries(counts).map(([key, value]) => [key, count(value)])),
    issues: issues(data.issues), problem: text(data.problem), basisRevision: typeof data.basisRevision === 'number' ? data.basisRevision : null,
    exclusions: strings(data.exclusions), volumeRoots: strings(data.volumeRoots),
    journalExport: (journal.state === 'matched' || journal.state === 'unverified') && typeof journal.detail === 'string'
      ? { state: journal.state, detail: journal.detail, path: text(journal.path) } : null,
    fixture: data.fixture === true, physicalDestination: text(data.physicalDestination),
    transferSummary: typeof transfer.scopeNotes === 'string'
      ? { scopeNotes: transfer.scopeNotes, alternatesChecked: count(transfer.alternatesChecked), alternateSamples,
          zoneLabelsExcluded: typeof transfer.zoneLabelsExcluded === 'number' ? count(transfer.zoneLabelsExcluded) : null } : null };
}
export function when(value: string | null): string { if (!value) return 'Not available'; const date = new Date(value); return Number.isNaN(date.getTime()) ? value : date.toLocaleString(); }
export function headline(report: Report): string {
  if (report.phase === 'idle') return 'Not checked yet';
  if (report.phase === 'running') return 'Checking';
  if (report.phase === 'cancelled') return 'Check cancelled';
  if (report.phase === 'error') return 'Check could not finish';
  if (report.phase === 'stale') return 'Check is out of date';
  if (report.verdict === 'ready') return 'Checks passed at that time';
  if (report.verdict === 'manual-review') return 'Your manual review is still needed';
  if (report.verdict === 'attention') return 'Items need attention';
  return 'Result unavailable';
}
