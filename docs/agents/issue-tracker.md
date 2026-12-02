# Issue tracker: Linear

Issues and specs for this repo live in Linear, in the **Git-scylla** workspace (`https://linear.app/git-scylla`), team **Git-scylla** (key `GIT`). Agents reach it through the Linear MCP connector; check that the connector sees team `GIT` before writing anything, since it may be signed in to another workspace.

## Conventions

- **A spec is a parent issue.** Its description holds the whole spec (problem, decisions, testing, out of scope). Its implementation tickets are **sub-issues** of it, never a single combined tickets issue.
- **A loose item** with no spec is a top-level issue on its own.
- **Triage state is a label**, one of the five roles in `triage-labels.md`. Issues labelled `needs-triage` or `needs-info` sit in the **Backlog** status; `ready-for-agent` and `ready-for-human` issues sit in **Todo**. Type labels (`Bug`, `Feature`, `Improvement`) are added where they fit.
- **Blocking** is a Linear "blocked by" relation between issues, not a line in the text. Overlaps that do not block are "related to" relations.
- **Refer to other issues by identifier** (`GIT-12`), and to landed work by commit hash.
- **Comments and conversation history** go in the issue's comments, not appended to the description. A note on what was done, with the commit, is the last comment before the issue is moved to **Done**.

## When a skill says "publish to the issue tracker"

Search with `list_issues` for an existing issue first, to avoid duplicates. Then create the issue in team `GIT` with `save_issue`: a parent for a spec, with each ticket as a sub-issue (`parentId`), labels and status as above, and blocking relations set with `blockedBy`.

## When a skill says "fetch the relevant ticket"

Read it with `get_issue` and its discussion with `list_comments`. The user will normally pass the identifier (`GIT-NN`) or a Linear URL. For a spec, also list its sub-issues (`list_issues` with `parentId`).

## Wayfinding operations

Used by `/wayfinder`. The **map** is a parent issue with one **child** sub-issue per ticket.

- **Map**: a parent issue whose description is the Notes / Decisions-so-far / Fog body.
- **Child ticket**: a sub-issue of the map, with the question in the description. The ticket type (`research`/`prototype`/`grilling`/`task`) is stated on the first line of the description.
- **Blocking**: "blocked by" relations between children. A child is unblocked when every issue blocking it is **Done**.
- **Frontier**: the map's children that are open, unblocked and unassigned; the lowest identifier wins.
- **Claim**: assign the child and move it to **In Progress** before any work.
- **Resolve**: add the answer as a comment headed `## Answer`, move the child to **Done**, then add a context pointer (gist + identifier) to the map's Decisions-so-far.
