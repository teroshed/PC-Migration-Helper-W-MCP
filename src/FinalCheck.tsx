import { useEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import type { UiControlRef } from './UIBridge';
import { OverflowIndicators } from './OverflowIndicators';
import { startVisiblePolling } from './visible-polling';
import { record, readableBytes } from './model';
import './final-check.css';

import { count, headline, issues, parseReport, reviewableSourceIssue, when } from './final-check-model';
import type { IssuePage, Report } from './final-check-model';

export function FinalCheck({ beforeStart, disabled, control, onOpenExport, onReviewPath }: { beforeStart: () => Promise<void>; disabled: boolean; control: UiControlRef; onOpenExport: () => void; onReviewPath: (path: string) => Promise<void> }) {
  const [report, setReport] = useState<Report | null>(null);
  const [problem, setProblem] = useState<string | null>(null);
  const [statusProblem, setStatusProblem] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [page, setPage] = useState<IssuePage | null>(null);
  const [previous, setPrevious] = useState<number[]>([]);
  const alive = useRef(true);
  const busyRef = useRef(false);
  const reportRef = useRef<Report | null>(null);
  const issueList = useRef<HTMLDivElement>(null);
  const readGeneration = useRef(0);
  async function refresh(): Promise<void> {
    const generation = ++readGeneration.current;
    const next = parseReport(await invoke<unknown>('final_check_status'));
    if (!alive.current || generation !== readGeneration.current) return;
    if (reportRef.current?.runId !== next.runId) { setPage(null); setPrevious([]); }
    reportRef.current = next;
    setReport(next);
  }
  useEffect(() => {
    alive.current = true;
    let reading = false;
    async function poll(): Promise<void> {
      if (reading) return;
      reading = true;
      try { await refresh(); if (alive.current) setStatusProblem(null); }
      catch (cause) { if (alive.current) setStatusProblem(cause instanceof Error ? cause.message : String(cause)); }
      finally { reading = false; }
    }
    const stop = startVisiblePolling(() => void poll(), 1500);
    return () => { alive.current = false; readGeneration.current++; stop(); control.current = null; };
  }, [control]);
  async function run(): Promise<void> {
    if (busyRef.current || disabled || reportRef.current?.phase === 'running') return;
    busyRef.current = true; setBusy(true); setProblem(null);
    try { await beforeStart(); await invoke('final_check_start'); await refresh(); }
    catch (cause) { if (alive.current) setProblem(cause instanceof Error ? cause.message : String(cause)); }
    finally { busyRef.current = false; if (alive.current) setBusy(false); }
  }
  async function cancel(): Promise<void> {
    const id = reportRef.current?.runId;
    if (!id || busyRef.current || reportRef.current?.phase !== 'running') return;
    busyRef.current = true; setBusy(true); setProblem(null);
    try { await invoke('final_check_cancel', { runId: id }); await refresh(); }
    catch (cause) { if (alive.current) setProblem(cause instanceof Error ? cause.message : String(cause)); }
    finally { busyRef.current = false; if (alive.current) setBusy(false); }
  }
  async function loadPage(offset: number, history: number[]): Promise<void> {
    const id = reportRef.current?.runId;
    if (!id || busyRef.current) return;
    busyRef.current = true; setBusy(true); setProblem(null);
    try {
      const result = record(await invoke<unknown>('final_check_issues', { runId: id, offset }));
      if (!alive.current || reportRef.current?.runId !== id) return;
      if (!Array.isArray(result.items) || issues(result.items).length !== result.items.length ||
          typeof result.offset !== 'number' || !Number.isSafeInteger(result.offset) || result.offset < 0 ||
          typeof result.total !== 'number' || !Number.isSafeInteger(result.total) || result.total < 0 ||
          !(result.nextOffset === null || typeof result.nextOffset === 'number' && Number.isSafeInteger(result.nextOffset) && result.nextOffset > result.offset)) {
        throw new Error('The issue page was incomplete. Try reading it again.');
      }
      setPage({ items: issues(result.items), offset: count(result.offset), nextOffset: typeof result.nextOffset === 'number' ? result.nextOffset : null, total: count(result.total) });
      setPrevious(history);
    } catch (cause) { if (alive.current) setProblem(cause instanceof Error ? cause.message : String(cause)); }
    finally { busyRef.current = false; if (alive.current) setBusy(false); }
  }
  async function reviewPath(path: string): Promise<void> {
    if (busyRef.current) return;
    busyRef.current = true; setBusy(true); setProblem(null);
    try { await onReviewPath(path); }
    catch (cause) { if (alive.current) setProblem(cause instanceof Error ? cause.message : String(cause)); }
    finally { busyRef.current = false; if (alive.current) setBusy(false); }
  }
  control.current = { read: () => ({ phase: report?.phase ?? null, runId: report?.runId ?? null,
    verdict: report?.verdict ?? null, counts: report?.counts ?? null, basisRevision: report?.basisRevision ?? null,
    issuePage: page ? { offset: page.offset, nextOffset: page.nextOffset, total: page.total } : null, problem: problem ?? statusProblem, busy }),
    execute: async () => { throw new Error('Final check actions require the user in the window.'); } };
  const list = page?.items ?? report?.issues ?? [];
  const c = report?.counts ?? {};
  return <div className="final-check">
    <p className="final-check-intro">Check the saved migration plan before leaving Windows. This reads source and destination evidence; it does not copy or delete files.</p>
    <div className="final-check-actions">
      <button className="primary" disabled={!report || busy || disabled || report.phase === 'running'} onClick={() => void run()}>{report?.phase === 'idle' || !report ? 'Run final check' : 'Run check again'}</button>
      {report?.phase === 'running' && <button disabled={busy} onClick={() => void cancel()}>Cancel check</button>}
    </div>
    {disabled && <p>The check cannot start while the saved journal is unavailable or the window is closing.</p>}
    {problem && <p className="final-check-problem" role="alert">{problem}</p>}
    {statusProblem && <p className="final-check-problem" role="alert">Status unavailable: {statusProblem}</p>}
    <section className="final-check-status" aria-live="polite" aria-atomic="false">
      <h3>{statusProblem ? 'Current status unavailable' : report ? headline(report) : 'Loading check status…'}</h3>
      {statusProblem && <p>The displayed result cannot currently be checked for changes. Do not rely on it.</p>}
      {report?.phase === 'running' && <><p>{report.stage === 'coverage' ? 'Reviewing coverage' : report.stage === 'transfers' ? 'Checking transferred files' : 'Finishing the report'} · {report.entriesReviewed.toLocaleString()} entries reviewed · {report.filesChecked.toLocaleString()} files checked · {readableBytes(report.bytesCompared)} compared</p><progress aria-label="Final check in progress"/>{report.currentPath && <p className="final-check-path">{report.currentPath}</p>}</>}
      {report?.problem && <p className="final-check-problem">{report.problem}</p>}
      {report?.phase === 'stale' && <p>The plan, source evidence, destination or copy activity changed. Run the check again before relying on this result.</p>}
      {report?.phase === 'complete' && <p>This is a point-in-time result. Destination files can change afterwards; it does not prove applications will restore or run. Check again before the final shutdown.</p>}
    </section>
    {report && report.phase !== 'idle' && <>
      <dl className="final-check-facts"><div><dt>Started</dt><dd>{when(report.startedAt)}</dd></div><div><dt>Finished</dt><dd>{when(report.finishedAt)}</dd></div><div><dt>Destination</dt><dd className="final-check-path">{report.destination?.root || 'Unavailable'}{report.destination && !report.destination.available ? ' · unavailable' : ''}</dd></div><div><dt>Destination disk</dt><dd>{report.fixture ? 'Test fixture · physical separation not assessed' : report.physicalDestination === 'separate' ? 'Separate physical disk verified at check time' : report.physicalDestination === 'not-required' ? 'No transfer destination required by this plan' : 'Physical separation not verified'}</dd></div><div><dt>Plan revision</dt><dd>{report.basisRevision ?? 'Unavailable'}</dd></div></dl>
      {(report.phase === 'complete' || report.phase === 'stale') && <><section><h3>What the check found{report.phase === 'stale' ? ' · out of date' : ''}</h3><p>{(c.blockers ?? 0).toLocaleString()} blockers · {(c.issues ?? 0).toLocaleString()} items to review · {(c.manualAssertions ?? 0).toLocaleString()} manual assertions · {(c.manualVerified ?? 0).toLocaleString()} manual entries with comparison evidence</p><p>{(c.redownload ?? 0).toLocaleString()} to redownload · {(c.erase ?? 0).toLocaleString()} excluded from migration · {(c.files ?? 0).toLocaleString()} files · {(c.directories ?? 0).toLocaleString()} folders</p><p>{(c.transferFiles ?? 0).toLocaleString()} transfer files · {(c.filesChecked ?? report.filesChecked).toLocaleString()} checked · {readableBytes(c.bytesCompared ?? report.bytesCompared)} compared</p></section>
      {report.transferSummary && <section><h3>Transfer comparison limits</h3><p>{report.transferSummary.scopeNotes}</p>{report.transferSummary.zoneLabelsExcluded !== null && <p>{report.transferSummary.zoneLabelsExcluded.toLocaleString()} source files had a Zone.Identifier label excluded from the content comparison.</p>}{report.transferSummary.alternatesChecked > 0 && <><p>{report.transferSummary.alternatesChecked.toLocaleString()} separately named destination files were checked.{report.transferSummary.alternateSamples.length > 0 && ` Showing ${report.transferSummary.alternateSamples.length} examples; the journal export retains the mappings:`}</p>{report.transferSummary.alternateSamples.length > 0 && <ul className="final-check-issues">{report.transferSummary.alternateSamples.map((item, index) => <li key={`${item.path}:${index}`}><span className="final-check-path">Source: {item.path}</span><strong className="final-check-path">Backup: {item.destinationPath}</strong></li>)}</ul>}</>}</section>}
      <section><h3>Paths needing attention</h3>{list.length ? <div className="final-check-list-frame"><div ref={issueList} className="final-check-list" role="region" aria-label="Paths needing attention" tabIndex={0}><ul className="final-check-issues">{list.map((item, index) => <li key={`${item.path}:${item.kind}:${index}`}><strong className="final-check-path">{item.path || 'General check'}</strong><span>{item.detail}</span><span>{item.action}</span>{reviewableSourceIssue(item, report.volumeRoots) && <button disabled={busy} onClick={() => void reviewPath(item.path)}>Review path</button>}</li>)}</ul></div><OverflowIndicators targetRef={issueList} axis="vertical" refreshKey={page ?? report?.issues}/></div> : <p>No issue details are currently listed.</p>}
        {!page && (c.issues ?? 0) > list.length && <button disabled={busy} onClick={() => void loadPage(0, [])}>View all {(c.issues ?? 0).toLocaleString()} issues</button>}
        {page && <div className="final-check-pages"><button disabled={busy || previous.length === 0} onClick={() => { const back = previous.at(-1); if (back !== undefined) void loadPage(back, previous.slice(0, -1)); }}>Previous</button><span>{page.total.toLocaleString()} total issues</span><button disabled={busy || page.nextOffset === null} onClick={() => { if (page.nextOffset !== null) void loadPage(page.nextOffset, [...previous, page.offset]); }}>Next</button></div>}
      </section></>}
      {(report.phase === 'complete' || report.phase === 'stale') && <section><h3>Coverage and your next steps</h3><p>Source roots: {report.volumeRoots.length ? report.volumeRoots.join(' · ') : 'Not available'}</p><p>Paths excluded from this check: {report.exclusions.length ? report.exclusions.join(' · ') : 'None reported'}</p><p>Manual assertions require your review. Destination bytes and a usable restore need independent evidence.</p>{report.journalExport && <p>Journal export: {report.journalExport.detail}{report.journalExport.path && <> · <span className="final-check-path">{report.journalExport.path}</span></>}</p>}<p>A current matching journal export is required before wiping. Export it from the main screen, then return here and run this check again.</p><button onClick={onOpenExport}>Go to journal export</button></section>}
    </>}
  </div>;
}
