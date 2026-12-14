// "Export journal to backup drive": reply shape of the export_journal command and the small
// pure decisions around it (kept out of App.tsx so they can be unit tested).

export interface JournalExport {
  folder: string; destination: string; journalFile: string; hashFile: string; listFile: string;
  sha256: string; journalBytes: number; revision: number; decisionCount: number; noteOnlyCount: number;
  verifiedByReadback: boolean; exportedAt: string;
}

export interface LastExport { exportedAt: string; revision: number }
function exportStorageKey(path: string): string {
  return `pcmh.last-export:${path.replace(/\//g, '\\').toLowerCase()}`;
}
export function readLastExport(storage: Storage, path: string): LastExport | null {
  try {
    const value: unknown = JSON.parse(storage.getItem(exportStorageKey(path)) ?? 'null');
    if (!value || typeof value !== 'object' || Array.isArray(value)) return null;
    const saved = value as Record<string, unknown>;
    if (typeof saved.exportedAt !== 'string' || !Number.isFinite(Date.parse(saved.exportedAt)) ||
        typeof saved.revision !== 'number' || !Number.isSafeInteger(saved.revision) || saved.revision < 0) return null;
    return { exportedAt: saved.exportedAt, revision: saved.revision };
  } catch { return null; }
}
export function rememberLastExport(storage: Storage, path: string, value: LastExport): boolean {
  try { storage.setItem(exportStorageKey(path), JSON.stringify(value)); return true; }
  catch { return false; }
}

function text(value: unknown, name: string): string {
  if (typeof value !== 'string' || !value) throw new Error(`The export reply is missing ${name}, so it is not treated as a finished export.`);
  return value;
}
function whole(value: unknown, name: string): number {
  if (typeof value !== 'number' || !Number.isFinite(value) || value < 0) throw new Error(`The export reply is missing ${name}, so it is not treated as a finished export.`);
  return value;
}

// An incomplete reply must never read as a successful export, so every field is required.
export function parseJournalExport(value: unknown): JournalExport {
  if (typeof value !== 'object' || value === null || Array.isArray(value)) throw new Error('The export reply was not understood, so it is not treated as a finished export.');
  const v = value as Record<string, unknown>;
  return {
    folder: text(v.folder, 'the export folder'), destination: typeof v.destination === 'string' ? v.destination : '',
    journalFile: text(v.journalFile, 'the journal file name'), hashFile: text(v.hashFile, 'the hash file name'), listFile: text(v.listFile, 'the list file name'),
    sha256: text(v.sha256, 'the SHA-256'), journalBytes: whole(v.journalBytes, 'the journal size'), revision: whole(v.revision, 'the journal revision'),
    decisionCount: whole(v.decisionCount, 'the decision count'), noteOnlyCount: typeof v.noteOnlyCount === 'number' ? v.noteOnlyCount : 0,
    verifiedByReadback: v.verifiedByReadback === true, exportedAt: text(v.exportedAt, 'the export time'),
  };
}

// Local "HH:MM" of an ISO timestamp; the raw text when it cannot be read.
export function exportTimeLabel(exportedAt: string): string {
  const date = new Date(exportedAt);
  if (Number.isNaN(date.getTime())) return exportedAt;
  return `${String(date.getHours()).padStart(2, '0')}:${String(date.getMinutes()).padStart(2, '0')}`;
}

// "Last exported 14:02, revision 1280", plus how far the journal has moved on since. Null before any export.
export function exportStatusLine(last: { exportedAt: string; revision: number } | null, currentRevision: number): string | null {
  if (!last) return null;
  const date = new Date(last.exportedAt);
  const when = Number.isNaN(date.getTime()) ? last.exportedAt : date.toLocaleString();
  const line = `Last recorded export for this journal location ${when}, revision ${last.revision} · backup and journal identity not rechecked`;
  if (currentRevision > last.revision) return `${line} · the journal has changed since (now revision ${currentRevision})`;
  if (currentRevision < last.revision) return `${line} · current revision is older; compare the journal before relying on this record`;
  return line;
}

export function exportKeepNote(exportedAt: string): string {
  return `Keep this folder on the backup drive; it is a copy made at ${exportTimeLabel(exportedAt)}, and later decisions are not in it until you export again.`;
}

// The button is disabled while an export runs and while decisions cannot be changed or trusted.
export function exportButtonState(input: { readOnly: boolean; recovery: boolean; busy: boolean }): { disabled: boolean; label: string; reason: string | null } {
  if (input.readOnly) {
    return { disabled: true, label: 'Export journal to backup drive',
      reason: input.recovery ? 'Unavailable until the saved data is recovered.' : 'Unavailable while the window is closing.' };
  }
  if (input.busy) return { disabled: true, label: 'Exporting…', reason: null };
  return { disabled: false, label: 'Export journal to backup drive', reason: null };
}
