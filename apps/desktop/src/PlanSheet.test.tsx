/**
 * @vitest-environment jsdom
 */

/** Tests the confirmation sheet through rendered DOM, from a `PlanSheet` shaped as the engine sends it. */
import { cleanup, render, screen } from "@testing-library/react";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { PlanSheet } from "./PlanSheet";
import type { PlanSheet as Sheet, RepoId } from "./bindings";

beforeAll(() => {
  // jsdom has the element but not its modal behaviour.
  HTMLDialogElement.prototype.showModal ??= function (this: HTMLDialogElement) {
    this.open = true;
  };
});

afterEach(cleanup);

const ROOTS = ["/work"];
const A = "/work/api" as RepoId;
const B = "/work/web" as RepoId;
const WHY = "fetch only moves remote-tracking refs";

/** Undo of a fetch batch: every row refused, so the plan has no template. */
const NOTHING_TO_UNDO: Sheet = {
  plan: {
    action: null,
    eligible: [],
    skipped: [
      [A, { type: "NotUndoable", value: WHY }],
      [B, { type: "NotUndoable", value: WHY }],
    ],
    considered: 2,
    warning: null,
  },
  view: {
    headline: "Undo in 2 repos",
    selection_note: null,
    variants_note: null,
    eligible: null,
    skips: [{ count: 2, phrase: "skipped", detail: WHY, repos: [A, B] }],
    variants: [],
    confirm_label: null,
    confirm_guard: null,
    empty_note: "Nothing to do: no repository in the selection is eligible.",
    warning: null,
  },
};

describe("an undo with nothing to undo", () => {
  function show() {
    const onConfirm = vi.fn();
    const onCancel = vi.fn();
    render(<PlanSheet sheet={NOTHING_TO_UNDO} roots={ROOTS} onConfirm={onConfirm} onCancel={onCancel} />);
    return { onConfirm, onCancel };
  }

  it("says what it is and why nothing will run", () => {
    show();
    expect(screen.getByRole("heading", { level: 2, hidden: true }).textContent).toBe("Undo in 2 repos");
    expect(screen.getByText(WHY)).toBeTruthy();
    expect(screen.getByText(/Nothing to do/)).toBeTruthy();
  });

  it("mentions no reset anywhere", () => {
    show();
    expect(document.body.textContent?.toLowerCase()).not.toContain("reset");
  });

  it("offers only a way out", () => {
    show();
    const buttons = screen.getAllByRole("button", { hidden: true }).map((b) => b.textContent);
    expect(buttons).toEqual(["Cancel"]);
  });
});
