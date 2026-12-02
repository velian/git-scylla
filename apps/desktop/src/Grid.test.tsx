/**
 * @vitest-environment jsdom
 */

/** Tests the grid's click, keyboard, and context-menu handling, through rendered DOM and real event sequences. */
import { useRef, useState } from "react";
import { cleanup, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { engine } from "./engine/client";
import { Grid, type GridHandle, type Sort } from "./Grid";
import type { RepoId, RepoRow } from "./bindings";

// The real client reaches for Tauri internals that do not exist under jsdom.
vi.mock("./engine/client", () => ({
  engine: {
    handOff: vi.fn().mockResolvedValue(undefined),
    openWeb: vi.fn().mockResolvedValue(undefined),
    refreshRepo: vi.fn().mockResolvedValue(undefined),
    fetchNow: vi.fn().mockResolvedValue(undefined),
  },
}));

function repo(name: string): RepoRow {
  return {
    badge: "Clean",
    badge_label: "clean",
    badge_rank: 7,
    stale: false,
    status: "",
    fetch_cell: { status: { type: "NoRemote" }, problem: false, detail: null },
    id: `/work/${name}` as RepoId,
    path: `/work/${name}`,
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
  };
}

const ROWS = ["alpha", "bravo", "charlie", "delta"].map(repo);

/** The same row, with remotes as `probe` would have derived them. */
function hosted(name: string, remotes: RepoRow["remotes"]): RepoRow {
  return { ...repo(name), remotes };
}

function Harness({ rows = ROWS }: { rows?: RepoRow[] }) {
  const [selected, setSelected] = useState<Set<RepoId>>(new Set());
  const [sort, setSort] = useState<Sort>({ key: "name", dir: "asc" });
  return (
    <div>
      <button>outside</button>
      <Grid
        rows={rows}
        roots={["/work"]}
        selected={selected}
        onSelected={setSelected}
        onError={() => {}}
        sort={sort}
        onSort={setSort}
      />
    </div>
  );
}

function FilterAndGrid({ rows = ROWS }: { rows?: RepoRow[] }) {
  const [selected, setSelected] = useState<Set<RepoId>>(new Set());
  const [sort, setSort] = useState<Sort>({ key: "name", dir: "asc" });
  const gridRef = useRef<GridHandle>(null);
  return (
    <div>
      <input
        aria-label="filter"
        onKeyDown={(e) => {
          if (e.key === "ArrowDown" || e.key === "Enter") {
            e.preventDefault();
            gridRef.current?.focusFirst();
          }
        }}
      />
      <Grid
        ref={gridRef}
        rows={rows}
        roots={["/work"]}
        selected={selected}
        onSelected={setSelected}
        onError={() => {}}
        sort={sort}
        onSort={setSort}
      />
    </div>
  );
}

let scrolled: string[];

beforeEach(() => {
  scrolled = [];
  Element.prototype.scrollIntoView = vi.fn(function (this: Element) {
    const row = this.closest("tr");
    const cell = row?.querySelector(".col-name");
    scrolled.push(cell?.textContent ?? "?");
  });
});

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

const rowFor = (name: string) =>
  screen.getAllByRole("row").find((r) => r.querySelector(".col-name")?.textContent === name)!;
const selectedNames = () =>
  screen
    .getAllByRole("row")
    .filter((r) => r.getAttribute("aria-selected") === "true")
    .map((r) => r.querySelector(".col-name")?.textContent);

describe("selecting rows", () => {
  it("adds to the selection when a row's checkbox is ticked", async () => {
    const user = userEvent.setup();
    render(<Harness />);

    await user.click(within(rowFor("alpha")).getByRole("checkbox"));
    expect(selectedNames()).toEqual(["alpha"]);

    await user.click(within(rowFor("charlie")).getByRole("checkbox"));
    expect(selectedNames()).toEqual(["alpha", "charlie"]);

    await user.click(within(rowFor("alpha")).getByRole("checkbox"));
    expect(selectedNames()).toEqual(["charlie"]);
  });

  it("replaces the selection when the row itself is clicked", async () => {
    const user = userEvent.setup();
    render(<Harness />);

    await user.click(rowFor("alpha"));
    expect(selectedNames()).toEqual(["alpha"]);

    await user.click(rowFor("charlie"));
    expect(selectedNames()).toEqual(["charlie"]);
  });
});

describe("the keyboard cursor", () => {
  it("does not travel through the first row on the first click", async () => {
    const user = userEvent.setup();
    render(<Harness />);

    await user.click(rowFor("charlie"));

    expect(scrolled).toEqual(["charlie"]);
    expect(scrolled).not.toContain("alpha");
  });

  it("does not let the browser scroll the grid to the top on a click", async () => {

    const user = userEvent.setup();
    const focus = vi.spyOn(HTMLElement.prototype, "focus");
    render(<Harness />);

    await user.click(rowFor("charlie"));

    const grid = screen.getByRole("grid");
    const calls = focus.mock.calls.filter((_, i) => focus.mock.instances[i] === grid);
    expect(calls.length).toBeGreaterThan(0);
    for (const [options] of calls) expect(options).toEqual({ preventScroll: true });
  });

  it("still starts at the first row when the grid is reached by Tab", async () => {
    const user = userEvent.setup();
    render(<Harness />);

    await user.tab();
    await user.tab();

    expect(rowFor("alpha").className).toContain("is-cursor");
  });
});

describe("handing off from the filter box", () => {
  it("focuses the first row on ArrowDown", async () => {
    const user = userEvent.setup();
    render(<FilterAndGrid />);

    await user.click(screen.getByLabelText("filter"));
    await user.keyboard("{ArrowDown}");

    expect(rowFor("alpha").className).toContain("is-cursor");
    expect(document.activeElement?.getAttribute("role")).toEqual("grid");
  });

  it("leaves the filter box on screen when handing off", async () => {
    const user = userEvent.setup();
    const focus = vi.spyOn(HTMLElement.prototype, "focus");
    render(<FilterAndGrid />);

    await user.click(screen.getByLabelText("filter"));
    await user.keyboard("{ArrowDown}");

    const grid = screen.getByRole("grid");
    const calls = focus.mock.calls.filter((_, i) => focus.mock.instances[i] === grid);
    expect(calls.length).toBeGreaterThan(0);
    for (const [options] of calls) expect(options).toEqual({ preventScroll: true });
    expect(scrolled).toEqual(["alpha"]);
  });

  it("focuses the first row on Enter", async () => {
    const user = userEvent.setup();
    render(<FilterAndGrid />);

    await user.click(screen.getByLabelText("filter"));
    await user.keyboard("{Enter}");

    expect(rowFor("alpha").className).toContain("is-cursor");
    expect(document.activeElement?.getAttribute("role")).toEqual("grid");
  });

  it("does nothing when there are no rows to land on", async () => {
    const user = userEvent.setup();
    render(<FilterAndGrid rows={[]} />);

    await user.click(screen.getByLabelText("filter"));
    await user.keyboard("{ArrowDown}");

    expect(document.activeElement?.getAttribute("aria-label")).toEqual("filter");
  });
});

describe("the row context menu", () => {
  const openMenu = async (user: ReturnType<typeof userEvent.setup>, name: string) => {
    await user.pointer({ target: rowFor(name), keys: "[MouseRight]" });
    expect(screen.getByRole("button", { name: "Reveal in Finder" })).toBeDefined();
  };

  it("closes on a click outside the grid", async () => {
    const user = userEvent.setup();
    render(<Harness />);
    await openMenu(user, "bravo");

    await user.click(screen.getByRole("button", { name: "outside" }));

    expect(screen.queryByRole("button", { name: "Reveal in Finder" })).toBeNull();
  });

  it("closes on Escape", async () => {
    const user = userEvent.setup();
    render(<Harness />);
    await openMenu(user, "bravo");

    await user.keyboard("{Escape}");

    expect(screen.queryByRole("button", { name: "Reveal in Finder" })).toBeNull();
  });

  it("stays open for a click on itself", async () => {
    const user = userEvent.setup();
    render(<Harness />);
    await openMenu(user, "bravo");

    await user.click(screen.getByRole("list"));

    expect(screen.getByRole("button", { name: "Reveal in Finder" })).toBeDefined();
  });
});

describe("opening a repository on the web", () => {
  const ORIGIN = { name: "origin", host: "github.com", web: "https://github.com/o/alpha" };
  const FORK = { name: "fork", host: "github.com", web: "https://github.com/me/alpha" };
  const LOCAL = { name: "origin", host: null, web: null };

  beforeEach(() => {
    vi.mocked(engine.openWeb).mockClear();
  });

  it("opens the page of the row under the cursor on w", async () => {
    const user = userEvent.setup();
    render(<Harness rows={[hosted("alpha", [ORIGIN])]} />);

    await user.click(rowFor("alpha"));
    await user.keyboard("w");

    expect(engine.openWeb).toHaveBeenCalledWith("https://github.com/o/alpha");
  });

  it("prefers origin over the other remotes", async () => {
    const user = userEvent.setup();
    render(<Harness rows={[hosted("alpha", [FORK, ORIGIN])]} />);

    await user.click(rowFor("alpha"));
    await user.keyboard("w");

    expect(engine.openWeb).toHaveBeenCalledWith("https://github.com/o/alpha");
  });

  it("does nothing for a repository whose remotes are local paths", async () => {
    const user = userEvent.setup();
    render(<Harness rows={[hosted("alpha", [LOCAL])]} />);

    await user.click(rowFor("alpha"));
    await user.keyboard("w");

    expect(engine.openWeb).not.toHaveBeenCalled();
  });

  it("offers the menu item only where there is a page to open", async () => {
    const user = userEvent.setup();
    render(<Harness rows={[hosted("alpha", [ORIGIN]), hosted("bravo", [LOCAL])]} />);

    await user.pointer({ target: rowFor("bravo"), keys: "[MouseRight]" });
    expect(screen.queryByRole("button", { name: /Open on the web/ })).toBeNull();

    await user.pointer({ target: rowFor("alpha"), keys: "[MouseRight]" });
    await user.click(screen.getByRole("button", { name: /Open on the web/ }));

    expect(engine.openWeb).toHaveBeenCalledWith("https://github.com/o/alpha");
  });
});

describe("worktrees", () => {
  function wt(name: string, main: string, over: Partial<RepoRow> = {}): RepoRow {
    return { ...repo(name), kind: { type: "Worktree", value: { main: `/work/${main}` as RepoId } }, ...over };
  }

  const FAMILY = [repo("app"), wt("app-a", "app"), wt("app-b", "app", { badge_label: "conflict", badge_rank: 0 }), repo("lib")];

  function Family({ rows = FAMILY, matching = null }: { rows?: RepoRow[]; matching?: Set<RepoId> | null }) {
    const [selected, setSelected] = useState<Set<RepoId>>(new Set());
    const [sort, setSort] = useState<Sort>({ key: "name", dir: "asc" });
    const [collapsed, setCollapsed] = useState<Set<RepoId>>(new Set());
    return (
      <Grid
        rows={rows}
        matching={matching}
        roots={["/work"]}
        selected={selected}
        onSelected={setSelected}
        onError={() => {}}
        sort={sort}
        onSort={setSort}
        isCollapsed={(id) => collapsed.has(id)}
        onCollapse={(id, shut) =>
          setCollapsed((prev) => {
            const next = new Set(prev);
            shut ? next.add(id) : next.delete(id);
            return next;
          })
        }
      />
    );
  }

  const named = (name: string) =>
    screen.getAllByRole("row").find((r) => r.querySelector(".row-name")?.textContent === name)!;
  const picked = () =>
    screen
      .getAllByRole("row")
      .filter((r) => r.getAttribute("aria-selected") === "true")
      .map((r) => r.querySelector(".row-name")?.textContent);
  const names = () =>
    screen
      .getAllByRole("row")
      .map((r) => r.querySelector(".row-name")?.textContent)
      .filter(Boolean);

  it("lists worktrees under their parent, and a collapsed parent counts them", async () => {
    const user = userEvent.setup();
    render(<Family />);
    expect(names()).toEqual(["app", "app-a", "app-b", "lib"]);
    expect(named("app-a").className).toContain("is-worktree");

    await user.click(screen.getByRole("button", { name: "Collapse app" }));
    expect(names()).toEqual(["app", "lib"]);
    expect(within(named("app")).getByText("2 worktrees")).toBeDefined();
    expect(within(named("app")).getByTitle("In a hidden worktree").textContent).toBe("conflict");

    await user.click(screen.getByRole("button", { name: "Expand app" }));
    expect(names()).toEqual(["app", "app-a", "app-b", "lib"]);
  });

  it("selects only what is visible when everything is selected", async () => {
    const user = userEvent.setup();
    render(<Family />);
    await user.click(screen.getByRole("button", { name: "Collapse app" }));
    await user.click(screen.getByRole("checkbox", { name: "Select all" }));
    expect(picked()).toEqual(["app", "lib"]);
  });

  it("drops a parent's worktrees from the selection when it is collapsed", async () => {
    const user = userEvent.setup();
    render(<Family />);
    await user.click(screen.getByRole("checkbox", { name: "Select all" }));
    await user.click(screen.getByRole("button", { name: "Collapse app" }));
    await user.click(screen.getByRole("button", { name: "Expand app" }));
    expect(picked()).toEqual(["app", "lib"]);
  });

  it("dims the parent a matching worktree brings in, and never selects it", async () => {
    const user = userEvent.setup();
    render(<Family matching={new Set(["/work/app-a" as RepoId])} />);
    expect(names()).toEqual(["app", "app-a"]);
    expect(named("app").className).toContain("is-dimmed");
    expect((within(named("app")).getByRole("checkbox") as HTMLInputElement).disabled).toBe(true);

    await user.click(named("app"));
    expect(picked()).toEqual([]);
    await user.click(screen.getByRole("checkbox", { name: "Select all" }));
    expect(picked()).toEqual(["app-a"]);
  });

  it("marks a worktree with its main repository, listed or not", () => {
    render(<Family rows={[...FAMILY, wt("stray", "gone")]} />);
    expect(within(named("app-a")).getByTitle("Worktree of /work/app")).toBeDefined();
    expect(
      within(named("stray")).getByTitle("Worktree of /work/gone, which is not in the list"),
    ).toBeDefined();
  });

  it("moves the keyboard cursor through visible, selectable rows only", async () => {
    const user = userEvent.setup();
    render(<Family rows={[...FAMILY, repo("zed")]} matching={new Set(["/work/app-a", "/work/lib", "/work/zed"] as RepoId[])} />);
    await user.click(named("app-a"));
    await user.keyboard("{ArrowUp}");
    expect(picked()).toEqual(["app-a"]);

    await user.keyboard("{ArrowDown}");
    expect(picked()).toEqual(["lib"]);
    await user.keyboard("{ArrowDown}");
    expect(picked()).toEqual(["zed"]);
  });
});
