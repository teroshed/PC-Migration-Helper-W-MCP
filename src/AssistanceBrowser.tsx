import { useLayoutEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { PreviewFolderColumn, RowClassificationMenu } from './FolderColumns';
import type { ColumnActions, RowMenuTarget, RowSuggestion } from './FolderColumns';
import { OverflowIndicators } from './OverflowIndicators';
import type { FolderReadCache } from './folder-read-cache';
import { MAX_COLUMN, MIN_COLUMN } from './ReviewLayout';
import { reviewPathKey } from './ReviewActivity';
import { parentPath, parseEntry } from './model';
import type { Entry, PreviewColumn, Status } from './model';
import type { UiControlRef } from './UIBridge';

const EMPTY_ACTIVITY = { paths: new Map(), nowMs: 0 };
const NOOP = () => {};
const defaultColumn = (path: string): PreviewColumn => ({ path, page: 0, scrollTop: 0, width: 310 });

export function localRowSuggestion(entry: Entry): RowSuggestion {
  if (entry.problem || !['file', 'folder'].includes(entry.kind)) {
    return { source: 'local', label: 'Review access', reason: 'Check this entry separately before relying on its coverage.' };
  }
  if (entry.effective.stale) {
    return { source: 'local', label: 'Review changes', reason: 'The entry changed since its saved decision.' };
  }
  if (entry.kind === 'folder' && /^(?:node_modules|_cacache|\.npm-cache|\.pnpm-store|__pycache__|\.next|\.nuxt|\.svelte-kit)$/i.test(entry.name)) {
    return { source: 'local', label: 'Check if rebuildable', reason: 'This looks like generated data. Inspect its contents for files you cannot recreate.' };
  }
  return { source: 'local', label: 'Keep for review', reason: 'Preserve this entry unless you can verify that you can recreate it.' };
}

export function AssistanceBrowser({ path, cache, refreshToken, locked, suggestionFor, onCenter, onClassify, controlRef }: {
  path: string;
  cache: FolderReadCache;
  refreshToken: string;
  locked: boolean;
  suggestionFor: (entry: Entry) => RowSuggestion;
  onCenter: (path: string) => void;
  onClassify: (entry: Entry, status: Status) => void;
  controlRef: UiControlRef;
}) {
  const [columns, setColumns] = useState<PreviewColumn[]>(() => [defaultColumn(path)]);
  const [selected, setSelected] = useState<string | null>(null);
  const [menu, setMenu] = useState<RowMenuTarget | null>(null);
  const [refresh, setRefresh] = useState(0);
  const strip = useRef<HTMLDivElement>(null);
  const menuHost = useRef<HTMLDivElement>(null);

  function showColumn(depth: number, focus: boolean): void {
    requestAnimationFrame(() => {
      const column = strip.current?.querySelector<HTMLElement>('[data-column-depth="' + depth + '"]');
      column?.scrollIntoView({ inline: 'nearest', block: 'nearest' });
      if (focus) column?.querySelector<HTMLButtonElement>('.column-review')?.focus({ preventScroll: true });
    });
  }
  function changeColumn(depth: number, patch: Partial<PreviewColumn>): void {
    setColumns(current => current.map((column, index) => index === depth ? { ...column, ...patch } : column));
  }
  function preview(entry: Entry, depth: number, focus = false): void {
    if (entry.kind !== 'folder' || entry.problem || depth >= 47) return;
    setSelected(entry.path);
    setColumns(current => current[depth + 1]?.path === entry.path
      ? current : [...current.slice(0, depth + 1), defaultColumn(entry.path)]);
    showColumn(depth + 1, focus);
  }
  function close(depth: number, focus = false): void {
    if (depth < 1) return;
    setColumns(current => current.slice(0, depth));
    if (focus) showColumn(depth - 1, true);
  }
  function dismissMenu(restoreFocus: boolean): void {
    setMenu(null);
    if (restoreFocus) requestAnimationFrame(() => menu?.invoker?.focus({ preventScroll: true }));
  }
  async function refreshColumn(depth: number): Promise<void> {
    const column = columns[depth];
    if (!column) throw new Error('That assistance column is no longer open.');
    try { await cache.listing({ path: column.path, search: '', filter: 'all', page: column.page }, true); }
    finally { setRefresh(value => value + 1); }
  }
  function firstRow(depth: number): void {
    const column = strip.current?.querySelector<HTMLElement>('[data-column-depth="' + depth + '"]');
    const first = column?.querySelector<HTMLButtonElement>('.entry-select');
    first?.focus();
    if (first?.dataset.entryPath) setSelected(first.dataset.entryPath);
  }
  useLayoutEffect(() => {
  controlRef.current = {
    read: () => ({ root: path, selectedPath: selected, columns, menuPath: menu?.entry.path ?? null }),
    execute: async command => {
      const mode = command.mode;
      if (mode === 'center' || mode === 'preview' || mode === 'menu') {
        if (mode === 'menu' && command.path === null) { dismissMenu(true); return; }
        const requestedPath = command.path;
        if (typeof requestedPath !== 'string') throw new Error('Choose a displayed path.');
        const row = Array.from(strip.current?.querySelectorAll<HTMLElement>('.entry-row') ?? [])
          .find(item => item.dataset.entryPath && reviewPathKey(item.dataset.entryPath) === reviewPathKey(requestedPath));
        const actualPath = row?.dataset.entryPath;
        if (!row || !actualPath) throw new Error('Choose a currently displayed assistance entry.');
        const entry = parseEntry(await invoke('get_review_entry', { path: actualPath }));
        if (!row.isConnected || entry.path !== actualPath) throw new Error('The entry changed or became unavailable.');
        if (mode === 'menu') {
          const invoker = row.querySelector<HTMLButtonElement>('.entry-more');
          const bounds = invoker?.getBoundingClientRect();
          if (!invoker || !bounds) throw new Error('The entry menu is unavailable.');
          setMenu({ id: crypto.randomUUID(), entry, x: bounds.right, y: bounds.bottom, invoker });
          return;
        }
        if (entry.kind !== 'folder' || entry.problem) throw new Error('Choose a readable folder to center or preview.');
        const depth = columns.findIndex(column => reviewPathKey(column.path) === reviewPathKey(parentPath(entry.path) ?? ''));
        if (depth < 0) throw new Error('That folder is outside the displayed column.');
        if (mode === 'center') onCenter(entry.path);
        else preview(entry, depth);
        return;
      }
      const depth = command.depth;
      if (typeof depth !== 'number' || !Number.isInteger(depth) || !columns[depth]) {
        throw new Error('Choose a currently open assistance column.');
      }
      if (mode === 'close' && depth > 0) { close(depth); return; }
      if (mode === 'refresh') { await refreshColumn(depth); return; }
      if (mode === 'page' && typeof command.value === 'number' && Number.isInteger(command.value) && command.value >= 0) {
        changeColumn(depth, { page: command.value, scrollTop: 0 }); return;
      }
      if (mode === 'resize' && typeof command.value === 'number' && command.value >= MIN_COLUMN && command.value <= MAX_COLUMN) {
        changeColumn(depth, { width: command.value }); return;
      }
      throw new Error('Invalid assistance browser action.');
    },
  };
  return () => { controlRef.current = null; };
  });

  const actions: ColumnActions = {
    selectedPath: selected, menuPath: menu?.entry.path ?? null, fillDepth: null,
    onSelect: entry => setSelected(entry.path), onToggleSelect: NOOP,
    canGroupSelect: () => false, isGroupSelected: () => false, onRowsDisplayed: NOOP,
    onOpen: onCenter, onOpenByKey: onCenter, onReviewFolder: onCenter,
    onPreview: preview, onPreviewByKey: (entry, depth) => preview(entry, depth, true),
    onCloseByKey: depth => close(depth, true),
    onEscapeRows: () => strip.current?.querySelector<HTMLButtonElement>('.column-review')?.focus(),
    onFirstAttention: (_, depth) => firstRow(depth),
    onResizeColumn: (depth, width) => changeColumn(depth, { width }),
    onMenu: setMenu, onReadPendingChange: NOOP,
    reviewActivity: EMPTY_ACTIVITY, revealPath: null, revealVersion: 0,
  };
  return <div className="assistance-browser">
    <div className="assistance-browser-strip folder-strip-frame">
      <div ref={strip} className="folder-columns-strip" aria-label="Assistance folder previews">
        {columns.map((column, depth) => <PreviewFolderColumn
          key={depth + ':' + column.path} {...actions}
          assistanceRows={{ previewPath: columns[depth + 1]?.path ?? null, suggestionFor }}
          column={column} depth={depth} cache={cache} refreshToken={refreshToken + ':' + refresh}
          onChange={patch => changeColumn(depth, patch)} onClose={depth ? () => close(depth) : undefined}/>)}
      </div>
      <OverflowIndicators targetRef={strip} axis="horizontal" refreshKey={columns.length}/>
    </div>
    <div ref={menuHost}/>
    {menu && menuHost.current && <RowClassificationMenu key={menu.id} target={menu} portalRoot={menuHost.current}
      disabledReason={locked ? 'Wait for the current review operation.' : menu.entry.problem}
      onDismiss={dismissMenu}
      onCenterFolder={menu.entry.kind === 'folder' && !menu.entry.problem ? () => {
        dismissMenu(false);
        onCenter(menu.entry.path);
      } : undefined}
      onChoose={status => { dismissMenu(true); onClassify(menu.entry, status); }}/>}
  </div>;
}
