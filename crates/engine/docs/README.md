# git-scylla-engine

The action engine for git-scylla: policy, planning, scheduling, and job execution
for operating on many git repositories at once.

The CLI and the desktop shell are both thin surfaces over this crate. Neither
Tauri nor a terminal is visible from here.

## Position in the workspace

```mermaid
flowchart TD
    cli["apps/cli"]
    desktop["apps/desktop (Tauri)"]
    engine["git-scylla-engine"]
    core["git-scylla-core\ndomain types: Action, RepoSnapshot, Job..."]
    discovery["git-scylla-discovery\nwalks directories for repos"]
    probe["git-scylla-probe\nreads git status/refs"]
    exec["git-scylla-exec\nruns git subprocesses"]
    store["git-scylla-store\nstartup cache"]
    watch["git-scylla-watch\nfilesystem invalidation events"]

    cli --> engine
    desktop --> engine
    engine --> core
    engine --> discovery
    engine --> probe
    engine --> exec
    engine --> store
    engine --> watch
```

`engine` depends on every other domain crate. Nothing depends on `engine`.

## The actor

One `tokio::task` owns every mutable map: repository snapshots, jobs,
batches, scans, the scheduler, probe bookkeeping. A walker, a probe pool, a
job scheduler, a watcher, and a fetch tick all write into that state.

`EngineHandle` is the public interface. It sends `Cmd` over an `mpsc`
channel and exposes a `broadcast::Receiver<Event>`. Both are cheap to clone;
the CLI and every GUI window hold their own handle.

`Engine::start` spawns the actor and returns a handle. `Engine::shutdown`
stops it and waits for in-flight jobs and scans to finish.
`Engine::cancel_and_shutdown` cancels them instead — queued jobs never start,
running ones have their process groups killed, and running scans are cancelled
as `cancel_scan` would — and is what an application that is quitting wants.
A cancelled scan removes no cached row, so quitting mid-scan keeps the rows
its walk had not reached.
Both write the startup cache before the actor exits; cancelling also writes it
the moment it is asked, so a caller that gives up waiting still leaves the
state at quit behind.

Dropping an `Engine` stops nothing: the actor runs until one of the two is
called.

### Dropped events

The channel holds `EVENT_BACKLOG` events per subscriber. One that falls
further behind loses the oldest and is told so with `RecvError::Lagged`, and
the event it was waiting for may have been among them. So anything that waits
for one particular event can also ask: `batch_status` says whether a batch is
running or finished, with the same summary its `BatchDone` carried, and
`scan_status` says whether a scan is running or settled, with its discovery
errors. Neither needs any event to have been seen. A waiter told it lagged
asks, and if the answer is still "running" it waits on: the event it wants
comes after the answer, so it is still ahead in the channel.

`scan_to_completion` and the CLI's wait for a batch both work this way. A scan
is remembered for the last few that settled, and a batch for as long as the
engine keeps it; past that the answer is `Unknown`, which says nothing about
how it turned out.

Every job's cancellation token is a child of one the actor holds for shutting
down, a background fetch's as much as a batch's. Cancelling a batch cancels
its own token; shutting down cancels the parent.

### Task boundaries

The actor loop itself never blocks. Anything that touches disk or a
subprocess runs on a separate task and reports back through one internal
`mpsc` channel, which the actor loop drains alongside `Cmd`.

`Actor::on_cmd` is a synchronous function, and that is how the claim is kept
rather than merely stated: a command either answers from state the actor
already holds or spawns a task. Adding an `await` to it means making it
`async` again, which is the moment to spawn instead.

```mermaid
flowchart LR
    subgraph actor["actor task (single, owns all state)"]
        loop["run() loop:\ncmd_rx, internal_rx, timers"]
    end

    subgraph spawned["spawned per operation"]
        walk["walk (blocking thread)"]
        probeT["probe (async, via Arc<dyn Probe>)"]
        job["run_job (async, via git-scylla-exec)"]
    end

    handle["EngineHandle::send/ask"] -->|Cmd| loop
    loop -->|spawns| walk
    loop -->|spawns| probeT
    loop -->|spawns| job
    walk -->|Internal::Found / WalkFinished| loop
    probeT -->|Internal::Probed| loop
    job -->|Internal::JobFinished| loop
    loop -->|Event| bus["broadcast::Sender<Event>"]
```

Cancelling a scan sets an `AtomicBool` the walker checks. Cancelling a batch
cancels a `CancellationToken` that every job in it shares. Neither requires
the actor loop to wait.

### The I/O seams

Reading a repository's live state — a `git status`, a ref, a tag list —
always goes through `Arc<dyn Probe>`. The actor never opens a `.git`
directory itself. Tests substitute a fake `Probe` and drive planning and
scheduling with no filesystem at all.

Finding repositories on disk is a separate concern, `git-scylla-discovery`'s
`Walker`. It also reports where it looked — the roots it opened, in canonical
form, and the directories it could not read — so the engine never resolves a
path itself to learn that. Running a job's git commands is a third, `git-scylla-exec`'s
subprocess wrapper, used by `runner`.

## Modules

| Module | Role |
|---|---|
| [`handle`](../src/handle.rs) | The public face: `Cmd`, `Event`, `Config`, `EngineHandle`, and `Engine`, which starts and stops the actor |
| [`engine`](../src/engine.rs) | The actor: owns all mutable state, runs the loop, and dispatches each `Cmd` and internal message. Its methods are split by subject into [`engine/repos`](../src/engine/repos.rs) (walks, probes, invalidations, the cache file), [`engine/jobs`](../src/engine/jobs.rs) (batches and jobs), [`engine/fetch`](../src/engine/fetch.rs) (automatic fetching and the network verdict) and [`engine/planning`](../src/engine/planning.rs) (ref questions and undo waits) — more of `impl Actor`, not boundaries |
| [`plan`](../src/plan.rs) | Turns an `Action` template, a `Selection`, and a set of snapshots into a `PlanTemplate`; `resolve` finishes one into a `Plan`; also `undo` |
| [`policy`](../src/policy.rs) | Pure eligibility rules and fetch backoff/quarantine — no I/O, no clock |
| [`sched`](../src/sched.rs) | Admits queued jobs under global, per-host, and per-repo concurrency limits; `Limits::deadline_for` gives each action its deadline |
| [`probe_traffic`](../src/probe_traffic.rs) | Decides which repositories are owed a probe, and debounces watcher-triggered ones |
| [`scans`](../src/scans.rs) | What each running scan awaits, its progress, and when it settles; the last few settled scans |
| [`startup_cache`](../src/startup_cache.rs) | When the startup cache is served, which cached rows a settled scan drops, and when it is written back |
| [`runner`](../src/runner.rs) | Executes one job: an `Action`'s steps as git subprocesses, then reverse-order cleanup |
| [`selection`](../src/selection.rs) | `Selection` — which repositories an action targets |

`policy`, `sched`, `probe_traffic`, `scans` and `startup_cache` hold state or
logic with no I/O and no clock of their own; every input, including time, is a function argument.
That is what makes them exhaustively testable by stating a situation rather
than producing one.

## Planning a batch

A `Plan` is a pure description of what a batch would do. It is computed
without running anything, rendered identically by the CLI and the GUI, and
confirmed before any job starts.

```mermaid
flowchart LR
    action["Action template\n+ Selection\n+ snapshots"]
    filter["filter by Selection"]
    eval["policy::evaluate\nper snapshot"]
    elig["Eligible"]
    skip["Skip(reason)"]
    resolve["resolve()\nper-repo templating"]
    plan["Plan\neligible / skipped / warning"]
    view["Plan::view()"]
    pv["PlanView\n(strings only)"]

    regate["policy::evaluate\nper resolved action"]

    action --> filter --> eval
    eval -->|eligible| elig --> resolve --> regate
    regate -->|eligible| plan
    regate -->|ineligible| skip
    eval -->|ineligible| skip --> plan
    plan --> view --> pv
```

### Families

A repository and its linked worktrees share one git directory, and two
rules in a plan follow from that. They are rules across the rows of a plan,
not about any one repository, so they run after the gate rather than in it.

- **One member per family** fetches, and one is dev tagged: a fetch is every
  member's, and every member would work out the same next tag. The member is
  the main checkout when it is in the plan, otherwise the first by path; the
  others are `FetchedWithFamily` or `TaggedWithFamily`.
- **A branch checked out in another worktree** is skipped up front for
  Checkout, Checkout Default and Sync Default, as `CheckedOutElsewhere`, since
  git would refuse it. When two rows of the plan want the same branch, the
  main checkout gets it, otherwise the first by path. This runs after both
  passes of the gate, because a sync or a switch to the default branch names
  its branch only once resolving has named the trunk. A bare main repository
  holds no branch, as git ignores its HEAD here. An undo resolves against the
  family's other members too, not only the repositories it touches.

`policy::evaluate` is the one gate every action passes through. Most actions
are blocked by a stale snapshot, a bare repository, an operation already in
progress, a detached HEAD, or a dirty worktree; `Fetch` is exempt from all
but the first two, since it never touches the worktree.

Before any of that it validates the names the user typed, and refuses one
that begins with `-`: a revision, branch name, start point or remote that
`steps()` would place in git's argument list as an option. A branch `-D` from
`main` is `git branch -D main`. This is validating rather than gating — the
name is a fact the user typed, and the remedy is to type another — and it sits
in `evaluate` only so that it is applied to the action as it will run: it
catches a name a placeholder rendered for one repository, and the second pass
is what sees those. `-` alone as a
checkout target is git's name for the previous branch and is allowed. `Custom`
is exempt: its argument list is the user's own, and acknowledged as such.

It runs twice: on the template, so that a repository heading for a skip is
never asked a ref question, and again on the resolved action, because
`SyncDefault`'s last rule — already on the trunk, and dirty — needs a trunk
name only resolving can supply, as does `CheckoutDefault`'s "already on its
default branch". `PlanTemplate` carries the `now` and `policy` of the first
pass into the second, so the two judge alike and the second can only differ
where a resolved fact was missing the first time. Every other
variant's arm reads the snapshot and fields resolving does not touch, which is
what makes the repeat free of surprises rather than merely cheap.

Planning is two steps, and only the gap between them touches disk.

`plan` decides everything a snapshot can decide, filling in a push remote, a
commit message template, a branch name. What it cannot answer it leaves alone
and returns a `PlanTemplate`, which is a separate type precisely so a plan
still full of templates cannot be mistaken for one that runs.

`resolve` finishes the job, given the answers as an argument. Three questions
need more than a snapshot — whether a ref exists, a repository's default
branch, and the next dev tag name — and the actor's only remaining part in
planning is to ask them: `queries_for` says what to ask and of whom, one
`Probe::refs` call per distinct question, read once per plan rather than once
per row.

The asking happens on a spawned task. `ref_requests` builds the requests from
actor state synchronously — the only half that touches the actor's maps — and
everything after that is self-contained, so the reads, the resolution and the
reply all happen off the actor task. A plan that takes a second to resolve
costs the engine no responsiveness at all. A row whose question went unanswered is skipped as `SnapshotStale`;
a row that needed no cold fact never consults the answers at all.

The grouping follows each row's *own* action, not the template's. `checkout
main` is one question asked of every repository; `checkout release/{repo}`
renders differently per repository, and `undo` returns each repository to its
own branch, so both ask once per distinct ref.

`PlanView` carries only display data: no `Action`, no `SkipReason`. The CLI's
text renderer and the GUI's plan sheet both consume `PlanView`, so they
cannot present two different plans for the same input.

`undo` mirrors `plan`: it derives a repair action per finished job (a
checkout back to `branch_before`, or a reset to `head_before`), skips a job
whose repair is undefined or whose HEAD has moved since, then runs the same
`evaluate` gate.

An undo plan has no template of its own; it borrows the first eligible row's
repair. When no row is eligible — a fetch batch, a batch that is itself an
undo, a batch the engine never had — there is nothing to borrow, and
`Plan::action` is `None` rather than a reset to some placeholder commit. Its
headline reads `Undo in N repos` and names no reset, and starting it records
no jobs: a skip needs an action to be a skip of.

Those checks are only as good as the snapshot they read, and the one the
engine holds can predate a commit made outside it — without a watcher, nothing
says the repository changed. So asking for an undo plan re-probes every
repository the batch touched and plans from those answers alone. Each probe is
numbered as it starts, and only one started after the request counts: a probe
already in flight may have read the repository before it moved. The actor does
not wait; it keeps the reply aside, as a scan keeps its pending set, and plans
when the last answer arrives.

The probe timeout is each probe's own, and it starts when the probe takes one
of the probe slots (one per core), not when it was asked for: re-probing a
large batch queues behind those slots, and a repository is not stale for
having waited its turn. The engine holds every probe to that timeout whether
or not the probe honours its deadline, and one that overruns it — a `git
status` that hangs — answers with a timed-out snapshot, which reads no HEAD
and is skipped as `SnapshotStale`. So the queue always drains, and the undo
needs only a safety net: when asked, it counts the probes owed or in flight,
any of which can be ahead of its own, and waits one probe timeout for each
wave of them the slots can run, plus one. A repository still busy with a job
cannot be probed until the job settles, and the undo does not wait the job
out: if its re-probe has not answered within that same bound, it too is
skipped as `SnapshotStale`, and the plan returns without it.

## Scheduling and running jobs

A batch produces one `Job` per eligible repository. Each job becomes a
`Ticket` in the scheduler, runs through `runner::run_job`, and settles back
into the actor, which releases its resources and asks for a fresh probe.

```mermaid
flowchart TD
    ticket["Ticket\n(job, repo, host, class, network)"]
    busy{"repo busy?"}
    perrepo["per_repo queue\n(waits for that repo alone)"]
    ready["ready[class] queue\n(User before Background)"]
    acquire["acquire:\nglobal permit, then host permit"]
    launch["Launch\n(permits held)"]
    run["runner::run_job\nforward steps, then reverse cleanup"]
    settle["job_settled\nrelease permits, re-probe the family"]

    ticket --> busy
    busy -->|yes| perrepo
    busy -->|no| ready --> acquire --> launch --> run --> settle
    settle -->|repo free| perrepo -.->|promoted| ready
```

Three limits apply at once: one **family** runs one job at a time, a global
semaphore caps network and local concurrency separately, and a per-host
semaphore caps concurrent network jobs to the same remote. Permits are
acquired global-first, host-second, and the global permit is released
immediately if the host is saturated — the fixed order rules out deadlock
between the two.

A finished job re-probes every member of its family the engine holds, not
only its own repository: a fetch moves remote refs the members share, and a
branch, tag or stash changes their shared local refs. A member busy with a job
of its own is probed after that job, since an owed probe waits while its
repository is busy.

A family is a repository and its linked worktrees, which share one git
directory; a repository with no worktrees is a family of one. The lock is the
family's (`Ticket::family`) because two jobs in one git directory race on its
refs even when they run in different worktrees. `Scheduler::is_busy` still
answers for the repository itself, and `is_family_busy` for the family.

Each step of a job has a deadline, chosen from its action by
`Limits::deadline_for` when the actor spawns it. Network actions get a minute.
A commit gets ten, because its hooks are the user's own code. Every other local
action — checkout, reset, stash, branch, a local dev tag, a custom command not
marked as network — gets a minute, because a checkout killed part-way leaves a
half-updated worktree. The match is exhaustive, so a new action does not
compile until someone has chosen its deadline. A step that runs past its
deadline has its process group killed, and its transcript says how long it was
given.

`runner::run_job` turns an `Action` into an ordered list of steps and runs
them one at a time. On the first failure, remaining steps are marked
`NotRun` rather than attempted. A cleanup pass then runs in reverse over
whatever completed — a `stash pop` for a `stash push`, a checkout back to the
original branch — regardless of whether the forward pass succeeded, and is
not cancellable. A step guarded by `compensate_if_moved` has the ref read
before and after it; if it did not move, its compensation is skipped and the
transcript says there was nothing to put back. If the ref could not be read,
the compensation is skipped too and the cleanup counts as failed.

`probe_traffic` tracks, per repository, whether a probe is owed and why:
`Definite` (the actor knows something changed — a job finished, a command
asked) always proceeds; `Observed` (a filesystem watcher event) is debounced
to at most one probe per repository per interval. A repository already
running a job is never re-probed underneath it.

When the watcher reports that its backend lost history
(`Invalidation::Rescan`), nothing says which repositories changed, so every
repository the engine holds is owed a `Definite` probe — one each, by the same
path as any other, so one running a job is probed once the job finishes. No
discovery walk is started: a repository that appeared while history was lost
is found by the next scan, not by the rescan.

A probe's answer is stored only for a repository the engine still holds. One
reported gone while its probe was running stays gone: its answer is not
stored, not announced, and does not mark the startup cache for a write. A scan
that was waiting on it stops waiting when it is removed, since a probe owed to
a removed repository may never start.

## Fetch scheduling

Background fetches are paced by `FetchHealth`, carried on each
`RepoSnapshot` and advanced by pure functions in `policy`.

```mermaid
stateDiagram-v2
    [*] --> Due
    Due --> Due: attempt ok
    Due --> BackingOff: attempt failed
    BackingOff --> BackingOff: attempt failed, below threshold
    BackingOff --> Due: attempt ok
    BackingOff --> Quarantined: failures >= quarantine_after
    Quarantined --> Due: user fetch (manual_attempt)
```

The fetch itself — prune, no tags — is `policy::BACKGROUND_FETCH`, defined
once: `due` judges repositories against it, the engine runs it, and the
desktop app's fetch-now command runs it early.

`due` selects repositories whose schedule has come round and that still pass
`policy::evaluate` for `BACKGROUND_FETCH`, one per family: a family shares its
remote refs, so one fetch is every member's. The member chosen is the one
`policy::family_leaders` names, its main checkout when that is due, otherwise
the first by path. A plan that fetches applies the same rule, and skips the
other members as `SkipReason::FetchedWithFamily`.

The schedule is the family's too. Whichever member fetched, the health the
attempt produces is keyed by the family (its jitter included) and copied to
every member the engine holds, and `last_fetch` reads the newest
`FETCH_HEAD` of the git directory and all its worktrees. `after_attempt` advances the
schedule after a background attempt. `manual_attempt` resets backoff and
quarantine before applying the same transition, so a fetch the user asked for
always starts a clean cycle regardless of the repository's prior failures.

A probe does not reset fetch health. Its answer starts a repository at
`Due` when it has a remote and at `Disabled` when it has none, and after that
the engine carries its own health from one snapshot to the next. Only a
successful probe that finds no remotes overrides it. A probe that timed out
or errored read nothing, so its snapshot keeps the previous health as it was:
a slow `git status` does not lift a quarantine or cut a backoff short.

The fetch scheduler is gated on the first scan having settled: nothing
fetches until the initial walk of the working set is done.

The engine looks for repositories that are due every `fetch_tick`, or every
fetch interval when that is shorter, and each look also refreshes the network
verdict. The pace follows the interval as it is now, not as it was at start:
lowering it brings the looks closer together, and raising it lets them fall
back to `fetch_tick`. A changed pace starts one period out, so changing the
interval is never a look of its own.

## The startup cache

Unless the cache is `CacheMode::Off`, the first scan serves the previous
run's rows for the same roots before its walk has found anything. Each is
marked `from_cache`, which makes it stale: nothing that needs a fresh snapshot
may use it until a probe replaces it.

A cached row that a scan did not confirm is removed when the scan settles,
but only where the scan looked: under a root its walk could open, and not
under a directory the walk could not read. A cancelled scan removes nothing,
because its walk may have stopped anywhere. Elsewhere, not finding a
repository says nothing about it — a drive that is not mounted, a directory
macOS privacy settings have closed — so its row stays, still marked as from
the cache, until a scan that can look there confirms or removes it.

With `CacheMode::ReadWrite` the cache is written after a short debounce when
something has changed, and again on stopping. Every row is written, those
still from the cache as they were read, so a short scan does not take the
previous run's fetch health with it.

## Testing

`policy`, `plan`, and `sched` take every input as an argument, including
time, so their tests state a scenario directly rather than building one. The
engine as a whole is tested against a fake `Probe` (the `testkit` feature on
`git-scylla-probe` and `git-scylla-core`), so batch execution, scheduling,
and plan resolution are exercised without real git repositories on disk.
