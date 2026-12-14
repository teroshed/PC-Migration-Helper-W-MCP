import { useEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { ArrowLeft, ArrowRight, ChevronDown, File, Folder, LoaderCircle, Sparkles } from 'lucide-react';
import { phaseText, reviewStage, useAssistedInterview, useQuestionChangeGuard } from './Assistance';
import { ezInventoryLabel, scanActionLabel } from './interview-phase';
import type { Question } from './Assistance';
import { inventoryProgressLabel } from './assistance-progress';
import { DESCRIPTIONS, decisionChoiceLabel } from './classifications';
import { childDecisionNote, choicesFor, staleAnswerNote } from './ez-choices';
import type { Choice } from './ez-choices';
import type { FolderReadCache, FolderReadContext } from './folder-read-cache';
import { baseName, parentPath, readableBytes, record } from './model';
import { ezHandledLabel, ezPrimaryButton, initialSelection } from './ui-rules';
import type { Operation } from './model';
import type { UiCommand, UiControlRef, UiRequest } from './UIBridge';
import { EzPreview } from './EzPreview';
import { questionChangedNote } from './question-change';
import './ez-assistance.css';

type PastQuestion = { question: Question; outcome: string; choice?: Choice };
type Connection = { available: boolean; model: string | null };
const QUESTION_LIMIT = 12;

function choiceLabel(choice: Choice): string {
  return choice === 'children' ? 'Review children' : decisionChoiceLabel(choice);
}

export function EzAssistance({
  currentPath, revision, scanSignal, readOnly, onEdit, onOpenMirror, onWorking, onCorrect, onOpenCopy, onOpenFinalCheck, control,
  cache, cacheContext,
}: {
  currentPath: string; revision: number; scanSignal: string; readOnly: boolean;
  onEdit: (operation: Operation, reviewedRevision: number, bridgeOperationId?: string) => Promise<void>;
  onOpenMirror: (path: string) => void;
  onWorking: (working: boolean) => void;
  onCorrect?: (path: string) => void; onOpenCopy?: () => void; onOpenFinalCheck?: () => void;
  control: UiControlRef; cache: FolderReadCache; cacheContext: FolderReadContext;
}) {
  const { interview, reading, problem, refresh } = useAssistedInterview(revision, scanSignal);
  const [working, setWorking] = useState(false);
  const [actionError, setActionError] = useState<string | null>(null);
  const [savedNote, setSavedNote] = useState<string | null>(null);
  const [history, setHistory] = useState<PastQuestion[]>([]);
  const [handled, setHandled] = useState(0);
  const [position, setPosition] = useState<number | null>(null);
  const [draft, setDraft] = useState<{ questionId: string; choice: Choice } | null>(null);
  const [scanDetails, setScanDetails] = useState(() => {
    try { return localStorage.getItem('pcmh.ez-scan-details') === 'true'; }
    catch { return false; }
  });
  const [connection, setConnection] = useState<Connection | null>(null);
  const [provider, setProvider] = useState<'tdsh' | 'manual' | null>(null);
  const [armed, setArmed] = useState(false);
  const [generating, setGenerating] = useState(false);
  const inFlight = useRef(false);
  const heading = useRef<HTMLHeadingElement>(null);
  const reviewRoot = useRef<HTMLDivElement>(null);
  const preview = useRef<UiControlRef['current']>(null);
  const past = position === null ? null : history[position];
  const live = interview?.question;
  // A live question replaced without the owner's action here selects nothing until the owner
  // picks, and a click already on its way is ignored.
  const change = useQuestionChangeGuard(live);
  const question = past?.question ?? live;
  const questionId = question?.id;
  const choices = question ? choicesFor(question) : [];
  const suggested = question?.recommendation === 'review-children' ? 'children' : question?.status;
  const selected = initialSelection<Choice>(change.swapped && !past ? null : suggested, past?.choice,
    draft && draft.questionId === questionId ? draft.choice : null);
  const nextEffect = past ? 'history' : live?.manualConfirmation ? 'compare' : selected ?? null;
  // Decisions saved inside the folder that the selected folder answer will not replace.
  const insideNote = past || !live ? null : childDecisionNote(selected, live.childDecisions, decisionChoiceLabel);
  const scope = interview?.scope;
  const adaptive = interview?.adaptive;
  const scanPhase = interview?.scanPhase;
  const progress = interview?.progress;
  const locked = working || reading || readOnly || Boolean(problem);
  // Scanning this folder while another inventory runs or is paused joins the shared
  // queue and goes first; the other inventory keeps its work.
  const needsScan = interview?.phase === 'needs-scan' || interview?.phase === 'other-scan';
  const canScan = Boolean(scope && (needsScan || (scanPhase === 'error' && interview?.phase !== 'scanning')));
  const waitingModel = adaptive?.phase === 'waiting-model';
  // Without a question: why, in one sentence, and the scan step that continues the review.
  const waitText = interview ? phaseText(interview) : null;
  const scanAction = canScan && needsScan ? waitText?.action ?? null : null;
  const providerOptions = !past && Boolean(scope) && (!live || !live.adaptive);

  useEffect(() => {
    let active = true;
    void invoke<unknown>('ez_tdsh_status').then(value => {
      if (!active) return;
      const result = record(value);
      setConnection({ available: result.available === true, model: typeof result.model === 'string' ? result.model : null });
    }).catch(() => { if (active) setConnection({ available: false, model: null }); });
    return () => { active = false; };
  }, []);

  useEffect(() => { if (questionId) heading.current?.focus({ preventScroll: true }); }, [questionId]);
  useEffect(() => {
    const dialog = reviewRoot.current?.closest<HTMLDialogElement>('dialog');
    if (!dialog) return;
    const updateZoom = () => {
      const zoom = Number.parseFloat(getComputedStyle(document.documentElement).zoom);
      dialog.style.setProperty('--ez-root-zoom', String(Number.isFinite(zoom) && zoom > 0 ? zoom : 1));
    };
    updateZoom();
    const observer = new MutationObserver(updateZoom);
    observer.observe(document.documentElement, { attributes: true, attributeFilter: ['style', 'class'] });
    return () => { observer.disconnect(); dialog.style.removeProperty('--ez-root-zoom'); };
  }, []);
  useEffect(() => () => { control.current = null; }, [control]);

  async function perform(work: () => Promise<void>): Promise<void> {
    if (inFlight.current || locked) throw new Error('Wait for the current review action to finish.');
    inFlight.current = true;
    setWorking(true);
    onWorking(true);
    setActionError(null);
    setSavedNote(null);
    const fromId = live?.id ?? null;
    try {
      await work();
      // The next question this brings is the owner's own doing.
      change.finished(fromId, true);
    } catch (cause) {
      change.finished(fromId, false);
      const raw = cause instanceof Error ? cause.message : String(cause);
      // A question that changed or was answered meanwhile: nothing was saved, and the
      // refresh below shows the current question.
      const message = staleAnswerNote(raw) ?? raw;
      setActionError(message);
      throw new Error(message);
    } finally {
      refresh();
      inFlight.current = false;
      setWorking(false);
      onWorking(false);
    }
  }

  // `bridge` is the agent UI command being applied, so its saves are recorded as the agent's.
  function edit(operation: Operation, bridge?: string): Promise<void> {
    return onEdit(operation, interview?.revision ?? revision, bridge);
  }

  async function connect(route: 'tdsh' | 'manual', bridge?: string): Promise<void> {
    if (locked || inFlight.current || past) throw new Error('The connection cannot change during the current action.');
    if (route === 'tdsh' && !connection?.available) throw new Error('The tdsh connection is unavailable.');
    if (!scope) throw new Error('Choose a review folder first.');
    if (adaptive?.mode !== 'external') {
      await perform(() => edit({ type: 'adaptiveControl', action: 'external', questionLimit: QUESTION_LIMIT }, bridge));
    }
    setProvider(route);
    setArmed(route === 'tdsh');
    setActionError(null);
  }

  useEffect(() => {
    if (provider !== 'tdsh' || !armed || !waitingModel || locked || !connection?.model) return;
    const expectedModel = connection.model;
    setArmed(false);
    setGenerating(true);
    void perform(async () => { await invoke('ez_tdsh_question', { expectedModel }); })
      .catch(() => {}).finally(() => setGenerating(false));
  }, [provider, armed, waitingModel, locked, connection?.model]);

  function stepBack(): void {
    if (working || !history.length || position === 0) throw new Error('No earlier question is available.');
    setPosition(position === null ? history.length - 1 : position - 1);
  }

  function choose(choice: Choice, fromClick = false): void {
    if (fromClick && !change.clickAllowed()) return;
    if (past || locked || !live || !choices.includes(choice)) throw new Error('That choice is unavailable for the current question.');
    setDraft({ questionId: live.id, choice });
  }

  async function advance(mode: 'next' | 'skip', expectedId?: string, expectedChoice?: unknown, bridge?: string): Promise<void> {
    // A click that lands just after the question appeared or changed was meant for what was
    // shown before; an agent's command names the question and choice it expects instead.
    if (expectedId === undefined && !change.clickAllowed()) return;
    if (working || inFlight.current) throw new Error('Wait for the current review action to finish.');
    if (mode === 'next' && !past && live && !live.manualConfirmation && !selected) {
      throw new Error('No decision is selected. Choose one first; the app never selects To Redownload or To be ERASED for you.');
    }
    if (mode === 'next' && expectedId !== undefined && expectedChoice !== nextEffect) {
      throw new Error('The selected decision changed. Read the displayed question again.');
    }
    if (past && mode === 'next') {
      if (position === null || (expectedId !== undefined && expectedId !== past.question.id)) {
        throw new Error('The displayed question changed.');
      }
      setPosition(position + 1 === history.length ? null : position + 1);
      return;
    }
    if (past || !live || (expectedId !== undefined && live.id !== expectedId)) {
      throw new Error('The current question changed. Review it again.');
    }
    if (mode === 'next' && live.manualConfirmation) {
      if (locked) throw new Error('The backup question is unavailable.');
      onOpenMirror(live.kind === 'file' ? parentPath(live.path) ?? live.path : live.path);
      return;
    }
    if (mode === 'next' && (!selected || !choices.includes(selected))) {
      throw new Error('Choose an available decision first.');
    }
    const target = { path: live.path, questionId: live.id };
    await perform(async () => {
      let outcome: string;
      if (mode === 'skip' || selected === 'children') {
        const action = mode === 'skip' ? 'defer' : 'split';
        await edit({ type: 'assist', action, ...target }, bridge);
        outcome = mode === 'skip' ? 'Skipped for now' : 'Children queued for review';
      } else if (selected) {
        await edit({ type: 'assistAnswer', status: selected, ...target,
          ...(live.adaptive && selected !== live.status ? { overrideConfirmed: true } : {}) }, bridge);
        outcome = 'Saved ' + choiceLabel(selected) + (insideNote ? '. ' + insideNote : '');
        setSavedNote(outcome);
      } else {
        throw new Error('Choose a decision first.');
      }
      setHistory(items => [...items.slice(-127), { question: live, outcome, choice: mode === 'next' ? selected ?? undefined : undefined }]);
      setHandled(count => count + 1);
      setDraft(null);
      if (provider === 'tdsh') setArmed(true);
    });
  }

  function changeScanDetails(open: boolean): void {
    setScanDetails(open);
    try { localStorage.setItem('pcmh.ez-scan-details', String(open)); }
    catch { setActionError('The scan details preference could not be saved.'); }
  }

  async function scan(mode: 'current' | 'pause' | 'resume', includeGenerated = false): Promise<void> {
    if ((mode === 'current' && !canScan) || (mode === 'pause' && scanPhase !== 'running')
      || (mode === 'resume' && (scanPhase !== 'paused' || !progress?.pending))) {
      throw new Error('That inventory action is unavailable.');
    }
    await perform(async () => { await invoke('scan', { mode, path: scope ?? currentPath, includeGenerated }); });
  }

  async function execute(command: UiCommand, request?: UiRequest): Promise<unknown> {
    const mode = command.mode;
    const bridge = typeof request?.operationId === 'string' ? request.operationId : undefined;
    if (mode === 'back') return stepBack();
    if (mode === 'correct' && past && onCorrect && !working) return onCorrect(past.question.path);
    if (mode === 'openCopy' && onOpenCopy && !working) return onOpenCopy();
    if (mode === 'restoreDeferred' && !past && (interview?.deferred ?? 0) > 0) {
      return perform(() => edit({ type: 'assist', action: 'restore' }, bridge));
    }
    if ((mode === 'next' || mode === 'skip') && typeof command.questionId === 'string') {
      return advance(mode, command.questionId, command.choice, bridge);
    }
    if (mode === 'choose' && command.questionId === live?.id) {
      const choice = choices.find(item => item === command.choice);
      if (!choice) throw new Error('Choose an available decision.');
      return choose(choice);
    }
    if (mode === 'scanDetails' && typeof command.open === 'boolean') return changeScanDetails(command.open);
    if (mode === 'tdsh' || mode === 'manual') return connect(mode, bridge);
    if (mode === 'cancelTdsh' && generating) return invoke('ez_tdsh_cancel');
    if (mode === 'current' || mode === 'pause' || mode === 'resume') return scan(mode);
    if (mode === 'retry') return refresh();
    if (mode === 'scope' && !scope) return perform(() => edit({ type: 'assist', action: 'scope', path: currentPath }, bridge));
    if (mode === 'local' && adaptive?.mode === 'external' && !live) {
      setArmed(false);
      setProvider(null);
      return perform(() => edit({ type: 'adaptiveControl', action: 'local' }, bridge));
    }
    if (mode === 'revalidate' && adaptive?.phase === 'revalidate') {
      return perform(() => edit({ type: 'adaptiveControl', action: 'resume' }, bridge));
    }
    if (preview.current && (mode === 'preview' || mode === 'closePreview' || mode === 'refreshPreview' || mode === 'page')) {
      return preview.current.execute(command, { command });
    }
    throw new Error('That EZ mode action is unavailable.');
  }

  control.current = {
    read: () => ({ scope, revision: interview?.revision ?? revision, working, reading,
      problem: actionError ?? problem, question, past: Boolean(past),
      position, handled, choices, selected, nextEffect, questionChanged: change.swapped, scanPhase, scanDetails, provider, tdsh: connection, generating,
      preview: preview.current?.read() ?? null }),
    execute,
  };

  function act(mode: string): void {
    void execute({ action: 'ezReview', mode }).catch(() => {});
  }
  const canBack = !working && history.length > 0 && position !== 0;
  const phaseLabel = generating ? 'Asking tdsh…' : working ? 'Saving…' : past ? 'Earlier question' : reviewStage(interview);
  const primary = ezPrimaryButton({ working, locked, past: Boolean(past), live: Boolean(live), manualConfirmation: Boolean(live?.manualConfirmation),
    choice: selected, choiceLabel: selected ? choiceLabel(selected) : null });
  const failAction = (cause: unknown) => setActionError(cause instanceof Error ? cause.message : String(cause));
  const Spotlight = question?.kind === 'folder' ? Folder : File;

  return <div className="ez-review" ref={reviewRoot}>
    <div className="ez-status" role="status"><strong>{phaseLabel}</strong>
      {savedNote && <span className="ez-saved-note">{savedNote}</span>}
      <span>{ezHandledLabel(handled)}
        {adaptive?.mode === 'external' && ' · ' + adaptive.remainingQuestions.toLocaleString() + ' external questions left'}</span>
    </div>
    {(problem || actionError) && <div className="ez-feedback" role="alert">{actionError ?? problem}
      {problem && <button onClick={() => act('retry')}>Try again</button>}</div>}
    {change.swapped && live && !past && !actionError && !problem &&
      <p className="ez-feedback ez-question-changed" role="alert">{questionChangedNote(live.path)}</p>}
    {question ? <>
      <div className="ez-subject">
        <div className="ez-identity">
          <span className="ez-kicker" title={scope ?? undefined}>{scope ?? 'Current review'}</span>
          <Spotlight size={48} aria-hidden="true"/>
          <h3 ref={heading} tabIndex={-1}>{baseName(question.path)}</h3>
          <div className="ez-full-path" role="region" aria-label="Full question path" tabIndex={0}>{question.path}</div>
          <span>{question.kind === 'folder' ? question.files.toLocaleString() + ' inventoried files' : readableBytes(question.bytes)}</span>
        </div>
        {question.kind === 'folder' && <EzPreview key={question.id} path={question.path} cache={cache}
          context={cacheContext} control={preview}/>}
      </div>
      <section className="ez-summary" aria-label={question.source === 'codex' ? 'AI summary' : 'Review summary'}>
        <strong className="ez-summary-label"><Sparkles size={15} aria-hidden="true"/>
          {question.source === 'codex' ? 'AI summary' : 'Review summary'}
          {question.providerModel && <span>· tdsh · {question.providerModel}</span>}</strong>
        <p className="ez-prompt">{question.prompt}</p>
        <p className="ez-reason">{question.reason}</p>
        {past ? <><p className="ez-outcome">{past.outcome}</p>{onCorrect && <button disabled={working} onClick={() => act('correct')}>Change decision for this path</button>}</>
          : choices.length > 0 && <fieldset className="ez-choices" disabled={locked}>
            <legend className="ez-visually-hidden">Choose what to do</legend>
            {choices.map(choice => <label key={choice}
              className={'ez-choice ' + (choice === 'children' ? '' : 'status-' + choice)}
              data-recommended={suggested === choice && question.recommendation !== 'defer'}>
              <input type="radio" name="ez-decision" checked={selected === choice}
                onChange={() => choose(choice, true)}/>
              <span>{choiceLabel(choice)}<small className="ez-choice-description">{choice === 'children' ? 'Review entries inside separately' : DESCRIPTIONS[choice]}</small></span>
              {suggested === choice && question.recommendation !== 'defer' &&
                <small>{question.source === 'codex' ? 'AI suggestion' : 'Suggested'}</small>}
            </label>)}
          </fieldset>}
        {insideNote && <p className="ez-inside-note">{insideNote}</p>}
      </section>
    </> : <div className="ez-wait">
      <Folder size={37} aria-hidden="true"/>
      <h3>{scope ? baseName(scope) : baseName(currentPath)}</h3>
      {reading ? <p>Loading the current review…</p> : waitingModel
        ? <p>{provider === 'tdsh' ? 'Ready for a tdsh question.' : 'A branch is ready for an external question.'}</p>
        : <p>{scope ? waitText?.detail ?? reviewStage(interview) : 'Start with the folder open in the explorer.'}</p>}
      {scope && !reading && waitText?.showProblem && interview?.scanProblem && <p>{interview.scanProblem}</p>}
      {scanAction && <button className="primary" disabled={locked}
        onClick={() => { void scan('current', scanAction === 'scan-generated').catch(failAction); }}>{scanActionLabel(scanAction)}</button>}
      {!scope && !reading && <button disabled={locked} onClick={() => act('scope')}>Review this folder</button>}
      {scope && interview?.phase === 'complete' && <div className="ez-next-steps">
        <p>{interview.deferred.toLocaleString()} skipped · {interview.manualPending.toLocaleString()} manual backups pending · {interview.gaps.toLocaleString()} coverage gaps</p>
        {interview.deferred > 0 && <button disabled={locked} onClick={() => act('restoreDeferred')}>Review skipped items</button>}
        {onOpenCopy && <button disabled={locked} onClick={() => act('openCopy')}>Open copy queue</button>}
        {onOpenFinalCheck && <button disabled={locked} onClick={onOpenFinalCheck}>Open final check</button>}
      </div>}
      {adaptive?.phase === 'revalidate' && <button disabled={locked} onClick={() => act('revalidate')}>Revalidate question</button>}
    </div>}
    {providerOptions && <div className="ez-connection" aria-label="Question source">
      {connection?.available && <button className={waitingModel ? 'primary' : undefined}
        disabled={locked || (provider === 'tdsh' && armed)} onClick={() => act('tdsh')}>
        {provider === 'tdsh' && armed ? 'tdsh connected' : 'Use tdsh'}{connection.model && ' · ' + connection.model}
      </button>}
      {generating && <button onClick={() => act('cancelTdsh')}>Cancel request</button>}
      <button disabled={locked || provider === 'manual'} onClick={() => act('manual')}>Manual MCP</button>
      {adaptive?.mode === 'external' && !live && <button disabled={locked} onClick={() => act('local')}>Use local questions</button>}
      {provider === 'manual' && !live && <span>Request a proposal in the connected AI chat.</span>}
    </div>}
    <section className="ez-scan" aria-label="Background inventory">
      <div className="ez-scan-row">
        <div><strong>{ezInventoryLabel(scanPhase ?? null, interview?.phase, interview?.verifying === true)}</strong>
          {progress && scanPhase && <span>{progress.processed.toLocaleString()} folders{scanPhase === 'running' && ' · ' + progress.workers + ' workers'}</span>}</div>
        <button aria-expanded={scanDetails} aria-controls="ez-scan-details" onClick={() => changeScanDetails(!scanDetails)}>
          Details <ChevronDown size={14} aria-hidden="true"/>
        </button>
        {scanPhase === 'running' && <button disabled={locked} onClick={() => act('pause')}>Pause scan</button>}
        {scanPhase === 'paused' && Boolean(progress?.pending) && <button disabled={locked} onClick={() => act('resume')}>Resume scan</button>}
        {canScan && !scanAction && <button disabled={locked} onClick={() => act('current')}>{scanPhase === 'complete' ? 'Full rescan' : 'Start scan'}</button>}
      </div>
      {scanPhase === 'running' && progress && <progress className="assistance-progress-bar"
        aria-label="Background inventory" aria-valuetext={inventoryProgressLabel(progress)}/>}
      {scanPhase === 'complete' && <progress className="assistance-progress-bar" max={1} value={1} aria-label="Inventory finished"/>}
      <div id="ez-scan-details" className="ez-scan-details" hidden={!scanDetails}>
        {progress && scanPhase ? <p>{progress.files.toLocaleString()} files · {readableBytes(progress.bytes)}
          {progress.pending !== null && ' · ' + progress.pending.toLocaleString() + ' queued'}
          {' · ' + progress.gaps.toLocaleString() + ' gaps'}
          {' · ' + interview.scanSkippedGenerated.toLocaleString() + ' generated folders skipped'}</p> : <p>Start a scan to see inventory counts.</p>}
        {interview?.scanProblem && <p>{interview.scanProblem}</p>}
      </div>
    </section>
    <div className="ez-actions">
      <button disabled={!canBack} onClick={() => { if (canBack) stepBack(); }}><ArrowLeft size={16} aria-hidden="true"/>Back</button>
      <span>{working && <><LoaderCircle className="spin" size={14} aria-hidden="true"/> Working…</>}</span>
      <button disabled={locked || Boolean(past) || !live} onClick={() => { void advance('skip').catch(failAction); }}>
        {live?.recommendation === 'defer' && !past ? 'Skip · Suggested' : 'Skip'}
      </button>
      <button className="primary" disabled={primary.disabled}
        onClick={() => { void advance('next').catch(failAction); }}>
        {primary.label}<ArrowRight size={16} aria-hidden="true"/>
      </button>
    </div>
  </div>;
}
