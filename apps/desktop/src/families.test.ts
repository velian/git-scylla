/** Tests how rows are grouped into families, ordered, filtered and collapsed. */
import { describe, expect, it } from "vitest";
import { arrange, selectable, unselectable, type Line } from "./families";
import type { RepoId, RepoRow } from "./bindings";

const RANK = { conflict: 0, behind: 3, dirty: 5, clean: 7 } as const;

function row(path: string, over: Partial<RepoRow> = {}): RepoRow {
  return {
    badge: "Clean",
    badge_label: "clean",
    badge_rank: RANK.clean,
    stale: false,
    status: "",
    fetch_cell: { status: { type: "NoRemote" }, problem: false, detail: null },
    id: path as RepoId,
    path,
    kind: { type: "Normal" },
    head: { type: "Branch", value: "main" },
    head_oid: null,
    upstream: null,
    remotes: [],
    work: { staged: 0, modified: 0, untracked: 0, conflicted: 0 },
    op: null,
    stashes: 0,
    fetch: { last_attempt: null, last_success: null, schedule: { type: "Disabled" } },
    probed_at: 0,
    outcome: { type: "Ok" },
    from_cache: false,
    ...over,
  };
}

function worktree(path: string, main: string, over: Partial<RepoRow> = {}): RepoRow {
  return row(path, { kind: { type: "Worktree", value: { main: main as RepoId } }, ...over });
}

function badge(label: keyof typeof RANK): Partial<RepoRow> {
  return { badge_label: label, badge_rank: RANK[label] };
}

const open = () => false;
const shut = () => true;
const byName = { key: "name", dir: "asc" } as const;
const byBadge = { key: "badge", dir: "asc" } as const;

/** Each line as `name`, indented for a worktree, `(dim)` when dimmed. */
function shape(lines: Line[]): string[] {
  return lines.map(
    (l) => `${l.depth === 1 ? "  " : ""}${l.row.path.split("/").pop()}${l.dimmed ? " (dim)" : ""}`,
  );
}

const FAMILY = [
  row("/w/app"),
  worktree("/w/app-feature", "/w/app"),
  worktree("/elsewhere/app-fix", "/w/app"),
  row("/w/lib"),
];

describe("grouping", () => {
  it("puts a repository's worktrees under it, wherever they are on disk", () => {
    expect(shape(arrange(FAMILY, null, byName, open))).toEqual([
      "app",
      "  app-feature",
      "  app-fix",
      "lib",
    ]);
  });

  it("leaves a repository without worktrees exactly as it was", () => {
    const [lib] = arrange([row("/w/lib")], null, byName, open);
    expect(lib).toMatchObject({ depth: 0, dimmed: false, worktreeOf: null, family: null });
  });

  it("marks a worktree with its main repository's path", () => {
    const lines = arrange(FAMILY, null, byName, open);
    expect(lines[1].worktreeOf).toEqual({ main: "/w/app", listed: true });
  });

  it("keeps a worktree whose main repository is not in the list at the top, marked", () => {
    const lines = arrange([worktree("/w/orphan", "/gone/main")], null, byName, open);
    expect(shape(lines)).toEqual(["orphan"]);
    expect(lines[0].worktreeOf).toEqual({ main: "/gone/main", listed: false });
  });
});

describe("sorting", () => {
  it("places a family by its most urgent member when sorting by badge", () => {
    const rows = [
      row("/w/a-clean"),
      row("/w/b-parent"),
      worktree("/w/b-wt", "/w/b-parent", badge("conflict")),
      row("/w/c-behind", badge("behind")),
    ];
    expect(shape(arrange(rows, null, byBadge, open))).toEqual([
      "b-parent",
      "  b-wt",
      "c-behind",
      "a-clean",
    ]);
  });

  it("places a family by the parent's name, and orders its worktrees among themselves", () => {
    const rows = [
      worktree("/w/zz-wt", "/w/m"),
      row("/w/z"),
      worktree("/w/aa-wt", "/w/m"),
      row("/w/m"),
      row("/w/a"),
    ];
    expect(shape(arrange(rows, null, byName, open))).toEqual(["a", "m", "  aa-wt", "  zz-wt", "z"]);
    expect(shape(arrange(rows, null, { key: "name", dir: "desc" }, open))).toEqual([
      "z",
      "m",
      "  zz-wt",
      "  aa-wt",
      "a",
    ]);
  });
});

describe("filtering", () => {
  it("brings in the parent of a matching worktree, dimmed and not selectable", () => {
    const matching = new Set(["/w/app-feature" as RepoId]);
    const lines = arrange(FAMILY, matching, byName, open);
    expect(shape(lines)).toEqual(["app (dim)", "  app-feature"]);
    expect(selectable(lines)).toEqual(["/w/app-feature"]);
  });

  it("does not bring a matching parent's other worktrees with it", () => {
    const matching = new Set(["/w/app" as RepoId, "/w/lib" as RepoId]);
    expect(shape(arrange(FAMILY, matching, byName, open))).toEqual(["app", "lib"]);
  });
});

describe("collapsing", () => {
  it("hides the worktrees, and leaves them out of what select-all takes", () => {
    const lines = arrange(FAMILY, null, byName, shut);
    expect(shape(lines)).toEqual(["app", "lib"]);
    expect(selectable(lines)).toEqual(["/w/app", "/w/lib"]);
  });

  it("counts the hidden worktrees and shows the most urgent hidden badge", () => {
    const rows = [
      row("/w/app", badge("dirty")),
      worktree("/w/a", "/w/app", badge("behind")),
      worktree("/w/b", "/w/app", badge("conflict")),
    ];
    const [parent] = arrange(rows, null, byName, shut);
    expect(parent.family).toEqual({
      count: 2,
      collapsed: true,
      hiddenBadge: { label: "conflict", rank: RANK.conflict },
    });
  });

  it("shows no hidden badge that is no more urgent than the parent's own", () => {
    const rows = [row("/w/app", badge("conflict")), worktree("/w/a", "/w/app", badge("behind"))];
    const [parent] = arrange(rows, null, byName, shut);
    expect(parent.family?.hiddenBadge).toBeNull();
  });

  it("collapses only the parents it is asked to", () => {
    const rows = [...FAMILY, worktree("/w/lib-wt", "/w/lib")];
    const lines = arrange(rows, null, byName, (id) => id === "/w/app");
    expect(shape(lines)).toEqual(["app", "lib", "  lib-wt"]);
    expect(lines[0].family?.collapsed).toBe(true);
    expect(lines[1].family?.collapsed).toBe(false);
  });
});

describe("what may not stay selected", () => {
  it("is a dimmed parent and the worktrees under a collapsed one", () => {
    const rows = [...FAMILY, worktree("/w/lib-wt", "/w/lib")];
    const matching = new Set(["/w/app-feature", "/w/lib", "/w/lib-wt"] as RepoId[]);
    const lines = arrange(rows, matching, byName, (id) => id === "/w/lib");
    expect([...unselectable(lines, rows)].sort()).toEqual(["/w/app", "/w/lib-wt"]);
  });

  it("is nothing when no row is dimmed or hidden by its family", () => {
    expect(unselectable(arrange(FAMILY, null, byName, open), FAMILY).size).toBe(0);
  });
});
