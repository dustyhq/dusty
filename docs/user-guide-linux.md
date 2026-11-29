# Dusty on Linux

This guide covers everyday editing.

## Start

```sh
dusty                 # open the current directory
dusty path/to/file    # open a file
dusty --clean         # ignore user configuration
dusty --safe-mode     # disable plugins, LSP/tasks/debuggers, and session restore
```

On first run, Dusty asks eight setup questions. On any page, press `s` or `Escape`
for **Start editing with defaults**: draft answers are discarded and the dashboard
is ready. After finishing or skipping, press `t` on the dashboard for **Tutor —
learn by editing** (also available as `:Tutor`). The tutor never opens automatically.
Use `:setup` to revisit the questions; skipping it leaves existing settings alone.

In a tall enough window the dashboard's logo has dust blowing off it, in your theme's colours. It stops while the terminal is in the background. To keep the logo still, turn off **Settings → Dashboard Animation** or set `[startup] dashboard_animation = false`.

A workspace Dusty has not seen before asks whether to trust it after the first frame. Press Enter to trust it (LSP servers, tasks and debuggers may then run project code), or Escape to keep editing without those execution paths. Dusty remembers that it asked. Use `:trust` later to approve the workspace and `:untrust` to revoke it.

ACP agents currently remain executable in safe mode and untrusted workspaces;
they run as ordinary child processes with access to the workspace.

Press `:` from the dashboard, editor, or explorer to open the command menu. Start typing to filter commands; Enter accepts and Escape closes it.

## Essential editing

Dusty uses Vim-style Normal, Insert, Visual, and command-line modes.

| Action | Key |
|---|---|
| Insert text | `i` |
| Return to Normal mode | `Escape` |
| Save | `:w` |
| Quit | `:q` |
| Save and quit | `:wq` |
| Force quit/discard | `:q!` |
| Open file | `:e path` |
| New buffer | `:new` |
| Close buffer | `:bd` |
| Force-close dirty buffer | `:bd!` |
| Undo / redo | `u` / `Ctrl-r` |
| Search forward/backward | `/` / `?` |
| Repeat search | `n` / `N` |
| Find a character on the line | `f`/`F`/`t`/`T`, then `;` / `,` to repeat |
| Change inside quotes, brackets, a word | `ci"`, `ci(`, `ciw` (also `a…` for around, `ip`/`ap` paragraph) |
| Change inside an HTML, XML or JSX tag | `cit`, `dat`, `yit`, `vat` (a count reaches outer tags) |
| Delete / change / yank to the end of the line | `D` / `C` / `Y` (`Y` is `y$`, as in Neovim) |
| Insert where Insert mode last stopped | `gi` |
| Reselect the last Visual selection | `gv` (in Visual mode it swaps with the current one) |
| Toggle comment | `gcc` line, `gc` + motion, `gc` in Visual |
| Add / delete / replace surrounding pair | `gsa` + motion + char, `gsd` + char, `gsr` + old + new |
| Command palette | `F1` or `Space :` |
| File picker | `Space Space` |
| Workspace grep | `Space /` or `Space s g` |

With `[editor] wrap = true`, `j`/`k` and `Down`/`Up` move one screen row in Normal
and Visual modes. Add a count, as in `2j`, to move by file lines instead. `gj`/`gk`
(also `g Down`/`g Up`) count screen rows even with a count. After an operator, `dj`
and `dk` still act on whole file lines; `dgj` and `dgk` delete up to, but not
including, the end of the motion's range. To keep plain Vim movement in a custom
`input.motion` binding for `j` or `k`, leave out `screen_when_uncounted`.

Yank and paste share the system clipboard, as in LazyVim (`clipboard = "unnamedplus"` under
`[editor.registers]`; set `"off"` to keep them internal). Dusty uses `wl-copy`/`wl-paste`,
`xclip` or `xsel`; without them, yanks reach the terminal clipboard through OSC 52.

`Ctrl-h/j/k/l` moves between editor panes and the explorer. `H`/`L` and `[b`/`]b` switch buffers. The cursor remains visible through wrapping, folds, Unicode text, splits, resize, and explorer/terminal layout changes. During repaint, Dusty hides the hardware cursor and publishes its final position within a synchronized terminal update; unchanged frames send no cursor commands. This keeps internal painting movements from appearing as cursor jumps or trails.

## Syntax editing

Tree-sitter works offline, independently of language servers. In Normal mode,
`Ctrl-Space` selects the syntax node under the cursor; press it again to grow to
its parent. In character Visual mode, `Backspace` retraces those selections, down
to the original cursor. Moving or editing starts a fresh selection history.
`Ctrl-Space` still requests completion in Insert mode.

Use these objects after an operator (`d`, `c`, `y`) or in character Visual mode:

| Object | Around | Inside |
|---|---|---|
| Function or method | `af` | `if` |
| Class, struct or similar definition | `ac` | `ic` |
| Argument or parameter | `aa` | `ia` |
| Comment | `a/` | `i/` |
| Tag pair (HTML, XML, JSX) | `at` | `it` |

Inside a function/class selects its body; inside a comment omits its delimiters;
inside a tag is the text between its opening and closing tags. Tags come from the
parse in HTML, XML, Vue, JSX and TSX buffers (so an implied `</li>` counts); in any
other buffer they match the nearest enclosing `<name …>…</name>` pair in the text.
`]f` / `[f` move to the next/previous function start, and `]c` / `[c` to class
starts. Counts, Visual selection and operators also work with these motions.
`Space c >` / `Space c <` swap the argument under the cursor with its next/previous
sibling, keeping separators and following the moved argument. These code-prefix
keys are unassigned in LazyVim; `/` distinguishes comments from class objects.

Edits use ordinary `u`, `Ctrl-r` and `.`. Selection and navigation behave like
other motions: they do not add text-undo entries or replace the last dot change.
All actions also have command-palette entries (search “syntax”, “function”,
“class”, “argument” or “comment”). `:Tutor` includes hands-on syntax lessons.
Objects depend on the bundled grammar's node kinds; unsupported objects or a
pending parse report an unavailable action rather than editing guessed ranges.

## Explorer

Open the explorer with `e` on the dashboard, `Space e` in Normal mode, or `:explore`.

| Action | Key |
|---|---|
| Move | `j` / `k` |
| First / last row | `gg` / `G` |
| Parent / open child | `h` / `l` |
| Open / split-open | `Enter` / `s` |
| Add file | `a`, enter `name.ext` |
| Add directory | `a`, enter `name/` |
| Rename (prefilled path prompt) | `e` or `r` |
| Delete | `d`, review the target, choose **Yes** or **No** |
| Copy / move selection | `c` / `m` |
| Paste into selected directory | `p` |
| Yank absolute path | `y` |
| Refresh | `R` |
| Toggle hidden / ignored | `.` / `I` |
| Show changed line counts | `+` or `Ctrl-g` |
| Open command menu | `:` |
| Show explorer key help | `?` |
| Close explorer | `Escape` |

The tree shifts sideways as you select deeply nested entries. Long names keep their beginning and end. If the tree is shifted or the selected name is shortened, the bottom border shows its path relative to the project root.

Press `+` or `Ctrl-g` to switch between Git status letters and added/removed line counts in the explorer. Folder counts include changes inside folded folders. Use `ui.explorer.git_line_counts` to make counts the default.

By default, the explorer colors changed names by change type and shows staged letters in green. A file with both staged and unstaged edits shows two letters, index first. Set `ui.explorer.git_colors` to `single` for one color, or `off` to leave names unchanged and dim the status marks.

Rename opens the shared **Rename path** prompt, prefilled relative to its displayed workspace root. Edit the path and press Enter; Escape cancels before application. A collision keeps the entered name available for correction. Source inspection is asynchronous; wait for it to finish before submitting. New names are literal (not shell or command-line text), limited to 4096 UTF-8 bytes without controls or `..` traversal. Existing names with control characters or invalid UTF-8 show replacement characters. Open dirty buffers and their split views retain their text after rename. `:explorer.rename target=...` remains the direct selected-path command with parent-relative target semantics.

Explorer deletion opens the shared protected **Delete this path?** dialog with **No** selected. Left/Right, Tab, Y/N choose an answer; Enter submits it; Escape cancels without answering. Dusty disables positive confirmation until the complete escaped target is visible, so resize a too-small terminal before choosing **Yes**. Deletion requires confirmation; pressing `d` alone never deletes the path.

Explorer mutations are asynchronous, confined to canonical workspace roots, reject overwrite and symlink mutation, and reconcile open buffers. Deleting an open file keeps its text as a dirty recoverable scratch buffer. Recursive copy and deletion of non-empty directories are intentionally refused; empty directories are supported.

## Finders and search

Dusty exposes the daily Telescope/Snacks-style workflows through its bounded picker. `Space /` and `Space s g` open the Grep panel directly—there is no intermediate command prompt—and typing restarts the cancellable live search. File and grep results use a compact result list, live result count, and adaptive file preview: readable panes sit side by side when their measured content fits, otherwise Dusty stacks the preview below the results. Grep rows put the matching code first, with a shortened path and coloured line number on the right. Long directory names give way to their initials and then an ellipsis, keeping the filename readable. Previews centre and highlight the selected match line, including in a stacked preview. File previews read up to 256 KiB by default through scoped asynchronous VFS reads (`[ui.picker].maximum_preview_bytes`), so files larger than 120 KiB are not rejected:

- `Space Space` or `Space f f`: files in the active workspace roots;
- `Space /` or `Space s g`: workspace text search;
- `Space f b`: open buffers;
- `F1` or `Space :`: commands;
- `Space f r`: recent files;
- `Space s d`: diagnostics;
- `Space s s` / `Space s S`: document/workspace symbols;
- `Space s j` / `Space s m`: jumps/marks.

Pickers open in **Insert** mode: every letter (including `j` and `k`) types into the query; arrow keys move through results and Enter accepts. Escape switches to **Picker Normal**, where `j`/`k` and arrows navigate, `i` returns to query editing, and Escape closes. `Ctrl-C` closes directly from either mode. The lower border shows the effective mode and configured keys. These modes do not change the underlying editor mode. Files preserves text entered before its first batch; streamed results retain the selected item while it remains present.

Controls are configurable in the `picker` (Insert) and `picker_normal` contexts. Insert-context Escape invokes `picker.mode.normal`; `picker.cancel` closes directly. Workspace-edit review uses separate toggle/apply/reject controls.

`Space s R` resumes the last grep with its query, results and selected match, even after accepting a result or opening another picker. Closing grep stops the search worker but keeps the results already received; editing the resumed query starts a fresh search. A new grep replaces the retained results. Workspace or configuration changes invalidate them, and accepting a result still checks for changed file contents. These results last for the current editor session.

`Space s r` opens checked workspace replacement.

`Space s k` opens the searchable **Keyboard Shortcuts** page. Press `/` to search
by key, description, command, or mode (for example `terminal visual`); Escape clears
the search. It includes editor modes and surface controls, including settings and
setup. Enter records a replacement binding, so use Escape or `q` to leave without
changing keys.

Press `?` in the explorer, terminal Normal/Visual mode, Tools, Settings, Setup, or
agent Normal mode for a searchable popup of that surface's effective keys. User
remaps and binding descriptions are respected. Enter or Ctrl-C closes help without
running its selected command; Escape uses the ordinary two-step picker behavior.
Text-entry modes keep `?` as text, and the editor/dashboard retain their existing
`?` action. `Space ?` also opens contextual key help wherever leader keys apply.

## Diagnostics and LSP

Diagnostic messages appear beside the affected source line by default. Navigating to a diagnostic expands every matching message for that line below it.

**Turning things off:** `Space u d` toggles messages beside code for now. To set a default, use **Settings → Messages Beside Code**, or set `inline_diagnostics = "off"` (or `"errors"`) under `[lsp]`. Underlines and gutter marks stay visible, and `Space x x` still opens Problems. `Space u c` toggles completion while typing; to set a default, use **Settings → Completion While Typing** or set `auto_completion = false` under `[lsp]`. `Ctrl-Space` still opens completion. Both toggles reset to their configured values whenever Dusty reloads its config, even on an automatic reload. `Space u h` toggles inlay hints; set `inlay_hints = false` under `[lsp]` to turn them off by default.

| Action | Next | Previous |
|---|---|---|
| Error | `]e` | `[e` |
| Warning | `]w` | `[w` |
| Error or warning | `]d` | `[d` |
| Git hunk | `]h` | `[h` |

`Space x x` (or `Space s d`) opens **Problems**: every diagnostic and failed test in the workspace, errors first. `Space x X` (or `Space s D`) shows only the current file. Type to filter, `Enter` jumps to the problem, `Esc` closes. The list updates while you edit, even when messages beside code are off. The status line and each tab show the error or warning count for that file.

For an existing named file, LSP synchronization uses every in-memory buffer revision. Saving is **not** required for diagnostics, completion, hover, semantic data, or inlay hints to update. Server startup still requires a named file inside a recognized project and a trusted workspace.

In Insert mode, `Ctrl-Space` requests completion. The menu is clipped to the focused split, follows selection, identifies item kind and server, and automatically opens available documentation beside the menu. Enter accepts; Escape cancels.

Code navigation uses `g d` for definition, `g D` for declaration, `g I` for implementation, `g y` for type definition, `g r` for references, `g O` for document symbols, and `g K` for signature help.

`K` opens hover documentation. Scroll hover/signature/Git documentation with `j`/`k`, arrow keys, `Ctrl-d`/`Ctrl-u`, or the mouse wheel; close it with `q` or Escape. Completion documentation uses `Ctrl-d`/`Ctrl-u` or the wheel while completion remains active. Scrollable popups show their visible line range in the lower border. Documentation and completion previews are revision-owned and close when their source becomes stale.

Use `Space c m` or `:lsp` for Tools, `:lsp.server.status` for status, and `:lsp.server.logs` for the live bounded log surface. Tools puts **For this project** first, using all open buffers' languages and the workspace roots' catalog markers (such as `Cargo.toml`, `package.json`, `pyproject.toml`, and `go.mod`). The remaining tools follow under **Other tools**; Tab still switches categories and `/` searches both groups. Opening or refreshing Tools updates the grouping. Rows distinguish **not installed**, **installing**, **installed**, **running**, **failed**, and **blocked: untrusted**; failures explain why in the detail pane. Press `t` to review workspace trust for a blocked tool. Safe mode is shown separately and cannot be bypassed by trusting the workspace.

The existing LSP status-line segment follows the current buffer: `rust-analyzer ✓` means its attached server is ready; startup, restart, failure and trust blocks are named explicitly. `no server: <leader>cm` points to Tools when no server is available. Scratch buffers without a detected language leave the segment empty. A `rust-analyzer` PATH entry that is only a rustup proxy is probed before launch. If its active toolchain lacks the component, Dusty shows `failed` with the probe reason instead of looping in `starting`; press `i` on that PATH row to explicitly run bounded, shell-free `rustup component add rust-analyzer` for the active workspace toolchain. Dusty never changes the user toolchain automatically. Use `p` to choose a Dusty-managed build instead.

## Notifications, tasks, and logs

Short notifications expire automatically. `:messages` opens the bounded notification history, including errors that have already expired.

Task output and LSP logs update while their surfaces are open and follow the tail until you move away from it. Use:

- `:task.run name=<task>` runs a configured task;
- `:task.list` lists named task sessions and their status;
- `:task.output name=<task>` opens that task's output, including its exit code;
- `:test.list name=<task>`
- `:lsp.server.logs`

A task used as a formatter must declare both `kind = "formatter"` and
`stdin = true`. Dusty sends the buffer text to the formatter on standard input.

Task source locations are jumpable: select a `file:line[:column]` row and press
Enter, or Escape then `gf` in picker Normal mode. Cargo arrows, TypeScript
`file(line,column)` diagnostics, Go errors, and Python traceback frames are
recognized without a problem matcher. Relative paths use the task's working
directory, including dependency tasks. Opening a location uses the existing
buffer when it is already open, preserving unsaved edits.

The status line runs along the bottom of the screen, under the terminal panel. It shows the mode, Git branch, file, diagnostics and running tasks on the left, and on the right the LSP server (or, while it works, what it is doing and how far along), workspace root, progress through the file and cursor position.

## Terminal

`Ctrl-/` and `Ctrl-\\` are aliases for the same `terminal.toggle` command in the editor, explorer, dashboard and terminal contexts. From the editor, explorer or dashboard they open the default terminal or focus the existing dock; from the terminal they return focus to the editor without hiding or stopping the process. Double Escape enters terminal Normal mode; Visual selection and yanks use the ordinary register system. `:terminal.list` opens a selectable terminal-session menu rather than a transient message.

The pane title shows the shell/program and shortened working directory. A program's
OSC 0/2 title replaces that title until it is cleared. The first focused terminal
briefly shows the configured key for leaving terminal input mode (Double Escape
by default); `[ui.terminal_panel].input_hint_ms` controls its duration, with `0`
disabling it. The dashboard adapts to the space left above a docked terminal.

For terminal key help, press Escape twice to enter Normal mode, then `?`. Close
help and press `i` to return to shell input; `?` typed in shell input still reaches
the child process.

Terminal processes are never restored as fake live sessions. Zero-exit terminals close automatically; failed terminals retain bounded output.

## Agent

Press `<leader> a a` (`Space a a` by default, `agent.toggle`) to show or hide the agent.
With `connection = "acp"`, Dusty shows the conversation and input; with
`connection = "terminal"`, the agent's own program runs in a terminal. Either
connection uses the same **Agent Placement** setting:

```toml
[agents]
placement = "docked" # "docked", "float", or "fullscreen"
float_width_percent = 80
float_height_percent = 85
```

`docked` (the default) opens a split beside the editor using `side` and
`panel_width`. `float` opens a centred window; its width and height are shares of
the screen, each from 50 to 100 percent. `fullscreen` fills the screen. Floating
and fullscreen do not rearrange editor splits.

Run `agent.float`, `agent.fullscreen`, or `agent.dock` from the command palette to
move the current session without restarting it or changing the saved setting.
In a floating or fullscreen agent, Escape in Normal mode hides the window;
`Ctrl-h/j/k/l` hands the keyboard to the window in that direction when there is
one. For a terminal agent, press Escape twice to enter terminal Normal mode.

## Git

`Space g g` (or `:workspace.git.open`) opens the native Dusty Git workspace in a
centered floating window by default, leaving the editor visible behind it.
Setup and Settings → Dusty Git offer floating or fullscreen. In `config.toml`,
`ui.git.placement` is `"float"` or `"fullscreen"`; `ui.git.width_percent` and
`ui.git.height_percent` control the floating size (both default to 85).
The same screen is available separately with `dusty-git PATH` (`--clean` uses
bundled theme settings). `q` returns to the editor or exits the standalone tool.

Use `2` for Changes, `3` for Branches, `4` for History, `5` for Stashes, and
`0` for the reader. `1` shows how to open another repository. `Ctrl-h/j/k/l`
moves between panes; `j/k` selects rows and moves to the next pane at the edge of
a list. Source previews and working-tree, staged, commit and stash diffs use
Dusty's syntax highlighting, with line numbers and separate addition/deletion
markers. In the preview, `h/l` or Left/Right scroll horizontally while the
line-number gutter stays fixed. On the Git status screen, `h` or Left at the left
edge of the preview returns to the last list. Diffs use the full preview width by
default, with tinted additions/deletions.
`|` in the preview opts into
aligned before/after columns when there is enough room, or returns to unified view. The Changes tree
expands/collapses with `l/h`. `H/L` cycles Branches, Worktrees, Remotes and Tags. Enter opens files in
Dusty, or `$VISUAL`/`$EDITOR` from the standalone tool. Worktree Enter opens that
repository. Branch Enter confirms checkout. `v` switches Changes/All files,
including highlighted source for clean tracked files. `s` stages a file, `u`
unstages it and `-` toggles; the same keys stage, unstage or toggle the hunk under
the cursor in the diff and a marked set of files, and on Submodules `s` stages the
pointer. In the reflog, `o` checks out the selected commit detached. The Commits pane follows the
selected branch, worktree or tag. Commit previews show a compact summary and one
file's diff, not a dump of every patch. Enter on a commit opens its changed-file
navigator. Tab or Ctrl-h/l switches files/diff; `J/K` changes files from either
pane. The selected path and change counts stay pinned while code scrolls. `m`
opens the complete commit message; j/k, Page Up/Down and Home/End scroll it, and
Escape returns to the same diff position. Long summary subjects show a more cue.
Escape or `q` in the file navigator returns to the same history selection. `c` commits staged files and `P` confirms a
push. `n` creates a worktree from an existing or new branch, or saves a stash in its pane;
`a/p/d` apply/pop/drop a stash with confirmation. `r` refreshes. Form fields use
ordinary typing, arrows, Tab, Enter and Escape; Ctrl-Enter submits.

### Pull, undo and rewriting history

Each of these opens a sheet that shows what will move and the exact Git command;
Enter runs it.

- `p` pulls the current branch from its upstream (everywhere but Stashes, where `p`
  pops). The sheet starts in the mode the branch is configured for
  (`branch.<name>.rebase`, then `pull.rebase`, then `pull.ff = only`); Tab and Up/Down
  pick merge, rebase or fast-forward only. Git's progress shows in the footer, and a
  conflict stops in the operation banner (`C` continue, `S` skip, `X` abort).
- `z` undoes the last commit, reset, pull, merge, rebase or branch switch, read from
  HEAD's reflog; `Z` redoes what `z` undid. Undo uses `git reset --keep`, which refuses
  rather than overwrite uncommitted changes.
- In History, on the selected commit: `s` squashes it into the commit below, `f` fixes it
  up into the commit below (keeping that message), `d` drops it, `e` stops a rebase there
  so you can amend it, and `J`/`K` move it down or up. `W` rewords and `A` amends it with
  the staged changes; on HEAD they open the usual reword and amend sheets. These run
  `git rebase -i` with an `--autostash`; a range with a merge commit is refused.
- In Tags, `P` pushes the selected tag (and only the tag) to the remote you choose.
- On a commit (History, or the commit you opened): `y` opens a copy menu (SHA, short
  SHA, subject, or the commit's URL on the forge; Enter copies it to the clipboard), and
  `o` opens the commit's page on the forge in your browser.

### Modes and the leader

Dusty Git is modal like the editor, in the editor and as `dusty-git` (which reads the
same config). A chip at the left of the footer shows the mode, with the words and
colours of the editor's statusline (`ui.status_line.mode_labels`):

- **NORMAL**: moving around and running actions.
- **INSERT**: a text box has focus: the commit message, a comment, a pull request's
  title and description, a review summary. Text boxes edit on the editor's own Vim
  engine. A box opens in Insert mode; Escape goes to Normal mode, where `h j k l`,
  `w b e`, `0 $`, `x`, `dd`, `D C Y`, `cw`, `ciw`, `cit`, `u`, `p`, `gi`, Visual `v`,
  `gv` and the rest work as in a buffer, with registers carried from one box to the
  next. `?` in Normal mode opens the keys sheet (in Insert mode it is a character). A
  second Escape, or `q`, closes the box and keeps the draft. Ctrl-Enter submits from
  either mode. A list
  filter (`/`), the reader's find (`/`) and the `:` prompt are boxes too: they open
  in Insert mode, Escape goes to Normal mode inside them and a second Escape closes
  them (a filter clears, as Escape always did). Enter keeps the filter, finds or runs
  the command from either mode, and ↑ ↓ still walk a filter's matches.
- **VISUAL**: a line range in the diff (`V`), a range of files (`V` in Changes), or
  `v` / `V` / `Ctrl-v` inside a box, where `gv` brings back the last selection.

`?` lists these under **Vim**, read from the key tables: the keys that enter each
mode are the editor's bundled bindings the boxes run, and the leader and its chords
come from the shared table (so the `lazygit` preset shows `,` and Space there).

The leader is the editor's (`input.keymaps.leader`, Space by default). After it,
the editor's which-key box lists what finishes the chord; there is no timeout, and
Escape or any other key cancels it. `<leader> e` hides the rail so the diff takes
the whole width (a list taking focus shows it again); on the forge tabs it hides
the list column.

`ui.git.keys = "lazygit"` in `config.toml` (Settings → Dusty Git → Keys) switches to
lazygit's default keys wherever Dusty Git has the same action, and `,` becomes the
leader. Some examples:

- Space stages a file, checks out a branch, applies a stash and detaches in the reflog.
- `R` refreshes; on a branch it renames, and on a commit it rewords.
- In Files, `s` stashes, Enter stages by lines and `e` opens the file.
- `M` merges and `r` rebases a branch. `g` pops a stash, and `p` pulls there too.
- On a commit, Ctrl-j and Ctrl-k move it down and up; Ctrl-z redoes what `z` undid.

A key lazygit does not use keeps its Dusty Git meaning, so `u` still unstages. The
footer, `?` and the tutor's lessons show the keys of the preset in force, panel by
panel. The default is `"dusty"`.

`<` and `>` move between the top tabs: Git, Pull requests, Issues, Actions and
Notifications. The forge tabs work with GitHub, GitLab, Gitea and Forgejo and show
the host and repository they read; [Forge tabs](#forge-tabs) covers signing in,
read-only browsing, the cache and the keys. `/` filters
issues and pull requests; `n` creates one and `c` comments. Use Tab to select
visible controls and Enter to open their forms. `?` opens a page-specific key
reference without losing your selection. Refresh/close hints remain visible in
compact layouts. Details support `h/l` horizontal scrolling and Home/End;
scroll-position labels show when more content is outside the viewport.
Multiline descriptions and
comment drafts survive cancellation and failed submissions. Metadata controls
edit assignees, labels, projects, milestones, reviewers and subscriptions.

Pull requests have Overview, Commits, Checks, Files, Activity and Merge tabs.
Select commits to inspect their highlighted patches; select changed lines to
comment inline. Review, resolve conversations, checkout, create a worktree, or
merge after review/check readiness. Merge confirmation binds to the displayed
head commit. PR creation detects a fork and its upstream, and lets you choose or
type the base repository/branch and head repository/branch. Existing user-owned
and organization-owned forks are supported. Choose Already pushed or Push local
branch, then review the exact source and destination before creating the PR.
Pushing publishes only the reviewed commit to the selected fork, never force
pushes, and refuses if the local branch moved. Escape from review returns to the
draft. If the push succeeds but PR creation fails, the draft remains available;
choose Already pushed to retry only the PR. Both repositories must be on the
displayed GitHub host, with an existing fork relationship for cross-repository PRs.

Actions keeps workflow definitions and dispatch separate from run history.
`Ctrl-h/l` changes column; `Ctrl-j/k` switches workflows/run history. Dispatch
forms use the workflow's required fields, defaults, boolean and choice inputs.
Run details expose attempts, matrix jobs, dependencies, steps, expandable logs,
cancellation and reruns. Run rows include workflow, branch and ID. Running status
refreshes automatically, and expanded logs load when the job completes. If GitHub
omits step names, timestamp-matched output is labelled; Full job log remains
available without guessing step boundaries. Expanding a step reveals its output
without an extra scroll; the run identity stays in the pane heading. Empty lists retain the terminal
cursor. Remote writes require explicit form submission.

On a conflicted file, Enter opens a side-selection form; `o/t` choose ours/theirs.
The replacement stays unstaged until `s`. `C` confirms continuation of a resolved
merge, using the existing conflict checks. Opening a normal file in Dusty preserves
the Git screen; `Space g g` resumes it.

Inside Dusty Git, `:tutor git` starts the Git tutor: 48 hands-on lessons (panes,
changes, staging, commits, history, branches, merge, rebase, reflog, stash,
worktrees, submodules, tags and remotes, discard). Each lesson builds its own
disposable repository and bare remote; a lesson ends when the repository or the
screen shows you did it. `:tutor forge` starts the forge tutor (see
[Forge tabs](#forge-tabs)). `:tutor next`, `:tutor prev`, `:tutor reset` and
`:tutor N` move between lessons; `:tutor git N` or `:tutor forge N` starts at a
lesson. Tutor worktrees stay inside the practice directory. `:tutor quit` or `q`
restores your previous Git screen, including its selections and drafts; practice
data is removed. Enter previews practice files inside Dusty Git, so the editor's
buffers remain untouched.

The embedded screen refuses writes to your workspace while it is untrusted or
editor buffers are unsaved. The tutor is independent of that workspace.
Repository mutations run in background workers.
Existing editor Git features remain available:

- file and explorer status decorations, and gutter signs for the active buffer;
- `]h` / `[h` move between hunks; `Space g h p` previews, `Space g h s` stages, `Space g h u`
  unstages and `Space g h r` resets the hunk at the cursor (reset asks for the phrase
  `reset this hunk`);
- `Space g s` opens **Review changed files (Git status)**, also available in the command
  palette. The Changes picker lists staged and unstaged files with the selected file's
  diff beside them. It starts in Normal mode: `j`/`k` select files, `]h`/`[h` select
  hunks (the diff shows the current hunk number), and Enter opens the file at that
  change. `s`/`u` stage/unstage the whole file; `S`/`U` stage/unstage the displayed
  hunk. `r` discards an unstaged hunk after the shared prompt asks for
  `reset this hunk`. Tab switches between disk and staged diffs; `Ctrl-d`/`Ctrl-u`
  scroll. `i` filters files; Escape returns to Normal, then closes. Save unsaved
  buffers before acting on their disk hunks. Binary files have file actions but no
  text hunks; deleted files cannot be opened;
- `Space g x` shows conflicts and lets you pick a side; `Space g w` lists worktrees;
- `Space g G` opens lazygit in the current file's directory, `Space g f` on the
  current file's history, and `Space g l` / `Space g c` on the log. These optional
  external profiles remain available for workflows such as interactive rebase.

The lazygit commands are ordinary terminal profiles in `[terminals.profiles]`. A profile's
arguments and `cwd` may use `{root}`, `{file}`, `{dir}` and `{line}`; for example
`arguments = ["-c", "exec lazygit -f \"$1\"", "lazygit", "{file}"]` passes the path as a
separate argument instead of splicing it into the shell string.

### Forge tabs

The Pull requests, Issues, Actions and Notifications tabs read the forge of the
repository's remote. Dusty picks the remote from `DUSTY_FORGE_REMOTE`, then
`[forge] remote` in `config.toml`, then the remote `gh` chose, then `upstream`,
`github` and `origin`. github.com, `*.ghe.com`, gitlab.com, gitea.com, codeberg.org
and next.forgejo.org are recognised by name; other hosts are covered under
self-hosted forges below.

#### Signing in

Dusty never asks for a token. It uses the first sign-in it finds for the host:

| Forge | Environment | Sign-in it reads |
| --- | --- | --- |
| GitHub | `DUSTY_FORGE_TOKEN`; `GH_TOKEN` or `GITHUB_TOKEN`; `GH_ENTERPRISE_TOKEN` or `GITHUB_ENTERPRISE_TOKEN` with `GH_HOST` | `gh auth token` (sign in with `gh auth login`) |
| GitLab | `DUSTY_FORGE_TOKEN`; `GITLAB_TOKEN` | glab's `config.yml`, then `glab auth status --show-token` (sign in with `glab auth login`) |
| Gitea, Forgejo | `DUSTY_FORGE_TOKEN`; `GITEA_SERVER_TOKEN` with `GITEA_SERVER_URL`; `FORGEJO_TOKEN`; `GITEA_TOKEN` | fj's `keys.json` (`fj -H HOST auth login`), then tea's `config.yml` (`tea login add`) |

Dusty sends a sign-in only to the API address it belongs to: the scheme, host
and port must match. If you set a custom API address on another host or port,
sign in for that address or use a token with that exact API URL as its selector.

- `DUSTY_FORGE_TOKEN` follows `DUSTY_FORGE_HOST`. With no host selector, it is
  used only for the public service named by `DUSTY_FORGE_PROVIDER`: github.com
  (API at api.github.com), gitlab.com, gitea.com or codeberg.org. If neither
  is set, it is used only for GitHub.
- `GH_TOKEN` and `GITHUB_TOKEN` default to github.com. For a `*.ghe.com` host,
  set `GH_HOST`. For other GitHub Enterprise hosts, set `GH_HOST` and use
  `GH_ENTERPRISE_TOKEN` or `GITHUB_ENTERPRISE_TOKEN`.
- `GITLAB_TOKEN` follows `GITLAB_HOST` or `GL_HOST`, defaulting to gitlab.com.
- `GITEA_SERVER_TOKEN` requires `GITEA_SERVER_URL`. `FORGEJO_TOKEN` and
  `GITEA_TOKEN` follow `GITEA_SERVER_URL` or `FORGEJO_URL`, defaulting to
  codeberg.org and gitea.com respectively.

glab's file is `$GLAB_CONFIG_DIR/config.yml`, else
`$XDG_CONFIG_HOME/glab-cli/config.yml` (`~/.config` when unset); tea's is
`$XDG_CONFIG_HOME/tea/config.yml`; fj's is `$XDG_DATA_HOME/forgejo-cli/keys.json`
(`~/.local/share` when unset).

With a token, Dusty talks to the forge's API directly after checking the token
once. Without one it can use a saved sign-in from the forge's CLI (`gh`,
`glab` or `tea`) for that host. Dusty does not pass environment tokens to the CLI. `DUSTY_FORGE_GH`, `DUSTY_FORGE_GLAB` and `DUSTY_FORGE_TEA`
name the CLI to use instead of the one on `PATH`. `DUSTY_FORGE_TRANSPORT=http` uses
only a token and `DUSTY_FORGE_TRANSPORT=cli` only the CLI. Tokens never appear in
the screen, logs, notices or cache files.

`@` on a list opens Accounts: the host, how Dusty reaches it and how to sign in.
After you sign in, press `r` there to check again; Dusty forgets what it knew about
your sign-ins and transports and tries again. A successful sign-in lookup is kept
for five minutes otherwise.

#### Browsing without signing in

With no token and no CLI, Dusty reads public repositories anonymously. The list
says `Anonymous · read-only` with the requests left before the forge's anonymous
limit. Every write is refused before it is sent and says how to sign in (for
example `Sign in to comment`). Notifications need a sign-in, so their tab is hidden.
Set `DUSTY_FORGE_ANONYMOUS=0` to turn anonymous reads off: a host without a sign-in
then shows a sign-in state instead.

#### Self-hosted forges

For a host Dusty does not know by name, it uses, in order: the `provider` you set
for it, `DUSTY_FORGE_PROVIDER` (for `DUSTY_FORGE_HOST`, or any host when that is
unset), what it found earlier, a CLI that holds a sign-in for the host, and finally
the host's public version endpoint. To say it yourself:

```toml
[forge.hosts."git.example.com"]
provider = "forgejo"            # github, gitlab, gitea or forgejo
api_base = "https://git.example.com/api/v1"  # only when the API lives elsewhere
login = "work"                  # the tea login to use for this host
```

For GitHub Enterprise Server use `GH_ENTERPRISE_TOKEN` with `GH_HOST` set to
that host, or sign in with `gh auth login --hostname HOST`. Likewise `GITLAB_TOKEN` with `GITLAB_HOST`, and
`GITEA_SERVER_TOKEN` with `GITEA_SERVER_URL`, name their host's forge. What Dusty found out
about a host is kept in `$XDG_STATE_HOME/dusty/forge/hosts.json`
(`DUSTY_FORGE_STATE_DIR` changes the directory). The file never holds a token.

#### Cache

Answers are cached on disk in `$XDG_CACHE_HOME/dusty/forge` (`~/.cache/dusty/forge`
when unset), shared by the editor and the standalone `dusty-git`. A cached list
shows at once and is refreshed in the background; with the network down you still
see the last answer. `DUSTY_FORGE_CACHE_DIR` moves the cache, `DUSTY_FORGE_CACHE=0`
keeps it in memory only and `DUSTY_FORGE_CACHE_MIB` caps each host (default
256 MiB, a quarter of that per repository). `dusty-git forge cache stats` shows its
size and `dusty-git forge cache clear` empties it. `DUSTY_FORGE_OFFLINE=1` sends no
requests at all.

#### Keys

On every forge tab: `<`/`>` previous and next top tab, `j/k` move, `Enter` open,
`Esc` back to the list, `R` refresh, `?` all keys, `q` close.

- Pull requests and Issues: `[`/`]` cycle the list's sections (Review, Mine,
  Drafts and All for pull requests) and, in the reader, its tabs; `/` filter;
  `S`/`D` save or delete a section; `v` saved views; `i` the cross-repository
  inbox; `o` open in the browser; `n` create; `C` comment; `e` edit; `x`/`X`
  close or reopen; `l` labels; `a` assignees on an open item, Accounts from the
  list.
- A pull request: `d` Files, `m` Merge (Enter on its Merge control, then
  Ctrl-Enter), `r` review, `c` check out (or reply in the reader), `w` review in a
  worktree.
- Notifications: `[`/`]` sections, `m` mark read, `M` mark all read, `u`
  unsubscribe, `Enter` open the pull request or issue, `r` refresh.
- Actions: `[`/`]` All, Failing, Running, Mine; `Enter` or `Tab` open a run; `n`/`N`
  next or previous error line; `f` the job's full log and back; `z` zoom the run
  (`Esc` returns); `a` attempts; `/` filter runs or find in a log; `w` wrap; `r`
  rerun; `x` cancel; `d` dispatch; `A` approve a waiting run; `Ctrl-s` save a log.

Sheets submit with Ctrl-Enter.

#### Forge tutor

`:tutor forge` practises all of this on a made-up project: pull requests and their
sections and filter, opening one (tabs, Files, a review), merging, issues
(comment, close), notifications, Actions (run history, the failing step, `n`/`N`,
`f`, `z`, rerun), and signing in, from anonymous read-only to a token. Each lesson
waits for you to press the key it teaches. It runs against a practice forge on your
computer (it needs `python3`), with a practice token: while it runs, Dusty ignores
your tokens, CLI sign-ins, forge settings and cache, and nothing reaches a real
forge. `:tutor quit` puts everything back.

### Custom terminal profiles

Example profile in `config.toml`:

```toml
[terminals.profiles.lazygit]
program = "/bin/sh"
arguments = ["-c", "exec lazygit"]
cwd = "{root}"
float = true
close_on_exit = true
```

Mapping in `keymaps.toml`:

```toml
[[keymap]]
id = "user.lazygit"
context = "editor"
mode = "normal"
keys = "<leader> g g"
command = "terminal.open"
arguments = { profile = "lazygit" }
```

#### The Git and debugger prefixes

`Space g` and `Space d` show available Git and debugger commands. The table records
which shortcuts are bound; unassigned keys do not invoke another action. Lazygit,
`gh` and `tea` must be installed separately. The `gh pr` profiles require GitHub;
the pull-request picker and review-comment commands also support Gitea/Forgejo via `tea`.

| Keys | Action | Status |
|---|---|---|
| `Space g g` | Native Dusty Git workspace | bound |
| `Space g G` | Lazygit in the current file's directory | bound |
| `Space g c` | Lazygit log | bound |
| `Space g l` | Lazygit log | bound |
| `Space g f` | Lazygit file history | bound |
| `Space g s` | Changed files and diff | bound |
| `Space g x` | Conflicts | bound |
| `Space g w` | Worktrees | bound |
| `Space g d` | Changed hunks in the project | bound |
| `Space g h p` | Preview the hunk at the cursor | bound |
| `Space g b` | Blame the cursor line | bound |
| `Space g B` | Open the file on the forge | bound |
| `Space g Y` | Copy the file's forge URL | bound |
| `Space g p p` | Pick a pull request and check it out in a worktree | bound |
| `Space g p v` | Pull request description (`gh pr view`) | bound |
| `Space g p d` | Pull request diff (`gh pr diff`) | bound |
| `Space g p r` | Submit a review (`gh pr review`) | bound |
| `Space g p c` | Review comments | bound |
| `Space g p a` | Comment on the cursor line | bound |
| `Space g i` | Unassigned | no command |
| `Space d s` | Start a debug session | bound |
| `Space d c` | Continue | bound |
| `Space d O` | Step over | bound |
| `Space d i` | Step in | bound |
| `Space d o` | Step out | bound |
| `Space d p` | Pause | bound |
| `Space d t` | Stop the debuggee | bound |
| `Space d R` | Restart the session | bound |
| `Space d b` | Toggle a breakpoint | bound |
| `Space d B` | Set a condition or hit count | bound |
| `Space d l` | List breakpoints and verification state | bound |
| `Space d w` | Unassigned; use `:dap.watch.add expression=...` | no prompt command |
| `Space d D` | Detach, leaving the process alive | bound |
| `Space d r` | Debug console for the selected frame | bound |

The debug console is opened with `Space d r`; `Space d R` restarts the session.

### Choose a debug launch

`Space d s` opens **Debug launch**, combining saved `[debug.sessions]` configurations
with project presets. `Space d c` also opens it when no session is running.
Rust projects offer Cargo binaries and test executables; Python offers the current
file and pytest; JavaScript/TypeScript offers the current file in Node; Go offers
the current package and package tests. The preset data
lives in `assets/defaults/debug-presets.toml`.

Rows name the adapter and say when it is missing. **Enter installs a supported
missing adapter through Tools, then resumes the selected launch**, even if you
switch files while installation runs. Rust prefers an already installed CodeLLDB
or lldb-dap; otherwise it offers CodeLLDB installation. Installers still require
a trusted workspace (`:trust`); `Space c m` opens Tools for progress and failures.
Save the source with `:w` before starting. Missing runtimes and failed builds name
the next action. `Space d t` cancels a pending debug build or launch; an adapter
installation already in progress remains managed by Tools.

Cargo builds run asynchronously and use Cargo's reported executable paths, rather
than guessing filenames in `target/debug`. If there is more than one executable,
a second picker chooses the target. Cargo's output directory must be inside the
workspace. Existing `:dap.session.start program=...` and
`:dap.configuration.start name=...` commands remain available.

`Space t d` debugs the test containing the cursor: Rust tests, Python pytest
functions/methods and Go `Test...` functions. Rust first builds the test targets,
then asks the selected executable for its test names and runs an exact match.
Duplicate function names open a test-name picker rather than running multiple
tests. Python uses a pytest node ID; Go uses an anchored test-name filter. The
Tree-sitter function must be available; JavaScript tests and Go subtests do not
have cursor-test support.

JavaScript/TypeScript current-file launches install the pinned upstream
`js-debug-adapter` release through Tools. Dusty connects to its loopback server
and follows its child-session request to debug the Node process. The adapter runs
with Node from PATH, or Dusty's managed JavaScript runtime when Node is absent.
The program itself needs `node` on PATH. TypeScript execution depends on that
Node version's TypeScript support or the project's configured loader; JSX/TSX
requires the project's build/loader configuration rather than plain Node.

## Plugins

Open **Plugins** from the dashboard, **Browse installed plugins** from `F1`, or
`:plugins`. Type to filter installed/configured plugins. Rows show version,
loaded/failed/disabled state, and permissions in plain words. Enter opens actions:

- Enable or disable for this editor session; change `enabled` in
  `[plugins.entries.<id>]` in config to keep the choice after restart.
- Reload the selected plugin, removing its old commands and UI contributions first.
- Add its folder to the workspace and open the explorer (open buffers are preserved).
- Read the full failure reason or permission list if the row is clipped.

As elsewhere, Escape enters picker Normal mode and a second Escape closes.
Safe mode blocks loading even if you choose Enable. File access is workspace-scoped;
permission to run processes gives programs your ordinary user access, not a sandbox.
Use the existing `:pkgsearch <name>` registry flow for installation and package
commands for updates; see [registry documentation](registry-client.md).

Start writing a plugin with `dusty plugin new mywords`. It creates a standalone
Rust crate, production WIT, manifest and README with build, pack and load commands.
The starter offers buffer-word completion; [the SDK](plugin-sdk.md) and
[six examples](../examples/plugins/README.md) cover more integrations. A Rust
Wasm target is required to build guests, but not to use prebuilt components.

## Recovery and health

Dirty buffers are journaled asynchronously. Use `:recovery`, `:recover`, or the dashboard recovery action after an unclean exit. Dusty never overwrites the original file automatically during recovery.

Use `:health`, `dusty --health`, or `application.safe_mode.status` to inspect runtime state. `crash.clear` clears retained crash records.

## Configuration

User configuration is loaded transactionally. Invalid reloads retain the previous working configuration. WhichKey-style help appears after `[ui.key_hints].delay_ms`; a pure prefix such as `g`, `Space`, or `Space s` remains open until the next key or cancellation. Only a prefix that is also a complete command expires through `[input].mapping_timeout_ms`.
The popup's **Keys:** heading shows the complete prefix pressed so far. Commands
come before groups, with keys sorted case-insensitively within each; explicit user
group `order` values still take precedence. Group names follow LazyVim (`file/find`,
`quit/session`, `diagnostics/quickfix`).

Current Linux path resolution is:

- Main configuration: `$DUSTY_CONFIG_HOME/config.toml` when set, otherwise `$XDG_CONFIG_HOME/dusty/config.toml`, otherwise `$HOME/.config/dusty/config.toml`.
- Keymaps and dashboard: `keymaps.toml` and `dashboard.toml` beside the resolved `config.toml`.
- Installed themes: `themes/*.toml` beside the resolved `config.toml`.
- State directory: `$DUSTY_STATE_HOME` when set, otherwise `$XDG_STATE_HOME/dusty`, otherwise `$HOME/.local/state/dusty`.
- Open files and splits are saved for each project folder in `session.json` in the state directory. Starting Dusty in a folder brings back that folder's files and never another folder's. Up to 33 folders are kept.

Dusty accepts those environment paths as supplied, including relative overrides. If no applicable environment/home variable exists, it falls back to `./dusty`. Prefer absolute override directories so configuration and state do not depend on the current directory.

Available fields, defaults and bounds are defined by the configuration serializers and validators in `crates/dusty-ui/src/config/` and [`assets/defaults/config.toml`](../assets/defaults/config.toml). Bundled mappings and dashboard actions are in [`keymaps.toml`](../assets/defaults/keymaps.toml) and [`dashboard.toml`](../assets/defaults/dashboard.toml). Run `dusty --check-config` before restarting after large edits. `:config explain key` shows where a resolved value came from; `:keymap inspect key context` explains a binding.


### Select a theme

Use `:theme.select` (or `Space u C` from editor Normal mode). Type to filter, then use Up/Down to preview the selected theme on the actual screen. **Enter applies and remembers it in editor state. Escape or Ctrl-C cancels immediately**, restoring the previously chosen theme without saving the preview. This selection dialog uses the configurable `theme_picker` context, rather than the two-Escape result-picker grammar. A newer accepted configuration reload wins over an older preview or pending discovery.

The compact chooser leaves the editor visible for live preview (up to 64 columns and 12 rows by default). It lists **Dusty**, **Catppuccin Latte, Frappé, Macchiato and Mocha**, **Gruvbox Dark**, **Nord**, **Tokyo Night / Storm / Moon / Day**, **Rosé Pine / Moon / Dawn**, and validated `themes/<name>.toml` files beside the accepted user `config.toml`. Identical current/catalog entries appear only once. Theme names are left-aligned; `Builtin`, `Installed` or `Saved` provenance is right-aligned. `Current` is separate from the keyboard selection. This uses the common picker row renderer, including plugin-provider pickers; long source labels are clipped to at most a third of the row. The optional `ui.picker.source_separator` is a prefix for that trailing source column (empty by default). Longer lists scroll; other pickers keep their existing size. `builtin.theme` has its own ordinary-window placement rule. The file's declared `name` must match its filename; names use letters, digits, `-` or `_` (up to 96 UTF-8 bytes). Files are regular, non-symlink TOML files of at most 128 KiB, with the existing semantic roles and validated color fallbacks. Discovery examines at most 256 directory entries and loads at most 31 installed files; it reports invalid files and limits instead of silently applying a fallback. `--clean` skips installed-theme discovery, but does not clear editor state; safe mode skips state restoration. Palette sources and MIT/Apache-2.0 license notices are in `assets/themes/README.md` and `LICENSES/`.

Theme selection does not reload the rest of your configuration or restart tools. The atomic state writer saves the chosen palette snapshot under `metadata["ui.theme.snapshot"]` in `session.json` below the resolved state directory above. It restores on the next launch, including when opening a file directly. Preview alone is never saved. The save runs in the background, and state-save errors are reported. Normal persistence settings apply: disabling persistence disables automatic theme saving; disabling `restore_on_startup` disables restoration. `:config.explain key=ui.theme` and `:config.explain key=theme.styles.accent.foreground` identify the effective editor-state selection. An accepted configuration reload cancels any older pending theme restore. Child terminal programs still control their own output colors.

**No configuration-file write is needed to remember a choice.** A changed `ui.theme` in `config.toml` takes over when Dusty reloads it while running. Reloading an unchanged `ui.theme` keeps your choice, and editing `config.toml` while Dusty is closed does not override a saved choice at startup. In Settings, press `r` on **Color Theme** to clear the choice and return to the configured theme or the default. If there is no chosen theme, `r` removes the `ui.theme` setting and returns to the default. Selecting a theme never rewrites configuration files. Bundled names are `dusty`, `catppuccin-latte`, `catppuccin-frappe`, `catppuccin-macchiato`, `catppuccin-mocha`, `gruvbox-dark`, `nord`, `tokyo-night`, `tokyo-night-storm`, `tokyo-night-moon`, `tokyo-night-day`, `rose-pine`, `rose-pine-moon` and `rose-pine-dawn`. The 14 bundled palettes work offline; chooser discovery does not download anything. Plugins cannot yet contribute themes through their manifests or WIT—use custom Dusty TOML files for now, not executable Neovim theme plugins. For names other than the reserved original `dusty`, an installed same-name file takes precedence when loading configuration; malformed installed files are reported, not silently replaced by the bundled palette.

### Toggle the file explorer

Press `<leader> f e` (Space, then `f`, then `e` by default) to open or close the explorer. The same shortcut works while the explorer is focused and from the normal editor when the panel remains visible. A customized leader is respected. Escape still closes the explorer; `l` still expands/collapses the selected directory. The command is `:explorer.panel.toggle`; `:explorer.open` and `:explorer.close` retain their explicit behavior.
