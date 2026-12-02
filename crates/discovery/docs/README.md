# `git-scylla-discovery`

Finds git repositories under a set of root directories.

A raw filesystem walk, not gitignore semantics: the target is frequently
inside a directory a `.gitignore` would exclude. The crate does not read git
state — it only locates repositories and classifies their kind. Reading state
belongs to `probe`.

## Position in the workspace

```mermaid
graph TD
    core["core<br/><i>domain types</i>"]
    discovery["discovery<br/><i>find repositories</i>"]
    engine["engine<br/><i>plan, schedule, run</i>"]

    discovery --> core
    engine --> discovery
```

`discovery` depends on `core` for `RepoId` and `RepoKind`, and on `ignore` for
traversal. It has no dependency on `probe`, `exec`, or `store`.

## Modules

| Module | Owns |
| --- | --- |
| `skip` | Directory-level exclusion: the hard-coded name list, the `.git`-directory test, the iCloud placeholder test |
| `walk` | `Walker`, `WalkOptions`, `Walked`, `RepoFound`, `DiscoveryError`, and repository classification |

## Walking

```
Walker::new(roots).options(opts).walk(tx) -> Walked { found, roots, errors }
```

Results stream through an `UnboundedSender<RepoFound>` as they are found,
rather than collecting into a `Vec` first. `walk` is blocking and runs the
traversal on the calling thread.

Roots are canonicalized and deduplicated before the walk starts. A root that
does not resolve becomes a `DiscoveryError::UnusableRoot`; the walk continues
over whichever roots remain usable.

`Walked::roots` reports those usable roots in the canonical form the walk
used, so a caller can compare them with the paths it was sent without
resolving the roots it passed in a second time. The engine needs exactly that
to know where a scan looked, and it does not touch the filesystem itself.

Each root is classified in a pre-pass, separately from the traversal below it.
`ignore::WalkBuilder` never calls `filter_entry` for a depth-0 entry, so a root
that is itself a repository has to be classified explicitly or it is never
seen.

```mermaid
flowchart TD
    E["directory entry"] --> G{".git directory?"}
    G -->|yes| SK["skip, never descend"]
    G -->|no| D{"iCloud placeholder?"}
    D -->|yes| SK
    D -->|no| H{"hard-skipped name?<br/>(root paths exempt)"}
    H -->|yes| SK
    H -->|no| CV{"inside an already-found repo?<br/>(only when not nested)"}
    CV -->|yes| SK
    CV -->|no| CL["classify"]
    CL -->|repository| REC["record + emit RepoFound<br/>descend once more so children prune"]
    CL -->|not a repository| DESC["descend"]
```

### Two sources

The walk finds repositories; each main repository's **worktree list** finds
its linked worktrees. When a normal or bare repository is accepted, the walk
also reads `<git dir>/worktrees/*/gitdir`, the list `git worktree list`
reads, and emits every worktree it names, wherever that worktree sits on
disk. That reaches worktrees the walk never would: inside the main checkout
(pruned when not nested) and outside every scan root.

- An entry whose folder is gone, one `git worktree prune` would remove, is
  skipped without an error.
- A worktree reached by both sources is emitted once; whichever reaches it
  first wins, and the other is ignored.
- A worktree whose main repository is not found is still found by the walk,
  and is still `Worktree { main }`. The main repository is never added.

Traversal is single-threaded and depth-first, so a directory is always
classified before its children are visited, and the prune decision for a
child never races the classification of its parent. `--nested` controls
whether a repository's own subtree is descended into looking for further
repositories.

## Classification

```mermaid
flowchart TD
    A["dir"] --> B{".git exists?"}
    B -->|is a directory| N["RepoKind::Normal"]
    B -->|is a file| C["read 'gitdir: &lt;path&gt;'"]
    B -->|absent| BA{"HEAD file,<br/>objects/, refs/?"}
    BA -->|yes| BARE["RepoKind::Bare"]
    BA -->|no| NONE["not a repository"]
    C --> P{"resolved path, below<br/>the owner's .git"}
    P -->|"worktrees/&lt;id&gt;"| WT["RepoKind::Worktree { main }"]
    P -->|"modules/&lt;name&gt;"| SUB["RepoKind::Submodule { parent }"]
    P -->|"no .git, but a bare<br/>repository's worktrees/&lt;id&gt;"| WT
    P -->|anything else| N
```

A `.git` file holds `gitdir: <path>`, relative for a submodule and absolute
for a linked worktree. The owning repository is the parent of the first
`.git` directory that resolved path runs through, and the kind is decided
only from what follows that `.git`. The directories above the owner are the
user's to name: a repository under a directory called `worktrees` or `modules`
still has submodules and linked worktrees of the right kind. A bare repository has
no `.git`, so a path with none is a worktree when it is `<owner>/worktrees/<id>`
and the owner is itself a bare repository: `foo.git/worktrees/x` is
`Worktree { main: foo.git }`. If the owner cannot be resolved to a `RepoId`,
the entry falls back to `RepoKind::Normal` rather than being dropped.

A `.git` directory is never itself classified, bare or otherwise, and is
never descended into.

## Skips

`HARD_SKIP_NAMES` (`skip.rs`) lists directory names never descended into:
dependency and build trees (`node_modules`, `target`, `.build`, `Pods`,
caches), and the macOS system trees (`Library`, `System`, `Volumes`, `.Trash`).
`System`, `Library`, and `Volumes` only match at the filesystem locations
macOS actually puts them — a project directory named `System` is not skipped.

A path passed explicitly as a root is exempt from the name-based skip list,
so `git-scylla scan /Volumes/work` still works.

`looks_dataless` detects an iCloud Drive placeholder by its `.icloud` naming
convention. Statting the entry to check more precisely would itself trigger
the download the check exists to avoid.

## Errors

```rust
enum DiscoveryError {
    UnusableRoot(PathBuf),
    Unreadable { path: PathBuf, reason: String },
    MoreUnreadable(usize),
}
```

An unreadable directory inside a root does not abort the walk; it is
collected and returned in `Walked::errors`. The first 20 are reported
individually; beyond that, `MoreUnreadable` reports only a remaining count.

## Cancellation

`Walker::cancel_flag()` returns an `Arc<AtomicBool>` checked once per
directory entry inside the traversal filter. Setting it abandons the walk at
the next entry.

## Identity

`RepoFound::id` is built with `RepoId::from_canonical`, skipping a second
canonicalize syscall. This is sound because every path the walk emits is
already canonical: roots are canonicalized up front and `follow_links(false)`
means no path component below them is ever a symlink.

## Testing

`tests/worktrees.rs` builds linked worktrees with real `git` and covers both
sources: inside the main checkout, outside the roots, pruned, reached twice,
of a bare repository, and without their main repository.

`tests/fixtures.rs` walks the shared fixture set from `git-scylla-testkit`
and asserts the exact set of discoverable paths and their kinds, with and
without `--nested`. Unit tests in `skip.rs` and `walk.rs` cover individual
predicates and walk behavior (pruning, cancellation, unreadable directories,
symlink loops) against ad hoc temporary directories.
