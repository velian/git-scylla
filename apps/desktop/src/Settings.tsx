/** The custom-command editor, plus editor, terminal and worktree configuration. */
import { useEffect, useState } from "react";
import { engine } from "./engine/client";
import type { CustomCommand, WorktreesStart } from "./bindings";

const DEFAULT_FETCH_INTERVAL_MINUTES = 15;

export function Settings({
  custom,
  editor,
  terminal,
  fetchIntervalSecs,
  worktreesStart,
  onSave,
  onRemove,
  onSetEditor,
  onSetTerminal,
  onSetFetchInterval,
  onSetWorktreesStart,
  onClose,
}: {
  custom: CustomCommand[];
  editor: string | null;
  terminal: string | null;
  fetchIntervalSecs: number | null;
  worktreesStart: WorktreesStart;
  onSave: (command: CustomCommand) => void;
  onRemove: (name: string) => void;
  onSetEditor: (editor: string | null) => void;
  onSetTerminal: (terminal: string | null) => void;
  onSetFetchInterval: (secs: number | null) => void;
  onSetWorktreesStart: (start: WorktreesStart) => void;
  onClose: () => void;
}) {
  const [draft, setDraft] = useState<CustomCommand | null>(null);

  const [resolved, setResolved] = useState<string | null>(null);
  useEffect(() => {
    engine.resolvedTerminal().then(setResolved).catch(() => setResolved(null));
  }, [terminal]);

  return (
    <div
      className="settings"
      role="dialog"
      aria-label="Settings"
      onKeyDown={(e) => {
        if (e.key === "Escape") {
          e.stopPropagation();
          onClose();
        }
      }}
    >
      <header className="settings__head">
        <h2>Settings</h2>
        <button onClick={onClose}>Done</button>
      </header>

      <section>
        <h3>Editor</h3>
        <p className="muted">
          The application a repository opens in, by name as <code>open -a</code>{" "}
          understands it — “Visual Studio Code”, “Zed”. Left empty, <code>$EDITOR</code> is
          used, which for most people is a terminal program and will not work.
        </p>
        <input
          value={editor ?? ""}
          placeholder="Visual Studio Code"
          spellCheck={false}
          onChange={(e) => onSetEditor(e.target.value.trim() === "" ? null : e.target.value)}
        />
      </section>

      <section>
        <h3>Terminal</h3>
        <p className="muted">
          Where “Open in Terminal” opens, by name as <code>open -a</code>{" "}
          understands it. Left empty it is worked out: the terminal this was
          launched from, then whichever known one is installed, then Terminal.
        </p>
        <input
          value={terminal ?? ""}
          placeholder="worked out automatically"
          spellCheck={false}
          onChange={(e) =>
            onSetTerminal(e.target.value.trim() === "" ? null : e.target.value)
          }
        />
        {terminal === null && resolved && (
          <small className="muted">
            currently <code>{resolved}</code>
          </small>
        )}
      </section>

      <section>
        <h3>Fetch frequency</h3>
        <p className="muted">
          How often each repository is fetched in the background, in minutes.
          Applies right away, no restart needed.
        </p>
        <input
          type="number"
          min={1}
          step={1}
          value={fetchIntervalSecs === null ? "" : Math.round(fetchIntervalSecs / 60)}
          placeholder={String(DEFAULT_FETCH_INTERVAL_MINUTES)}
          onChange={(e) => {
            const minutes = e.target.value.trim() === "" ? null : Number(e.target.value);
            onSetFetchInterval(
              minutes === null || !Number.isFinite(minutes) || minutes < 1
                ? null
                : Math.round(minutes * 60),
            );
          }}
        />
      </section>

      <section>
        <h3>Worktrees</h3>
        <p className="muted">
          A repository's linked worktrees are listed under it. Whether each
          one starts with them shown or hidden; changing this forgets the
          ones you have opened or closed yourself.
        </p>
        <label>
          Worktrees start{" "}
          <select
            aria-label="Worktrees start"
            value={worktreesStart}
            onChange={(e) => onSetWorktreesStart(e.target.value as WorktreesStart)}
          >
            <option value="Expanded">expanded</option>
            <option value="Collapsed">collapsed</option>
          </select>
        </label>
      </section>

      <section>
        <h3>Custom commands</h3>
        <p className="muted">
          An argv, never a shell string: there is no shell, no interpolation and
          nothing to escape. The engine has no opinion about what these do — no
          preconditions beyond the universal ones, and no undo.
        </p>

        <ul className="settings__customs">
          {custom.map((c) => (
            <li key={c.name}>
              <span className="settings__name">{c.name}</span>
              <code>git {c.args.join(" ")}</code>
              <span className="settings__flags">
                {c.network ? "network" : "local"}
                {c.mutating ? ", mutating" : ""}
                {c.acknowledged ? "" : ", not yet acknowledged"}
              </span>
              <button onClick={() => setDraft({ ...c })}>Edit</button>
              <button onClick={() => onRemove(c.name)} aria-label={`Remove ${c.name}`}>
                ×
              </button>
            </li>
          ))}
          {custom.length === 0 && <li className="muted">None yet.</li>}
        </ul>

        {draft === null ? (
          <button
            onClick={() =>
              setDraft({ name: "", args: [], network: true, mutating: true, acknowledged: false })
            }
          >
            Add a command…
          </button>
        ) : (
          <Editor
            draft={draft}
            onChange={setDraft}
            onCancel={() => setDraft(null)}
            onSave={() => {
              onSave(draft);
              setDraft(null);
            }}
          />
        )}
      </section>
    </div>
  );
}

function Editor({
  draft,
  onChange,
  onSave,
  onCancel,
}: {
  draft: CustomCommand;
  onChange: (next: CustomCommand) => void;
  onSave: () => void;
  onCancel: () => void;
}) {
  const [args, setArgs] = useState(draft.args.join(" "));
  const argv = args.split(/\s+/).filter(Boolean);
  const ready = draft.name.trim() !== "" && argv.length > 0;

  return (
    <form
      className="settings__editor"
      onSubmit={(e) => {
        e.preventDefault();
        if (ready) {
          onChange({ ...draft, args: argv });
          onSave();
        }
      }}
    >
      <label>
        <span>Name</span>
        <input
          value={draft.name}
          placeholder="prune remotes"
          onChange={(e) => onChange({ ...draft, name: e.target.value })}
        />
      </label>
      <label>
        <span>Arguments</span>
        <input
          value={args}
          placeholder="remote prune origin"
          spellCheck={false}
          onChange={(e) => {
            setArgs(e.target.value);
            onChange({ ...draft, args: e.target.value.split(/\s+/).filter(Boolean) });
          }}
        />
        <small>
          will run <code>git {argv.join(" ")}</code>
        </small>
      </label>
      <label className="settings__check">
        <input
          type="checkbox"
          checked={draft.network}
          onChange={(e) => onChange({ ...draft, network: e.target.checked })}
        />
        <span>
          Reaches the network<small> — takes the network semaphore and its per-host cap</small>
        </span>
      </label>
      <label className="settings__check">
        <input
          type="checkbox"
          checked={draft.mutating}
          onChange={(e) => onChange({ ...draft, mutating: e.target.checked })}
        />
        <span>
          Can move HEAD<small> — records where the repository was, for the transcript</small>
        </span>
      </label>
      <div className="settings__actions">
        <button type="button" onClick={onCancel}>
          Cancel
        </button>
        <button type="submit" className="primary" disabled={!ready}>
          Save
        </button>
      </div>
    </form>
  );
}
