# todoist-tui

A keyboard-driven Todoist terminal client with Vim-style navigation,
customizable shortcuts, and embedded Neovim editing. Changes are saved locally
and synchronized in the background, so cached tasks remain usable offline.

<p align="center">
  <img src="docs/images/todoist-tui_1.png" alt="todoist-tui screenshot 1" width="49%">
  <img src="docs/images/todoist-tui_2.png" alt="todoist-tui screenshot 2" width="49%">
</p>
<p align="center">
  <img src="docs/images/todoist-tui_3.png" alt="todoist-tui screenshot 3" width="49%">
  <img src="docs/images/todoist-tui_4.png" alt="todoist-tui screenshot 4" width="49%">
</p>

## Install and run

### From source

Requirements:

- Rust 1.88 or newer to build the application.
- Neovim (`nvim`) on `PATH` for editing.
- For clipboard copying: `wl-copy` on Wayland, or `xclip`/`xsel` on X11.

Clipboard helpers run in the background with timeouts; an unavailable display
or hung helper does not block navigation or quitting.

```sh
git clone https://github.com/HartmutFritz/todoist-tui.git
cd todoist-tui
cargo build --locked --release
```

Save your [Todoist API token](https://app.todoist.com/app/settings/integrations)
in `API_TOKEN` in the cloned project directory, then start the application:

```sh
printf '%s\n' 'your-todoist-api-token' > API_TOKEN
chmod 600 API_TOKEN
./target/release/todoist-tui
```

### Nix / NixOS / Home Manager

With flakes enabled, run directly:

```sh
nix run github:HartmutFritz/todoist-tui
```

Or add the flake to your system or Home Manager inputs:

```nix
inputs.todoist-tui = {
  url = "github:HartmutFritz/todoist-tui";
  inputs.nixpkgs.follows = "nixpkgs";
};
```

Pass `inputs` through your NixOS `specialArgs` or Home Manager `extraSpecialArgs`,
then add the package in your module:

```nix
{ inputs, pkgs, ... }: {
  environment.systemPackages = [
    inputs.todoist-tui.packages.${pkgs.stdenv.hostPlatform.system}.default
  ];
}
```

For Home Manager, use `home.packages` instead of `environment.systemPackages`.
Packages support `x86_64-linux` and `aarch64-linux`; following your own nixpkgs
requires Rust 1.88 or newer. The package includes fallback Neovim and clipboard
helpers. Your existing `nvim` on `PATH` takes precedence, with your usual config.
Alternatively, use `inputs.todoist-tui.overlays.default` and install
`pkgs.todoist-tui`. TLS respects `SSL_CERT_FILE`/`SSL_CERT_DIR`, then
`NIX_SSL_CERT_FILE` and system CA bundles, with packaged certificates as fallback.

### Authentication

For an installed application, save the token in
`${XDG_CONFIG_HOME:-$HOME/.config}/todoist-tui/API_TOKEN` and restrict its
permissions to your user (`chmod 600`). Alternatively, set
`TODOIST_TUI_TOKEN_PATH` to an existing non-empty token file, including a
runtime-managed secret. Keep token contents out of Nix expressions and the Nix
store; only the runtime file path belongs in configuration.

Token precedence is `TODOIST_API_TOKEN`, then `TODOIST_TUI_TOKEN_PATH`, then
legacy application-root `API_TOKEN`, then the user-config token file. An explicit
token path that is missing, unreadable, or empty reports an error. Without a
token, the application starts in local-only mode; add one and restart to sync.
`TODOIST_TUI_CONFIG_PATH` does not change the default token-file location.

## Everyday use

The left pane contains Inbox, Today, Upcoming, favorite filters, and projects.
Today includes overdue tasks; Upcoming covers today and the next six days.
The right pane shows the selected view's tasks and remembers your selection.

Press `?` for all active shortcuts and the configuration path. Uppercase letters
below mean Shift+letter.

| Key | Action |
| --- | --- |
| `j` / `k`, Down / Up | Move down / up |
| `h` / `l`, Left / Right | Focus navigation / tasks |
| Enter | Enter tasks, open task details, or confirm a picker |
| `gg` / `G` | First / last item |
| `g` + at least two characters | Jump to a uniquely matching project or favorite filter |
| `p` / `f` / `F` | Search projects / active tasks / filters |
| `a` / `q` | Add a task at the top / bottom in Todoist order |
| `c` | Add a subtask |
| `e` | Edit a task, or a filter from its details |
| Space | Toggle a task's bulk-selection mark, then move down |
| `d` | Complete / reopen a task |
| `D` | Delete a task and its subtasks |
| `t` / `T` | Edit / remove the due date |
| `1` … `4` | Set the selected task's priority to p1 … p4 |
| `@` / `v` | Toggle a label / move a task to another project |
| `+` | Fuzzy-search an assignee for a team/shared task; choose Unassigned to clear |
| `>` / `<` | Indent / promote a task |
| `u` / Ctrl+r | Undo / redo a task change from this session |
| `L` / `A` / `C` | Toggle label grouping / current-view alphabetical order / completed tasks |
| `P` / Ctrl+f | Add a project / personal filter |
| `R` | Rename the selected project |
| `r` | Bulk rename marked tasks in the task pane; otherwise synchronize |
| `J` / `K` | Move the focused project or task down / up among siblings |
| `y` | Copy the focused title |
| Ctrl+0 … Ctrl+9 | Set/remove a project's space override |
| Ctrl+i / `I` | Hide/unhide a navigation item / expand or collapse hidden items |
| `E` | Show the complete synchronization error |
| `S` | Inspect queued and rejected synchronization operations |
| `Q` | Quit |

Project (`p`, `v`), task (`f`), and assignee (`+`) pickers use built-in,
case-insensitive fuzzy matching: `wk` finds `#💼 Work`, and `prj rpt` finds
“Project reports.” Best matches appear first; spaces separate search terms.
Project search includes hidden projects. Task search covers active tasks only.
Filter and label pickers use name prefixes.
Type a search and press Enter, or press Esc once to select results with `j`/`k`.
A second Esc cancels.

From the task list or task details, `v` moves to any other cached personal or team
project, including hidden projects. Type a fuzzy destination search and press Enter. Parent
moves include their subtasks; supported moves work offline and support undo/redo.
Todoist does not support moving individual tasks out of a team workspace; the
application explains that restriction before applying a known unsupported move.

Help and detail dialogs close with Enter, Esc, or `q`. Tasks that have a
description show a text indicator (`☰`) on the right; Enter opens the full
description in a dialog titled **Task**, without shortcut hints in the title.
The dialog also names the project the task belongs to, which is useful for a
task opened through search.

Task shortcuts also work in that dialog: `e`, `v`, `@`, `+`, `t`/`T`, `1`–`4`,
`d`/`D`, `c`, `>`/`<`, and `J`/`K` act on the task whose details are open.
`y` copies its displayed title; `u`/Ctrl+r use the usual session undo/redo history.
Editors and pickers replace the dialog; direct changes return to the task list.
This also works for tasks opened through search, including other projects.

Scroll task, filter, and error details with `j`/`k` (or your configured movement
keys) to read long titles, queries, and descriptions in small terminals.

Task titles wrap at word boundaries. A word too wide for a row appears as `…`;
open details to read the complete title.
Selection stays visible even in very large, heavily wrapped task lists. The task
page keeps four rows of context above and below the selection and scrolls only
when you move past the fifth visible row from either edge.

Tasks are grouped by label by default, and that grouping is remembered between
runs. Label groups appear in your Todoist label order, and `A` never changes
it: alphabetical sorting rearranges tasks inside each group only.
`A` sorts alphabetically only in the current project or view; each project,
filter, Today, and Upcoming remembers its own choice after restart. Views without
a saved choice use Todoist order. After upgrading from the old global setting,
enable `A` separately wherever you want alphabetical order. Subtasks stay with
their parent.
`C` shows/hides completed tasks only in the current project or view, with the
same independent saved choices. Views without a saved choice hide completed
tasks; after upgrading, enable it separately where desired.
With completed tasks shown, `d` advances selection to the task that was directly
below the completed task. At the end of the list it selects the preceding task,
or keeps the sole task selected.
Alphabetical sorting affects only the displayed order; `a` and `q` still record
top/bottom placement, which appears once sorting is disabled. In Upcoming,
date groups determine placement instead. Disable alphabetical sorting in the
current view before using `J`/`K` there.

`J`/`K` keep task moves within the same project, section, and parent; project
moves stay among siblings in the same workspace and folder. Reordering and
top/bottom placement synchronize to other Todoist clients.

Personal projects default to space `1`, team/shared projects to `2`; built-in
views and favorite filters lead space `0`. Space overrides and hidden membership
are saved locally. Children follow their root project's space even when an
ancestor is hidden.

## Adding and editing

`a`, `q`, and `c` open Neovim with your usual configuration. The first line
accepts Todoist Quick Add syntax; following lines are the description:

```text
Buy milk tomorrow at 9 #Shopping @errands p1
Two bottles of oat milk.
```

The selected project is the fallback destination; from Today, Upcoming, or a
filter, the fallback is Inbox. An explicit `#Project` takes precedence.
Natural-language metadata is confirmed by Todoist during synchronization.

Use `e` to edit a task's title and description; metadata not mentioned in the
edited expression is preserved. Use `t` for a due expression such as `tod`,
`tomorrow at 9`, or `every Friday`. Empty due input removes the date.

From the task list or task details, `1` to `4` set the selected task's priority
directly, where `1` is p1 and `4` is p4. The change applies immediately, works
offline, supports undo/redo, and is queued for synchronization. The bindings are
configurable as `[keybindings].priority_1` to `priority_4`.

For a task in a team/shared project, add `+Name` to the edited first line, such as
`Review proposal +Ada`. Todoist resolves the name during synchronization using
the task's project, or an explicit `#Project` in the expression. Omitting an
assignee keeps the existing assignment.

From the task list or task details, `+` opens the same fuzzy finder as the project
picker, listing cached active collaborators for that task's project. Enter
assigns the highlighted person; **Unassigned** clears the assignment. These
changes work offline, preserve task selection, and support undo/redo. Synchronize
once after upgrading to populate the collaborator list. The binding is
configurable as `[keybindings].edit_assignee`.

The editor window is titled **Neovim**. Every editor starts in Insert mode:

- Enter inserts a newline by default.
- **Esc, then Enter saves and closes** through Normal mode. `:w` also saves.
- Shift+Enter in Insert mode always inserts a newline, even with save-on-Enter
  enabled. This requires a terminal that reports Shift+Enter distinctly.
- Two consecutive Esc presses within 400 ms, or `:cq`, cancel.

Validation errors or unsuccessful local saves retain your draft for correction
or retry. If Neovim cannot reopen, the recovery dialog offers Enter/`e` to retry
and Esc/`q` to discard it. Background refresh errors leave an active editor open.

Only favorite filters appear in navigation. Use `F` to find any cached filter,
Enter to open its details, and `e` to edit it. Frozen filters are read-only.
Filter editors require exactly three lines; use arrows to move between fields:

```text
Filter title
(today | overdue) & #Work
favorite = true
```

Use `favorite = false` for a non-favorite filter. Removing the current filter
from favorites switches to a surviving view and restores its task selection.
Unavailable views leave the task pane empty.

### Bulk rename

In the task pane, press **Space** to mark tasks (press it again on a marked task
to unmark it). Space advances to the next task, as in Yazi. Checkmarks and the
selection count show the current batch; Esc clears it. Marks stay with tasks
when sorting or synchronizing, and clear when switching views.

Press **`r`** with tasks marked to open **Neovim** containing one title per line,
in the displayed task order. Edit those lines, keeping the same number of
non-empty lines, then save normally. Line 1 renames the first marked task,
line 2 the second, and so on. Unchanged lines leave their tasks untouched.
Titles are literal: descriptions, labels, dates, priorities, assignees, and
hierarchy are preserved. Duplicate titles are allowed. Edit existing multiline
titles individually.

Changes apply together locally, work offline, and synchronize in the background.
`u`/Ctrl+r undo or redo the whole batch. A rejected save retains the draft for
correction; cancelling retains the marks. A successful save clears the marks.
With no marked tasks, `r` synchronizes as usual. The configurable actions are
`toggle_task_selection` and `bulk_rename`.

## Configuration

On Linux, configuration is optional and defaults to
`~/.config/todoist-tui/config.toml`. Copy [config.example.toml](config.example.toml)
there, or create a file containing only your changes. Restart after editing it.

```toml
[editor]
save_on_enter_in_insert = false # Set true to save with Insert-mode Enter too.
visual_line_navigation = true  # Add gj/gk fallbacks for otherwise-unmapped j/k.

[keybindings]
down = ["j", "down", "ctrl+n"]
up = ["k", "up", "ctrl+p"]
quit = ["ctrl+c"]

[special_add]
w = "#week" # Open Quick Add with this existing project as the fallback.

[project_jumps]
ww = "#week" # Type gww to jump to this unique visible project.
```

Each binding accepts alternatives; `[]` unbinds an action. Omitted settings keep
their defaults. See the example file for all actions and supported key names.
Normal-mode Enter always saves, regardless of `save_on_enter_in_insert`.

Bind symbols using their displayed character, such as `?`, `@`, or `+`;
`ctrl++` means Ctrl+plus. Shift+Tab and BackTab are equivalent. Embedded Neovim
supports standard xterm function keys F1–F63; higher numbers are ignored there.

Special-add keys must not conflict with regular bindings. Project lookups ignore
case and accept names with or without `#`. Custom jump prefixes must contain at
least two supported characters and cannot overlap; mapped projects are excluded
from ordinary name-prefix jumps.

## Synchronization and data

Synchronization starts at launch, after changes, and every 60 seconds. Local
changes survive restarts. Background refresh bursts yield to keyboard input;
navigation and quitting remain available after long idle periods. The bottom-left
indicator shows the current state:

| Indicator | Meaning |
| --- | --- |
| Green **Synced** | Online with no queued changes |
| Orange **Pending** / **Syncing** | Changes are waiting / synchronization is running |
| Grey **Offline** | Todoist is unreachable; local use remains available |
| Red **Error** | Read the accompanying explanation; `E` opens full details |

Correct a rejected change and retry with `r` from the task pane. Unrelated
changes can continue synchronizing. Automatic retries respect server-requested
delays. Failed filter/history refreshes retain cached results and report
staleness. Completed history initially includes the previous 89 days and
refreshes at most every 15 minutes.

Favorite filters refresh after your changes upload. On the main screen, `r`
requests fresh filter results even within the one-minute polling interval. The
current filter is refreshed first, and results appear as soon as ready, while
other background work continues. Unrelated rejected changes do not block these
refreshes. Interrupted requests are retained, and failed filters keep their
cached results and staleness messages until refreshed. Server-requested retry
delays still apply.

For an old “Moving from a workspace is not implemented” rejection, use `u` if
that move is still in this session's undo history, or find the task at its cached
destination and use `v` to move it back to a project in its original team. Then
synchronize. This safely removes the rejected move's queue blocker; pressing `r`
alone cannot make Todoist support the original move. See
[Todoist's limitation](https://www.todoist.com/help/todoist/teams/move-a-team-project-to-your-personal-projects-Kw3GqRNlC).

Use `S` to inspect the local queue without synchronizing: `j`/`k` select an
operation, `h`/`l` change pages, and Enter opens its full error, dependency, and
progress details. Enter/Esc/`q` returns to the list; Esc/`q` closes it. From the
list, `r` refreshes the snapshot. These keys follow your configured bindings.

Recurring tasks remain active after completion. Common all-day rules preview the
next occurrence locally, including day/week intervals and weekday lists such as
`every mon, fri`, safe month/year intervals, and `every!`/`after` intervals.
Plain daily/weekly and explicit completion-relative rules follow completion day;
scheduled intervals retain their phase. Explicit ISO start/end bounds are
supported. With an absolute timestamp, `every! 3 hours` previews elapsed time.
Ambiguous month-end/leap-day dates, floating/local-clock times, and unsupported
rules wait for Todoist confirmation.

On Linux, the database defaults to
`~/.local/share/todoist-tui/todoist-tui.db` (respecting `XDG_DATA_HOME`). Back it up
to preserve offline-only changes. Use a separate database for each Todoist
account; an account mismatch stops synchronization.

Existing caches upgrade automatically. The next synchronization refreshes
ordering information while retaining queued local changes.

| Environment variable | Purpose |
| --- | --- |
| `TODOIST_API_TOKEN` | Token override; takes precedence over all token files |
| `TODOIST_TUI_TOKEN_PATH` | Explicit token file; must exist and contain a token |
| `TODOIST_TUI_CONFIG_PATH` | Custom configuration file; it must exist |
| `TODOIST_TUI_DB_PATH` | Custom database path |

Licensed under the [MIT License](LICENSE).
