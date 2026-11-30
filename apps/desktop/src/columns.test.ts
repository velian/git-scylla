/** Tests the grid's derived cells, from rows shaped as the engine sends them. */
import { describe, expect, it } from "vitest";
import { branch } from "./columns";
import type { RepoId, RepoRow } from "./bindings";

function row(over: Partial<RepoRow>): RepoRow {
  return {
    badge: "Clean",
    badge_label: "clean",
    badge_rank: 7,
    stale: false,
    status: "",
    fetch_cell: { status: { type: "NoRemote" }, problem: false, detail: null },
    id: "/work/api" as RepoId,
    path: "/work/api",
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

describe("branch", () => {
  it("names what HEAD names", () => {
    expect(branch(row({}))).toBe("main");
    expect(branch(row({ head: { type: "Unborn", value: "main" } }))).toBe("main (unborn)");
    expect(branch(row({ head: { type: "Detached", value: "deadbeefcafe" } }))).toBe("(deadbee)");
  });

  it("does not read a failed probe as a detached HEAD", () => {
    const failed = row({ head: null, badge: "Unknown", outcome: { type: "Timeout" } });
    expect(branch(failed)).toBe("?");
  });
});
