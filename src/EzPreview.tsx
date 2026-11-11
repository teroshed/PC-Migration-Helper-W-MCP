import { useEffect, useRef, useState } from 'react';
import { ArrowLeft, ChevronLeft, ChevronRight, File, Folder, Link2 } from 'lucide-react';
import type { FolderReadCache, FolderReadContext } from './folder-read-cache';
import { baseName, closePreviewBranch, previewBranch, readableBytes } from './model';
import type { Listing, PreviewColumn } from './model';
import { OverflowIndicators } from './OverflowIndicators';
import { isStaleRead } from './read-cache';
import { reviewPathKey } from './ReviewActivity';
import { decisionChoiceLabel } from './classifications';
import type { UiControlRef } from './UIBridge';

const PAGE_SIZE = 100;
const MAX_DEPTH = 48;

export function EzPreview({ path, cache, context, control }: {
  path: string; cache: FolderReadCache; context: FolderReadContext; control: UiControlRef;
}) {
  const [rootPage, setRootPage] = useState(0);
  const [previews, setPreviews] = useState<PreviewColumn[]>([]);
  const [retries, setRetries] = useState<Record<number, number>>({});
  const strip = useRef<HTMLDivElement>(null);
  const revealDepth = useRef<number | null>(null);
  const listings = useRef(new Map<number, { page: number; value: Listing }>());
  const columns = [{ path, page: rootPage, scrollTop: 0 }, ...previews];

  useEffect(() => {
    const depth = revealDepth.current;
    if (depth === null) return;
    revealDepth.current = null;
    const column = strip.current?.querySelector<HTMLElement>('[data-ez-depth="' + depth + '"]');
    column?.scrollIntoView({ block: 'nearest', inline: 'nearest' });
    column?.querySelector<HTMLHeadingElement>('h4')?.focus({ preventScroll: true });
  }, [previews]);

  function browse(depth: number, childPath: string): void {
    const column = columns[depth];
    const listed = listings.current.get(depth);
    const entry = listed?.value.entries.find(item => reviewPathKey(item.path) === reviewPathKey(childPath));
    if (!column || !listed || listed.page !== column.page || reviewPathKey(listed.value.path) !== reviewPathKey(column.path)
      || entry?.kind !== 'folder' || entry.problem || depth + 1 >= MAX_DEPTH) {
      throw new Error('Choose a readable folder from the current preview page.');
    }
    if (previews[depth]?.path === entry.path) return;
    revealDepth.current = depth + 1;
    setPreviews(current => previewBranch(current, depth, entry.path));
  }

  function close(depth: number): void {
    if (depth < 1 || !columns[depth]) throw new Error('Choose an open child preview.');
    revealDepth.current = depth - 1;
    setPreviews(current => closePreviewBranch(current, depth));
  }

  function page(depth: number, value: number): void {
    const column = columns[depth];
    const listed = listings.current.get(depth);
    if (!column || !listed || listed.page !== column.page || reviewPathKey(listed.value.path) !== reviewPathKey(column.path)
      || !Number.isInteger(value) || value < 0 || value >= Math.max(1, Math.ceil(listed.value.total / PAGE_SIZE))) {
      throw new Error('Choose an available page from the current preview.');
    }
    if (depth === 0) setRootPage(value);
    else setPreviews(current => current.map((item, index) => index + 1 === depth ? { ...item, page: value } : item));
  }

  function refresh(depth: number): void {
    if (!columns[depth]) throw new Error('Choose an open preview.');
    setRetries(current => ({ ...current, [depth]: (current[depth] ?? 0) + 1 }));
  }

  control.current = {
    read: () => ({ columns: columns.map((column, depth) => ({
      path: column.path, page: column.page, total: listings.current.get(depth)?.value.total ?? null,
    })) }),
    execute: async command => {
      const depth = typeof command.depth === 'number' ? command.depth : -1;
      if (command.mode === 'preview' && typeof command.path === 'string') browse(depth, command.path);
      else if (command.mode === 'closePreview') close(depth);
      else if (command.mode === 'refreshPreview') refresh(depth);
      else if (command.mode === 'page' && typeof command.page === 'number') page(depth, command.page);
      else throw new Error('Unsupported EZ preview action.');
    },
  };
  useEffect(() => () => { control.current = null; }, [control]);

  return <div className="ez-strip-frame">
    <div className="ez-strip" ref={strip} role="region" aria-label="Folder preview columns" tabIndex={0}>
      {columns.map((column, depth) => <EzPreviewColumn
        key={column.path} column={column} depth={depth} cache={cache} context={context}
        retry={retries[depth] ?? 0} onRetry={() => refresh(depth)}
        nextPath={columns[depth + 1]?.path}
        onRead={value => { listings.current.set(depth, { page: column.page, value }); }}
        onBrowse={child => browse(depth, child)} onPage={value => page(depth, value)}
        onClose={depth ? () => close(depth) : undefined}/>)}
    </div>
    <OverflowIndicators targetRef={strip} axis="horizontal" refreshKey={previews}/>
  </div>;
}

function EzPreviewColumn({ column, depth, cache, context, nextPath, retry, onRetry, onRead, onBrowse, onPage, onClose }: {
  column: PreviewColumn; depth: number; cache: FolderReadCache; context: FolderReadContext;
  nextPath?: string; onRead: (listing: Listing) => void; onBrowse: (path: string) => void;
  onPage: (page: number) => void; onClose?: () => void;
  retry: number; onRetry: () => void;
}) {
  const { path, page } = column;
  const list = useRef<HTMLDivElement>(null);
  const [result, setResult] = useState<{ page: number; value: Listing } | null>(null);
  const [failure, setFailure] = useState<{ page: number; text: string } | null>(null);
  const previousRetry = useRef(retry);
  const publish = useRef(onRead);
  publish.current = onRead;
  const listing = result?.page === page ? result.value : null;
  const error = failure?.page === page ? failure.text : null;
  const pages = Math.max(1, Math.ceil((listing?.total ?? 0) / PAGE_SIZE));
  useEffect(() => {
    let current = true;
    const query = { path, page, search: '', filter: 'all' };
    const force = retry !== previousRetry.current;
    previousRetry.current = retry;
    if (force) setFailure(null);
    const cached = cache.peekRecentListing(query, context);
    if (cached) {
      setResult({ page, value: cached });
      publish.current(cached);
    }
    void cache.listing(query, force).then(value => {
      if (!current) return;
      publish.current(value);
      setResult({ page, value });
      setFailure(null);
    }).catch(cause => {
      // A busy database was already retried; what remains reads as a plain sentence.
      if (current && !isStaleRead(cause)) setFailure({ page, text: cause instanceof Error ? cause.message : String(cause) });
    });
    list.current?.scrollTo({ top: 0 });
    return () => { current = false; };
  }, [cache, path, page, context.derived, context.source, retry]);

  return <section className="ez-preview-column" data-ez-depth={depth} aria-label={'Preview of ' + baseName(path)}>
    <div className="ez-preview-heading">
      {onClose && <button className="icon-button" aria-label={'Close preview of ' + baseName(path)} onClick={onClose}>
        <ArrowLeft size={14} aria-hidden="true"/>
      </button>}
      <h4 tabIndex={-1} title={path}>{baseName(path)}</h4>
    </div>
    <div className="ez-list-frame">
      <div className="ez-preview-list" ref={list} role="region" tabIndex={0} aria-label={'Contents of ' + baseName(path)}>
        {error && <div className="ez-preview-message"><p role="alert">{error}</p>
          <button onClick={onRetry}>Try again</button></div>}
        {!error && !listing && <p className="ez-preview-message" role="status">Reading folder…</p>}
        {listing?.entries.length === 0 && <p className="ez-preview-message">This folder is empty.</p>}
        {listing && <ul>{listing.entries.map(entry => {
          const Icon = entry.kind === 'folder' ? Folder : entry.kind === 'link' ? Link2 : File;
          const description = entry.problem ?? (entry.effective.status === 'attention'
            ? (entry.kind === 'file' ? readableBytes(entry.size) : '')
            : decisionChoiceLabel(entry.effective.status));
          const content = <><Icon size={16} aria-hidden="true"/><span className="ez-entry-name">{entry.name}</span>
            {description && <small>{description}</small>}</>;
          return <li key={entry.path}>{entry.kind === 'folder' && !entry.problem && depth + 1 < MAX_DEPTH
            ? <button className="ez-entry" title={entry.name} aria-expanded={entry.path === nextPath} onClick={() => onBrowse(entry.path)}>
                {content}<ChevronRight size={14} aria-hidden="true"/>
              </button>
            : <div className="ez-entry" title={entry.problem ?? entry.name}>{content}</div>}</li>;
        })}</ul>}
      </div>
      <OverflowIndicators targetRef={list} axis="vertical" refreshKey={listing}/>
    </div>
    {pages > 1 && <div className="ez-preview-pages">
      <button className="icon-button" aria-label={'Previous page in ' + baseName(path)} disabled={page === 0} onClick={() => onPage(page - 1)}><ChevronLeft size={15}/></button>
      <span>{page + 1} / {pages}</span>
      <button className="icon-button" aria-label={'Next page in ' + baseName(path)} disabled={page + 1 >= pages} onClick={() => onPage(page + 1)}><ChevronRight size={15}/></button>
    </div>}
  </section>;
}
