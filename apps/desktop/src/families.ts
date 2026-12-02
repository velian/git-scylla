/**
 * Families in the grid: a main repository with its linked worktrees as child
 * rows under it.
 *
 * Pure: rows, the filter's matches, the sort and the collapse state in, the
 * lines the grid draws out, in order. A repository without worktrees comes
 * out exactly as it went in.
 */
import type { RepoId, RepoRow } from "./bindings";
import { compare, type SortDir, type SortKey } from "./columns";

export type Line = {
  row: RepoRow;
  /** 0 for a top-level row, 1 for a worktree under its parent. */
  depth: 0 | 1;
  /**
   * Shown only as the parent of a matching worktree. Not selectable, and
   * never part of a plan.
   */
  dimmed: boolean;
  /**
   * A linked worktree: its main repository, and whether that is a row here.
   * One that is not is a top-level row of its own.
   */
  worktreeOf: { main: string; listed: boolean } | null;
  /** A parent: its worktrees on show, and what collapsing it hides. */
  family: Family | null;
};

export type Family = {
  /** The worktrees under it, as the filter leaves them. */
  count: number;
  collapsed: boolean;
  /** The most urgent badge among hidden worktrees, when more urgent than the parent's. */
  hiddenBadge: { label: string; rank: number } | null;
};

export type Sort = { key: SortKey; dir: SortDir };

/**
 * The grid's lines.
 *
 * `matching` is the filter's answer, `null` for no filter. Each row matches
 * on its own: a matching worktree brings its parent in dimmed, and a matching
 * parent brings no worktree with it. `isCollapsed` says whether a parent's
 * worktrees are hidden.
 *
 * A family sorts as one unit: by its most urgent member when sorting by
 * badge, by its parent otherwise. Worktrees sort among themselves by the same
 * column.
 */
export function arrange(
  rows: RepoRow[],
  matching: Set<RepoId> | null,
  sort: Sort,
  isCollapsed: (parent: RepoId) => boolean,
): Line[] {
  const matches = (r: RepoRow) => matching === null || matching.has(r.id);
  const byId = new Map(rows.map((r) => [r.id as string, r]));
  const children = new Map<string, RepoRow[]>();
  const tops: RepoRow[] = [];
  for (const r of rows) {
    const main = mainOf(r);
    if (main !== null && byId.has(main)) {
      const list = children.get(main) ?? [];
      list.push(r);
      children.set(main, list);
    } else {
      tops.push(r);
    }
  }

  type Group = { parent: RepoRow; shown: RepoRow[]; dimmed: boolean };
  const groups: Group[] = [];
  for (const parent of tops) {
    const shown = (children.get(parent.id) ?? []).filter(matches);
    if (!matches(parent) && shown.length === 0) continue;
    shown.sort((a, b) => compare(a, b, sort.key, sort.dir));
    groups.push({ parent, shown, dimmed: !matches(parent) });
  }

  const sign = sort.dir === "asc" ? 1 : -1;
  const urgency = (g: Group) =>
    Math.min(...[...(g.dimmed ? [] : [g.parent]), ...g.shown].map((r) => r.badge_rank));
  groups.sort((a, b) => {
    const first = sort.key === "badge" ? sign * (urgency(a) - urgency(b)) : 0;
    return first || compare(a.parent, b.parent, sort.key, sort.dir);
  });

  const lines: Line[] = [];
  for (const { parent, shown, dimmed } of groups) {
    const collapsed = shown.length > 0 && isCollapsed(parent.id);
    lines.push({
      row: parent,
      depth: 0,
      dimmed,
      worktreeOf: markOf(parent, byId),
      family: shown.length === 0 ? null : { count: shown.length, collapsed, hiddenBadge: collapsed ? hidden(parent, shown) : null },
    });
    if (collapsed) continue;
    for (const child of shown) {
      lines.push({ row: child, depth: 1, dimmed: false, worktreeOf: markOf(child, byId), family: null });
    }
  }
  return lines;
}

/** What select-all, and a plan driven by the filter, may take. */
export function selectable(lines: Line[]): RepoId[] {
  return lines.filter((l) => !l.dimmed).map((l) => l.row.id);
}

/**
 * Rows a selection must drop: a parent dimmed as context, and the worktrees
 * under a collapsed parent. A plan acts only on rows that can be picked.
 */
export function unselectable(lines: Line[], rows: RepoRow[]): Set<RepoId> {
  const out = new Set<RepoId>();
  for (const l of lines) {
    if (l.dimmed) out.add(l.row.id);
    if (l.family?.collapsed) for (const id of worktreesOf(rows, l.row.id)) out.add(id);
  }
  return out;
}

/** The worktrees `parent` has among `rows`, shown or not. */
export function worktreesOf(rows: RepoRow[], parent: RepoId): RepoId[] {
  return rows.filter((r) => mainOf(r) === parent).map((r) => r.id);
}

function mainOf(row: RepoRow): string | null {
  return row.kind.type === "Worktree" ? row.kind.value.main : null;
}

function markOf(row: RepoRow, byId: Map<string, RepoRow>): Line["worktreeOf"] {
  const main = mainOf(row);
  return main === null ? null : { main, listed: byId.has(main) };
}

function hidden(parent: RepoRow, shown: RepoRow[]): Family["hiddenBadge"] {
  const worst = shown.reduce((a, b) => (b.badge_rank < a.badge_rank ? b : a));
  return worst.badge_rank < parent.badge_rank
    ? { label: worst.badge_label, rank: worst.badge_rank }
    : null;
}
