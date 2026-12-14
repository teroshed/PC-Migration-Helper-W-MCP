<p align="center">
  <img src="docs/overview.svg" alt="PC Migration Helper W/MCP. A Windows folder review flows from source inventory through saved decisions to an explicitly started copy queue." width="1000">
</p>

# PC Migration Helper W/MCP

A Windows desktop app for deciding what to take to a new PC, recording the reasoning, and copying selected files to a separate drive. The local Model Context Protocol (MCP) server lets an agent inspect and navigate the review while you keep control of decisions and copy settings.

<p align="center">
  <a href="#get-started">Get started</a> ·
  <a href="#review-and-copy">Review and copy</a> ·
  <a href="#manual-backup-decisions">Mirror verification</a> ·
  <a href="docs/MCP.md">MCP setup</a> ·
  <a href="docs/RECOVERY.md">Recovery</a> ·
  <a href="LICENSE">Project license</a>
</p>

<table>
  <thead>
    <tr><th scope="col">Review</th><th scope="col">Inventory</th><th scope="col">Copy</th></tr>
  </thead>
  <tbody>
    <tr>
      <td>Preview nested folders side by side. Save decisions, child exceptions, and notes as you work.</td>
      <td>Count files and allocated bytes, hash readable source data with SHA-256, and inspect gaps or changes.</td>
      <td>Run the copy queue from the desktop, preserve paths relative to the source drive, and review per-file outcomes.</td>
    </tr>
  </tbody>
</table>

## Get started

Use Windows 10 or 11 with WebView2, Visual Studio C++ Build Tools, a current Rust MSVC toolchain, and Node.js 26. The build uses npm, Tauri, React, and Rust. See the [Tauri Windows prerequisites](https://v2.tauri.app/start/prerequisites/).

From a local checkout, run these in PowerShell.

```powershell
npm ci
npm run tauri -- dev
```

The default source roots are `C:\` and `E:\`. The copy destination is `F:\` on a different volume. A missing drive appears as unavailable. By default the app creates a writable `runtime` directory beside the executable; choose an absolute `--data-dir` to place its working files elsewhere.

<details>
<summary>Build an executable and try it on disposable folders</summary>

Build a source executable with these commands. With the default Cargo target directory, the executable is `src-tauri\target\release\migration-master.exe`. A custom `CARGO_TARGET_DIR` changes its location.

```powershell
npm run tauri -- build --no-bundle --ci -- --locked
```

```powershell
$fixture = Join-Path (Get-Location).Path 'runtime\demo'
New-Item -ItemType Directory -Force -Path (Join-Path $fixture 'source'), (Join-Path $fixture 'destination')
Set-Content -LiteralPath (Join-Path $fixture 'source\sample.txt') -Value 'Disposable sample'
& .\src-tauri\target\release\migration-master.exe --fixture-root $fixture
```

The fixture window uses these sibling directories for source and destination. Its journal and runtime data stay under the fixture directory. You can also set `MIGRATION_MASTER_FIXTURE_ONLY=1` before compiling a test build to require a fixture at launch.

</details>

## Review and copy

1. Open a drive and click a folder name to enter it. Use the folder arrow to preview contents in the next column, or use the decision filter to narrow the main listing.
2. Right-click a row or open its **⋯** menu to mark it. Add notes from the decision panel. Folder decisions flow to eligible children, and specific child decisions override them. Derived folder summaries distinguish unanimous, mixed, undecided, and unknown observed coverage. The copy queue uses saved decisions.
3. Use **Count & hash** to inspect the current folder or all available source drives. Coverage and the notification bell show inaccessible paths and observed changes.
4. Open the copy queue, check the destination, and start the intended batch. **Copy everything** runs over eligible **Migrate now** marks and reads and compares the bytes of existing regular files on its source and destination. The explicit final Last Moment batch also performs this comparison. **Migrate last moment** has both per-entry and final-batch actions. Page through the queue to see every marked path. A conflict, skipped data, a changed source or an interrupted monitoring interval can return a copied mark to review. Recheck it against the displayed destination. **Auto-copy** starts off for each window session. While enabled, it can act on new **Migrate now** marks, including ones you direct an agent to save.

A running copy keeps the marks it started with. Changing a decision inside, or above, what it is copying stops it and says so; start another pass to use the current marks. Decisions elsewhere, including new **Migrate now** marks, leave it running and are copied by the next pass. The queue preserves paths below each source root. It copies regular files and empty folders, verifies the unnamed data stream with SHA-256, and records outcomes. Existing different content stays intact. For an individual conflict you can explicitly review and choose a separate unused filename. A downloaded file is copied without its `Zone.Identifier` ("from the internet") label stream; the copy status counts these files in `zoneLabelsLeftBehind`, and the mirror comparison likewise ignores that label. Any other extra stream, links, offline data, and inaccessible paths can leave coverage gaps. **To be ERASED** records review intent; it does not delete source files.

### Final check before leaving Windows

Finish the regular and Last Moment copies, close programs still writing to those files, and choose **Export journal**. Open **Final check** from the main toolbar or the EZ completion screen and choose **Run final check**. The check reads the current source folders, verifies selected files against their destinations with SHA-256, and checks that the external journal export matches the saved journal. It verifies that the backup is on a physical disk separate from every configured source. Progress and cancellation are available during the read. Re-running starts a fresh comparison.

**Items need attention** lists paths and what to do next. An unresolved manual backup, a missing or different copy, an unreadable item, or an unverified journal export can block the check. **Your manual review is still needed** means the journal records your confirmation and the app lacks an independent comparison for it. A current matching mirror can supply byte evidence. **Checks passed at that time** applies to the listed source drives and saved plan. The report lists intentional erase and redownload decisions by count, policy exclusions, sample alternate backup names, and the download-label exception. After changes, repeat the check. For databases, profiles or saves that matter to you, also open a small restored copy in the program that uses it.

The window's close button hides it to the notification-area icon; scans, checksums and copies keep running. Click the icon to show the window again. **Exit…** in the icon's menu saves pending edits, stops work safely, and checkpoints local data before exiting. A blocked checkpoint keeps the app open with **Retry Exit** and **Cancel Exit**. Launch with `--no-tray` to make the close button exit instead.

Only one copy of the app can use a data folder at a time. Two copies on the same scan databases keep each other from checkpointing them. Launching the app again on the same data folder brings the open window to the front instead. Test fixtures have their own data folders and are not affected. Use the [recovery guide](docs/RECOVERY.md) if restoring an older journal.

<details>
<summary>Keyboard controls</summary>

Use <kbd>Tab</kbd> and <kbd>Shift</kbd>+<kbd>Tab</kbd> to move between controls. On a folder row, <kbd>Enter</kbd> opens the folder and <kbd>→</kbd> previews it. In a preview, <kbd>←</kbd> closes that preview and returns to its parent. Use <kbd>↑</kbd> and <kbd>↓</kbd> to move through entries, or press <kbd>↓</kbd> from a column heading to find an entry that needs attention.

<kbd>Space</kbd> and <kbd>Shift</kbd>+<kbd>F10</kbd> open a row’s decision menu. <kbd>Ctrl</kbd>+<kbd>Space</kbd> toggles the row’s selection. Use <kbd>Esc</kbd> to close a menu or dialog. From a row, <kbd>Esc</kbd> goes to search, and from the search toolbar it returns to the drive buttons. <kbd>Ctrl</kbd>+<kbd>Z</kbd> outside an editing field undoes your previous decision or note; changes made by an AI agent are left to the agent's own Undo. Undo is refused when the other side changed the same path afterwards.

Selection is separate from keyboard focus and the details panel. It stays with the review drive across pages, filters and previews. **Review selection** shows the exact entries and hidden count before applying a grouped mark. Grouped Undo reviews and restores the entire eligible group together.

At the end of the search field, <kbd>→</kbd> moves to **Known folders**. Press <kbd>→</kbd> again to open the decision filter. The filter also opens when reached with <kbd>Tab</kbd>. Use the arrow keys and <kbd>Enter</kbd> to choose a filter.

</details>

## Manual backup decisions

**Marked for Manual Backup** records a manual copy that is still pending and can flow to eligible children as intent. **Confirmed Manual Backup** records your explicit assertion for the selected path. Children retain their own review state. An unmarked parent can show a summary when its observed children are individually confirmed. Observed source changes return an affected confirmation to **Needs attention**.

While the app runs, live monitoring decides: a change after you confirm returns the confirmation to **Needs attention**, and a difference that a later scan or checksum pass finds without such a change predates your confirmation. When you confirm a folder, the app re-reads it in the background so that it has a record of the folder as you confirmed it. A restart or a monitoring break leaves an interval in which changes were not observed. A confirmed or **Already on F:** folder then needs attention until a fresh inventory scan of the whole folder shows nothing changed since that record, or a complete checksum comparison shows nothing changed. After launch the app re-reads those folders in the background, one already-inventoried folder at a time, so an unchanged folder returns without a manual scan. While an inventory is running, that re-read waits and happens when the inventory ends, completed or paused. If the app was closed before that first re-read finished, the folder stays in **Needs attention** after the next restart until you confirm it again. A file whose contents changed while the app was closed but whose size and modified time did not is found only by a checksum comparison. The re-check pauses for a running inventory and stops when you exit; other folders never inventoried need a scan or checksum comparison. Generated folders the app does not read (node_modules, caches, build output) are not part of this check: a mark returns when everything the app reads is unchanged, and only a generated folder's presence and its own entry in its parent are compared, not its contents. A confirmed file stays current while its size and modified time match. While monitoring is not running for a drive, its confirmations stay in **Needs attention**.

The app records confirmation time, provenance and source metadata. Destination checksum comparison and restore evidence have their own scope. Both manual choices stay outside automated copy batches. Existing **Already on F:** decisions retain their original selected-path behavior.

Open **Manual mirror** to bind two exact folder roots and compare matching relative paths. The read-only comparison reports equal, missing, different and extra entries, plus inaccessible or unsupported gaps. You can record an explicit confirmation for reviewed frozen membership after resolving or excluding gaps. Later additions require their own review. An earlier comparison stays visible as dated evidence after reopen or a monitoring break.

## AI Assistance and adjustable layout

Open **AI Assistance**, choose the current folder and complete its metadata inventory. The interview presents one question at a time with **Approve**, **Override**, **Review children** and **Defer**. Likely local exceptions are considered before their parents, and uncertain branches default to keeping data. Deferred branches and coverage gaps stay visible. Pending manual backups receive an explicit confirmation question after the ordinary review decisions.

Choose **External model** to let a connected MCP client propose questions from a bounded packet of opaque IDs and statistics. The packet omits paths, names, notes and file contents. You still choose the answer. **Local questions** stays available without an external client. The app does not start a paid model call on its own.

Drag sidebar or folder-column dividers to resize them, or focus a divider and use the arrow keys. An edge warning appears before a sidebar collapses or a column fills the workspace. Reopen controls restore the saved widths and preview branch. **Ctrl+End** on a folder divider fills its pane. Compact toolbar mode keeps labeled **Path** and **Search** controls available. Layout, filter and review context are saved automatically.

## Work with an MCP agent

Register the bundled stdio server with your MCP client and leave the native app open. An agent can read folder metadata, saved decisions, audit progress, and the currently rendered review columns. It can navigate or reveal a path without clearing your filter. **Follow AI’s movement** is a window preference that reveals paths as the agent touches them when the review is idle.

Agent suggestions are stored separately. User-directed changes retain their provenance and use the current app session and journal revision. The bridge also exposes grouped marking, mirror evidence, guarded copying, recovery, window controls and retained draft inspection. Discover tools from the matching build. Copying requires explicit confirmation and current queue/volume fences; an exact retry returns its receipt without starting another job. See [MCP setup and tool usage](docs/MCP.md), the [EZ mode walkthrough for an AI](docs/EZ-MODE-FOR-AI.md) and the [desktop/HTTP/MCP action map](docs/ACTION-PARITY.md).

An agent cannot, on its own say-so, mark anything **To be ERASED**, **To Redownload**, **Already on F:** or **Confirmed Manual Backup**, confirm a manual mirror, start or resume copying, turn **Auto-copy** on, or recover the journal. Such a request saves nothing at first. The header shows **AI request waiting**, and a dialog describes exactly what would happen in the app's own words, with the agent's stated reason quoted. Only your click on **Allow once** in this window lets the agent repeat that same request, one time. **Deny**, Escape or ten minutes without an answer leave everything unchanged. Changes an agent makes through the window, such as an EZ review answer, are recorded as the agent's, so your Undo does not revert them.

## Data and coverage

The app data directory holds the review journal, recovery copy, inventory, audit, copy receipts and private gateway descriptor. Include the journal and independent copy effect history in your backup plan. To use another writable location, launch the executable with `--data-dir` and an absolute directory path, then point the MCP server at that directory’s descriptor.

Live change events are not logged inside throwaway folders: your temporary folders (`TEMP`/`TMP` at launch) and the Windows `Temp` folder, plus any folders listed in `change-log-exclusions.json` in the runtime directory, for example `{"folders": ["E:\\Temp", "E:\\Caches"]}`. Each listed folder must be an absolute path inside C:\ or E:\; other entries are ignored and reported. A change inside these folders does not flag a confirmation above them, and a confirmation on a path inside one always shows **Needs attention**. Inventory, checksums, listing, marking and copying still include them. The checksum status shows the effective list as a stated limit.

Use `--journal-file` with an existing absolute journal filename to retain a journal stored separately from the runtime directory. Fixture runs use their own journal and reject regular-run journal overrides.

The audit checks readable unnamed file streams. Allocation totals count hard-linked entries individually. Access failures, skipped links, unsupported streams, and unavailable paths can leave coverage gaps. A green **Already on F:** mark records your manual assertion. Copy receipts and source checksums cover the reported files and byte streams. Confirm the files and application state you need by testing a restore before retiring a source drive.

## Development

```powershell
npm run build
npm test
cargo test --locked --manifest-path src-tauri/Cargo.toml
```

The frontend and MCP bridge tests use simulated data. Native tests use isolated temporary folders and exercise Windows file handling, persisted decisions, and guarded copy behavior. The app source is available under the [project license](LICENSE).
