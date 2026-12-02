# watch

Turns filesystem events into repository invalidations for the engine.

## Purpose

The watcher answers one question: which repository moved. It does not probe a
repository, read a snapshot, or decide whether a re-probe is currently
allowed. The engine owns all three.

```mermaid
flowchart LR
    FS[Filesystem] -->|notify events| W[Watcher]
    W -->|Invalidation| E[Engine]
    E -->|Vec of Watched roots| W
```

The engine supplies the watcher's index (`Watched` roots). The watcher
supplies `Invalidation` messages. Nothing else crosses the boundary.

## Layers

```mermaid
flowchart TB
    subgraph pure["Pure — unit tested, no filesystem"]
        Index["index::Index<br/>path → repository, longest prefix"]
        Classify["classify::verdict<br/>path → Reprobe or Ignore"]
        Pending["Pending<br/>one debounce window"]
    end
    subgraph io["I/O — tested against a real volume"]
        Watcher["Watcher<br/>notify wiring, debounce timer"]
    end
    Watcher --> Pending
    Pending --> Index
    Pending --> Classify
```

### `index::Index`

Maps a changed path to the repository that owns it. This is a prefix
question: is any ancestor of this path a repository. Entries are a sorted
`Vec`, searched by binary search. A `HashMap` answers whether a path itself is
a repository; it cannot answer whether an ancestor is.

Repositories nest — a submodule, a linked worktree, a checkout under a vendor
directory. The longest matching prefix wins.

The index is rebuilt from scratch whenever the working set changes
(`Index::new`), never mutated in place.

### `classify::verdict`

Given a path already known to belong to a repository, decides `Reprobe` or
`Ignore`.

```mermaid
flowchart TD
    A[Path inside a known repository] --> B{Inside .git?}
    B -- "no (or bare repo)" --> R1[Reprobe]
    B -- yes --> C{Under objects/?}
    C -- yes --> I1[Ignore]
    C -- no --> D{index.lock?}
    D -- created --> I2[Ignore]
    D -- removed --> R2[Reprobe]
    D -- "anything else in .git" --> R3[Reprobe]
```

- Outside `.git` — or anywhere in a bare repository — is `Reprobe`. `git
  status` output depends on the whole worktree; only git can say whether a
  change is significant.
- `.git/objects/**` is `Ignore`. A fetch or `gc` writes thousands of loose
  objects. None is reachable until a ref points at it, and the ref write is a
  separate, reported event.
- `.git/index.lock` being created is `Ignore`; its removal is `Reprobe`.
  Creation marks an operation starting. Probing then reads a torn state.
- Everything else inside `.git` — `HEAD`, `refs/**`, `index`, `packed-refs`,
  `FETCH_HEAD`, `MERGE_HEAD`, `rebase-merge/**` — is `Reprobe`.

### `Pending`

Accumulates one debounce window into a small set of `Invalidation` messages.

| field | type | meaning |
|---|---|---|
| `repos` | `BTreeSet<RepoId>` | repositories to reprobe |
| `discover` | `BTreeSet<PathBuf>` | a `.git` appeared with no known owner |
| `gone` | `BTreeSet<RepoId>` | repositories no longer on disk |
| `rescan` | `bool` | the backend lost history; everything else is void |

A set collapses forty events touching one repository into one entry.

`drain()` orders its output `Gone`, then `Discover`, then `Repos`. The engine
drops a repository before being asked to reprobe it.

## Disappearance

A removed path is checked before classification. What used to be inside it no
longer helps classify it.

Two shapes:

- A directory holding one or more checkouts is removed. Every repository at
  or below that path is gone (`Index::under`).
- A repository's `.git` is removed while its worktree directory remains. That
  repository is gone even though its path still exists.

Disappearance is decided by an `exists` check against the current path, not
by the event's reported kind. FSEvents commonly coalesces a removal into an
event carrying no kind at all.

## Debounce and reindexing

`Watcher::start` spawns a task that folds every raw `notify` event into
`Pending` and drains it on a fixed interval (`DEBOUNCE`, 300ms). One editor
save, or one `git commit`, touches several files inside a single window; the
window reports it as one message.

```mermaid
sequenceDiagram
    participant OS as notify backend
    participant T as debounce task
    participant P as Pending
    participant E as Engine

    OS->>T: raw event
    T->>P: absorb(index, observed)
    OS->>T: raw event
    T->>P: absorb(index, observed)
    Note over T: ticker fires (300ms)
    T->>P: drain()
    P-->>T: [Invalidation, ...]
    T->>E: send each message
```

The watcher's index starts empty. Every event is unattributable until the
application calls `reindex` with the engine's working set — which it does
again whenever a repository is added or removed, however the engine learned of
it. A repository missing from the index is not watched: an edit in it belongs
to no repository and is dropped.

`reindex` indexes every repository it is given, and returns the ids of those
it covers: the ones under a root the watcher watches, git directories
included. Any other — one left over from earlier roots, a cached row under a
root not watched this run, a worktree whose main repository is elsewhere — is
one some event cannot reach, so counting it would claim a coverage nothing
provides. It stays in the index for whatever of it a root does hold. Roots are canonicalized at
`start`, as repository paths are, so a root given through a symlink still
covers what lies under it. The returned list is what the application tells the
engine is watched.

`IndexHandle` refills the index without requiring the caller to hold a lock
across an await point.

## Linked worktrees

A linked worktree keeps its git directory inside its main repository's:
`HEAD`, the index and operation state in `<main>/.git/worktrees/<id>/`, and
refs, config and stash in `<main>/.git/` itself, shared by the whole
**family**. A path-prefix match alone would credit every one of those changes
to the main repository, and a worktree elsewhere on disk would never hear of
them.

So `Watched` carries each repository's `git_dir`, its own, and `common_dir`,
the one it shares (the same directory unless it is a linked worktree), and
the index answers a second prefix question: which known git directory is a
path in. A path in one is attributed before any path match:

| Where | Re-probes |
|---|---|
| `<common>/worktrees/<id>/**` | that worktree alone, refs included |
| `<common>/refs/**`, `packed-refs`, `config`, `logs/refs/**` | every member of the family (`Index::sharing`) |
| anything else in `<common>` (`HEAD`, `index`, `MERGE_HEAD`, …) | the repository whose own git directory it is, if indexed |
| `<common>/worktrees/<id>/**` of a worktree not indexed | `Discover` the main repository, when it is indexed |

`objects/**` and a created `index.lock` are ignored in all of them, as in
`classify::verdict`. A family whose main repository is not indexed still works:
its worktrees are credited with their own directories and with shared refs.

That last row is how `git worktree add` becomes a row without a rescan: the
new entry is written under the main repository's git directory, and
discovering the main repository reads its worktree list, which names the new
worktree wherever it is (see `crates/discovery`). A main repository that is
not indexed is never discovered on its worktrees' account; a new worktree of
one is still found if it appears under a root, by its `.git`.

Removal is the other way round. `git worktree remove` and `git worktree prune`
delete `<common>/worktrees/<id>`, and a linked worktree whose own git
directory is gone is reported `Gone`, alongside the usual rule for a working
tree that went. That is the only sign of removal a worktree outside every root
gives.

`reindex` covers a linked worktree only when its git directories are under a
watched root too. One whose main repository lives outside every root gets no
event for a commit, so claiming it watched would keep a stale row looking
fresh.

## Bare repositories

A bare repository's git directory is its root; there is no separate worktree.
Every path inside it goes through the same `.git`-relative rules classify
applies to a normal repository's `.git`.

`repository_appearing` does not detect a bare repository appearing — there is
no `.git` to spot. Recognizing one needs `HEAD` + `objects/` + `refs/`, which
only a directory walk can confirm.

## Errors

A `notify::Watcher` error, and a `need_rescan()` event, both become
`Invalidation::Rescan`, replacing the current window. The backend has
reported that it cannot say what changed. Nothing gathered before that point
is trustworthy either.

## Testing

`index`, `classify`, and `Pending` are pure and tested without a filesystem.
The `notify` wiring in `Watcher` is tested separately, in the `backend`
module, against a real temporary directory — the one layer a pure unit test
cannot reach.
