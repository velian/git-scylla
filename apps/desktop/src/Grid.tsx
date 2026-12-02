import {
  forwardRef,
  useEffect,
  useImperativeHandle,
  useMemo,
  useRef,
  useState,
} from "react";
import type { RepoId, RepoRow } from "./bindings";
import {
  branch,
  name,
  outcomeDetail,
  relativePath,
  webUrl,
  type SortDir,
  type SortKey,
} from "./columns";
import { engine } from "./engine/client";
import { arrange, worktreesOf, type Line } from "./families";
import { FetchCellView } from "./FetchCell";
import { useDismiss } from "./useDismiss";

const COLUMNS: { key: SortKey; label: string; className: string }[] = [
  { key: "name", label: "Name", className: "col-name" },
  { key: "path", label: "Path", className: "col-path" },
  { key: "branch", label: "Branch", className: "col-branch" },
  { key: "badge", label: "State", className: "col-badge" },
  { key: "status", label: "Status", className: "col-status" },
  { key: "fetch", label: "Fetch", className: "col-fetch" },
];

export type Sort = { key: SortKey; dir: SortDir };

export type GridHandle = {
  focusFirst: () => void;
};

type Props = {
  /** Every row, whether or not the filter matches it: a parent a matching
   * worktree brings in is drawn from here. */
  rows: RepoRow[];
  /** The filter's matches, or `null` for no filter. */
  matching?: Set<RepoId> | null;
  /** Are this parent's worktrees hidden? */
  isCollapsed?: (parent: RepoId) => boolean;
  onCollapse?: (parent: RepoId, collapsed: boolean) => void;
  roots: string[];
  selected: Set<RepoId>;
  onSelected: (next: Set<RepoId>) => void;
  onError: (e: unknown) => void;
  sort: Sort;
  onSort: (next: Sort) => void;
};

export const Grid = forwardRef<GridHandle, Props>(function Grid(
  { rows, matching = null, isCollapsed = never, onCollapse, roots, selected, onSelected, onError, sort, onSort },
  ref,
) {
  const [anchor, setAnchor] = useState<RepoId | null>(null);
  const [menu, setMenu] = useState<{ row: RepoRow; x: number; y: number } | null>(null);
  const [cursor, setCursor] = useState<RepoId | null>(null);
  const cursorRow = useRef<HTMLTableRowElement>(null);
  const container = useRef<HTMLDivElement>(null);
  const fromPointer = useRef(false);

  const lines = useMemo(
    () => arrange(rows, matching, sort, isCollapsed),
    [rows, matching, sort, isCollapsed],
  );
  // What the cursor moves through and a selection can take: a dimmed parent
  // is only there as context.
  const sorted = useMemo(() => lines.filter((l) => !l.dimmed).map((l) => l.row), [lines]);

  useEffect(() => {
    cursorRow.current?.scrollIntoView({ block: "nearest" });
  }, [cursor]);

  useImperativeHandle(
    ref,
    () => ({
      focusFirst() {
        if (sorted.length === 0) return;
        setCursor(sorted[0].id);
        setAnchor(sorted[0].id);
        // preventScroll: the grid is taller than its scroll port, so the
        // browser's own focus scroll would pin its top to the top of the
        // content pane and take the filter and action bar with it. The
        // cursor effect scrolls the landing row into view instead.
        container.current?.focus({ preventScroll: true });
      },
    }),
    [sorted],
  );

  function toggleSort(key: SortKey) {
    onSort(sort.key === key ? { key, dir: sort.dir === "asc" ? "desc" : "asc" } : { key, dir: "asc" });
  }

  function onKeyDown(e: React.KeyboardEvent) {
    if (sorted.length === 0) return;
    const here = cursor === null ? -1 : sorted.findIndex((r) => r.id === cursor);

    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      const step = e.key === "ArrowDown" ? 1 : -1;
      const to = here === -1 ? (step === 1 ? 0 : sorted.length - 1) : clamp(here + step, sorted.length);
      const row = sorted[to];
      setCursor(row.id);
      if (e.shiftKey && anchor !== null) {
        onSelected(extendedTo(to));
      } else {
        setAnchor(row.id);
        onSelected(new Set([row.id]));
      }
      return;
    }

    if (e.key === "ArrowLeft" || e.key === "ArrowRight") {
      const line = here === -1 ? undefined : lines.find((l) => l.row.id === sorted[here].id);
      if (line?.family && line.family.collapsed !== (e.key === "ArrowLeft")) {
        e.preventDefault();
        collapse(line);
      }
      return;
    }

    if (e.key === " ") {
      e.preventDefault();
      if (here === -1) return;
      toggle(sorted[here].id);
      return;
    }

    if (e.key === "t" || e.key === "o") {
      if (here === -1) return;
      e.preventDefault();
      const row = sorted[here];
      engine.handOff(e.key === "t" ? "Terminal" : "Editor", row.path).catch(onError);
      return;
    }

    if (e.key === "w") {
      if (here === -1) return;
      e.preventDefault();
      const url = webUrl(sorted[here]);
      if (url) engine.openWeb(url).catch(onError);
    }
  }

  function extendedTo(to: number): Set<RepoId> {
    const next = new Set(selected);
    const from = anchor === null ? -1 : sorted.findIndex((r) => r.id === anchor);
    if (from !== -1) {
      const [lo, hi] = from < to ? [from, to] : [to, from];
      for (let i = lo; i <= hi; i++) next.add(sorted[i].id);
    }
    return next;
  }

  /** Open or close a parent. Closing it drops its worktrees from the
   * selection, since a plan acts only on rows that can be seen. */
  function collapse(line: Line) {
    if (!line.family || !onCollapse) return;
    const closing = !line.family.collapsed;
    onCollapse(line.row.id, closing);
    if (!closing) return;
    const next = new Set(selected);
    for (const id of worktreesOf(rows, line.row.id)) next.delete(id);
    if (next.size !== selected.size) onSelected(next);
  }

  function toggle(id: RepoId) {
    const next = new Set(selected);
    next.has(id) ? next.delete(id) : next.add(id);
    setAnchor(id);
    setCursor(id);
    onSelected(next);
  }

  function click(event: React.MouseEvent, row: RepoRow, index: number) {
    if (event.shiftKey && anchor !== null) {
      setCursor(row.id);
      onSelected(extendedTo(index));
      return;
    }
    const next = new Set(selected);
    if (event.metaKey || event.ctrlKey) {
      next.has(row.id) ? next.delete(row.id) : next.add(row.id);
    } else {
      next.clear();
      next.add(row.id);
    }
    setAnchor(row.id);
    setCursor(row.id);
    onSelected(next);
  }

  const allSelected = sorted.length > 0 && sorted.every((r) => selected.has(r.id));

  return (
    <div
      className="grid"
      ref={container}
      tabIndex={0}
      role="grid"
      aria-label="Repositories"
      onKeyDown={onKeyDown}
      onFocus={() => {
        if (fromPointer.current) return;
        if (cursor === null && sorted.length > 0) setCursor(sorted[0].id);
      }}
      onMouseDown={() => {
        fromPointer.current = true;
        container.current?.focus({ preventScroll: true });
        fromPointer.current = false;
      }}
      onClick={() => setMenu(null)}
    >
      <table>
        <thead>
          <tr>
            <th className="col-check">
              <input
                type="checkbox"
                checked={allSelected}
                aria-label="Select all"
                onChange={() =>
                  onSelected(allSelected ? new Set() : new Set(sorted.map((r) => r.id)))
                }
              />
            </th>
            {COLUMNS.map((c) => (
              <th key={c.key} className={c.className}>
                <button onClick={() => toggleSort(c.key)}>
                  {c.label}
                  {sort.key === c.key && <span className="caret">{sort.dir === "asc" ? "▲" : "▼"}</span>}
                </button>
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {lines.map((line) => {
            const { row, dimmed, family } = line;
            const problem = outcomeDetail(row);
            const index = sorted.indexOf(row);
            return (
              <tr
                key={row.id}
                ref={row.id === cursor ? cursorRow : undefined}
                aria-selected={selected.has(row.id)}
                className={`${selected.has(row.id) ? "is-selected" : ""} ${problem ? "is-untrusted" : ""} ${row.stale ? "is-stale" : ""} ${row.id === cursor ? "is-cursor" : ""}${line.depth === 1 ? " is-worktree" : ""}${dimmed ? " is-dimmed" : ""}`}
                onClick={(e) => {
                  if (!dimmed) click(e, row, index);
                }}
                onContextMenu={(e) => {
                  e.preventDefault();
                  setMenu({ row, x: e.clientX, y: e.clientY });
                }}
              >
                <td className="col-check">
                  <input
                    type="checkbox"
                    checked={selected.has(row.id)}
                    aria-label={`Select ${name(row)}`}
                    readOnly
                    disabled={dimmed}
                    onClick={(e) => {
                      e.stopPropagation();
                      if (!dimmed) toggle(row.id);
                    }}
                  />
                </td>
                <td className="col-name">
                  {family && (
                    <button
                      className="family-toggle"
                      aria-label={`${family.collapsed ? "Expand" : "Collapse"} ${name(row)}`}
                      aria-expanded={!family.collapsed}
                      onClick={(e) => {
                        e.stopPropagation();
                        collapse(line);
                      }}
                    >
                      {family.collapsed ? "▸" : "▾"}
                    </button>
                  )}
                  {line.worktreeOf && (
                    <span
                      className="worktree-mark"
                      title={`Worktree of ${line.worktreeOf.main}${line.worktreeOf.listed ? "" : ", which is not in the list"}`}
                    >
                      ⎇
                    </span>
                  )}
                  <span className="row-name">{name(row)}</span>
                  {family?.collapsed && (
                    <span className="family-count">
                      {family.count} {family.count === 1 ? "worktree" : "worktrees"}
                    </span>
                  )}
                  {row.stale && (
                    <span className="stale-mark" title="Not yet re-read this session">
                      refreshing
                    </span>
                  )}
                </td>
                <td className="col-path" title={row.path}>
                  {relativePath(row, roots)}
                </td>
                <td className="col-branch">{branch(row)}</td>
                <td className="col-badge">
                  <span
                    className={`badge badge--${row.badge_label}`}
                    title={problem}
                  >
                    {row.badge_label}
                  </span>
                  {family?.hiddenBadge && (
                    <span
                      className={`badge badge--hidden badge--${family.hiddenBadge.label}`}
                      title="In a hidden worktree"
                    >
                      {family.hiddenBadge.label}
                    </span>
                  )}
                </td>
                <td className="col-status">{row.status}</td>
                <FetchCellView id={row.id} cell={row.fetch_cell} onError={onError} />
              </tr>
            );
          })}
        </tbody>
      </table>
      {menu && <RowMenu {...menu} onClose={() => setMenu(null)} onError={onError} />}
    </div>
  );
});

function RowMenu({
  row,
  x,
  y,
  onClose,
  onError,
}: {
  row: RepoRow;
  x: number;
  y: number;
  onClose: () => void;
  onError: (e: unknown) => void;
}) {
  const run = (p: Promise<unknown>) => {
    p.catch(onError).finally(onClose);
  };

  const root = useRef<HTMLUListElement>(null);
  useDismiss(root, onClose);

  const web = webUrl(row);

  return (
    <ul ref={root} className="menu" style={{ left: x, top: y }} onClick={(e) => e.stopPropagation()}>
      <li>
        <button onClick={() => run(engine.handOff("Finder", row.path))}>Reveal in Finder</button>
      </li>
      <li>
        <button onClick={() => run(engine.handOff("Terminal", row.path))}>
          Open in Terminal
          <span className="menu__hint">t</span>
        </button>
      </li>
      <li>
        <button onClick={() => run(engine.handOff("Editor", row.path))}>
          Open in editor
          <span className="menu__hint">o</span>
        </button>
      </li>
      {web && (
        <li>
          <button onClick={() => run(engine.openWeb(web))}>
            Open on the web
            <span className="menu__hint">w</span>
          </button>
        </li>
      )}
      <li>
        <button onClick={() => run(navigator.clipboard.writeText(row.path))}>Copy path</button>
      </li>
      <li>
        <button onClick={() => run(engine.refreshRepo(row.id))}>Refresh</button>
      </li>
    </ul>
  );
}

function never(): boolean {
  return false;
}

function clamp(i: number, len: number): number {
  return Math.max(0, Math.min(len - 1, i));
}
