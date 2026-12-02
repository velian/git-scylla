# apps/desktop/src

The React frontend for git-scylla's desktop app. A Tauri webview, not a
browser page: every mutation and every read of repository state crosses IPC
to `apps/desktop/src-tauri`, which forwards to `git-scylla-engine`. This
crate holds no domain logic — eligibility, planning, and execution all live
in the engine.

## Position in the workspace

```mermaid
flowchart TD
    frontend["apps/desktop/src\nReact frontend"]
    desktop["apps/desktop/src-tauri\nTauri commands"]
    engine["git-scylla-engine"]

    frontend <-->|"Tauri IPC"| desktop
    desktop --> engine
```

`apps/cli` is the other surface over the same engine; this frontend does not
know it exists, and vice versa.

## Modules

| Module | Owns |
| --- | --- |
| [`App.tsx`](../App.tsx) | The shell: layout, selection, filtering, menu commands |
| [`engine/client.ts`](../engine/client.ts) | Every `invoke` and `listen` call, typed |
| [`bindings/`](../bindings) | Generated types, mirroring the Rust side |
| [`useScan.ts`](../useScan.ts) | Discovery: rows, scan progress, discovery errors |
| [`useRoots.ts`](../useRoots.ts) | Configured roots and the scan that follows a change to them |
| [`roots.ts`](../roots.ts) | Grouping repositories under their root, for the sidebar |
| [`jobs.ts`](../jobs.ts) | The drawer's state: batches and jobs, folded from events |
| [`guard.ts`](../guard.ts) | Whether a guarded plan may be confirmed yet |
| [`columns.ts`](../columns.ts) | Grid column ordering and sorting |
| [`families.ts`](../families.ts) | Worktrees under their parent: grouping, family order, dimmed parents, collapse |
| [`Grid.tsx`](../Grid.tsx) | The repository table |
| [`ActionBar.tsx`](../ActionBar.tsx) | Buttons and menus that propose actions |
| [`Compose.tsx`](../Compose.tsx) | Small forms for actions that need input first |
| [`PlanSheet.tsx`](../PlanSheet.tsx) | The confirmation dialog |
| [`Drawer.tsx`](../Drawer.tsx) | Running and finished batches, and job transcripts |
| [`Settings.tsx`](../Settings.tsx) | Editor, terminal, custom-command and worktree configuration |
| [`useDismiss.ts`](../useDismiss.ts) | Shared click-outside/Escape handling for popovers |

## Bindings

`bindings/` is generated from the Rust types by `scripts/bindings.sh` and
checked for drift in CI. `engine/client.ts` imports from it exclusively; no
type crossing the IPC boundary is redeclared by hand.

## State shape

`App.tsx` composes two hooks and holds the rest as plain `useState`:

```mermaid
flowchart TD
    App["App.tsx"]
    useScan["useScan\nrepos, scanning, progress, errors"]
    useRoots["useRoots\nconfigured paths, Config"]
    jobsState["batches: jobs.Drawer\n(local useState)"]

    App --> useScan
    App --> useRoots
    App --> jobsState
    useRoots -->|"rescan(paths)"| useScan
```

`useScan` and `jobs.ts` each split into a pure fold and a thin hook. The fold
takes the current state and one tick of `UiEvent[]` and returns the next
state; the hook wraps it in `useState` and owns the I/O the fold cannot do:
asking the engine again after a lagged channel. `useScan` re-reads the
snapshot. For the drawer, `App.tsx` asks `batch_status` of every batch
`jobs.unsettled` still shows running, and folds each answer in with
`jobs.settle`, since a dropped `BatchDone` would otherwise leave its batch
running for ever.

A single listener in `App.tsx` receives every event tick and hands it to both
folds:

```mermaid
sequenceDiagram
    participant Engine as engine.onEvents
    participant App as App.tsx
    participant Scan as useScan (fold)
    participant Jobs as jobs.apply (fold)

    Engine->>App: UiEvent[] (one tick)
    App->>Scan: scan.apply(events)
    App->>Jobs: jobs.apply(prev, events, now)
```

## The action flow

Every mutation goes through the same four steps. `Refresh` and `fetch_now`
are the only exceptions — neither changes repository state, so neither opens
a sheet.

```mermaid
sequenceDiagram
    participant Bar as ActionBar / menu
    participant App as App.tsx
    participant Engine as engine (Rust)
    participant Sheet as PlanSheet

    Bar->>App: propose(action, selection)
    App->>Engine: engine.plan(action, selection)
    Engine-->>App: PlanSheet { plan, view }
    App->>Sheet: render(sheet)
    Sheet->>App: onConfirm()
    App->>Engine: engine.startBatch(plan)
    Engine-->>App: BatchId
```

`PlanSheet` renders no prose of its own. `headline`, `phrase`, `detail`, and
button labels all arrive from `PlanView`, composed in `crates/engine`. The
component decides layout only: modal, disclosure rows, which control holds
focus.

Undo reuses this same flow. `undoBatch` calls `engine.planUndo(batchId)`,
which returns a `PlanSheet` like any other action; confirming it calls
`engine.startUndo` instead of `engine.startBatch`.

## Selection and filtering

Selection is a `Set<RepoId>`, independent of sort order and of the filter.
Filtering narrows what `Grid` shows; it does not change what is selected.

The filter text is evaluated by the engine, not parsed here:

```mermaid
flowchart LR
    input["filter text"] -->|"debounced, 120ms"| query
    query -->|"engine.selectRepos(expr)"| ids["RepoId[]"]
    ids --> matching["matching: Set&lt;RepoId&gt;"]
    matching --> lines["arrange(repos, matching, sort, isCollapsed)"]
```

## Worktrees

A repository's linked worktrees are child rows under its own row, the
parent; together they are a family. `families.arrange` is the pure function
from rows, the filter's matches, the sort and the collapse state to the lines
`Grid` draws, so all of this is tested without a DOM (`families.test.ts`):

- A family sorts as one unit: by its most urgent member when sorting by
  badge, by the parent otherwise, with its worktrees ordered among
  themselves by the same column.
- The filter matches each row on its own. A matching worktree brings its
  parent in **dimmed**: context only, never selectable, never in a plan. A
  matching parent brings no worktree with it.
- A worktree whose main repository is not a row is a top-level row, marked
  the same way, its tooltip saying so.
- A collapsed parent shows "N worktrees", and the most urgent hidden badge
  when it is more urgent than its own.

What select-all takes, and so what a filter-driven plan acts on, is
`families.selectable`: the lines on screen less the dimmed ones. Collapsing a
parent, or a filter that dims a selected parent, drops those rows from the
selection (`families.unselectable`). The keyboard cursor moves
through the same lines; ← and → close and open the parent under it.

Collapse state is in the config: `worktrees_start` (Settings, "Worktrees
start", expanded by default) and `collapsed`, the state picked per parent,
remembered across restarts and cleared when `worktrees_start` changes.

There is one grammar for selection expressions, in the engine; the CLI's
`--select` uses the same parser.

## Testing

Unit tests target the pure folds and functions — `useScan.test.ts`,
`jobs.test.ts`, `guard.test.ts`, `families.test.ts` — and one component test,
`Grid.test.tsx`, covers keyboard and pointer selection and the worktree rows. Component tests use
`@testing-library/react`; there is no end-to-end suite in this crate.
