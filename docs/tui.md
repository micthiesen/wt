# TUI guide

Run `wt` with no arguments to open the terminal interface. Press `?` in the
board for every key; `/` searches it, by key, alias or purpose. Its title
shows the running wt version and, with `[github.events]`, the events
listener's. This guide explains what the board shows and how it behaves,
not which key does what.

## Keys

wt is keyboard first: the mouse only scrolls, selects text and opens links.
Movement is vim's everywhere: `j`/`k`, `g`/`G`, `Ctrl+D`/`Ctrl+U`, `/` to
search, `Esc` or `q` to close, and `h`/`l` fold and open sections as in a
vim file tree. A lowercase letter acts on the row under the cursor; its
capital is the same verb at a wider scope or that verb's palette (`d` removes
a worktree, `D` dissolves its section; `w` sets a row aside, `W` lists the
rows set aside). `U`, `P`, `Q`, `H` and `T` open
views and predate the rule, and `F` (notes) is not `f` writ large either; `Z` opens the verification page as `z` opens the change guide. Frequent actions get one unshifted key; rare ones
live in a palette (`a` for the row, `;`, `M`), and any of them is found and
run from `?`.
One key per action, no aliases (`F12` stays beside `Enter` because it also
leaves a session). A layer's opening key also confirms or closes it (`a a`,
`v v`, `?`). Nothing destructive runs on a single key without a confirmation,
and no binding needs a chord only the kitty keyboard protocol can send.

## Layout

The list takes 44% of the width, clamped to 32..60 columns, and the right
column holds details above the attention feed. Details get at most 20 rows; the
feed gets the rest and at least 7. Below 60 columns the panes stack vertically.
With `[ui].activity_pane = "full_width"`, list and details share the top region
and the attention feed spans the bottom with at most 12 lines of content, so a
taller terminal grows the list and details instead. Terminals smaller than 20 columns or 5
rows show a resize prompt. The UI uses a Nord-derived palette and Nerd Font
glyphs; a terminal font without Nerd Font symbols shows placeholder boxes.

Each section starts with a dim rule naming it, separated from the previous
section by a blank line. A row shows, left to right: the stack rail (dim, two cells a level, drawn only on a row stacked under another row of its section: [the rail](stacked-prs.md#the-rail)), the work-status marker, one blank, the worktree's two-character ID,
dim, and one space before the title (`◆ B4 Title`), so outside a stack every
title starts in the same column, and a stacked row's starts one level right of its parent's ([Worktree IDs](fleet.md#worktree-ids); the ID
blank for a row being created; a row of another listed repository shows the
ID that repository gave it, in the remote colour instead of dim, since two
repositories can issue the same two characters, with `B4 ▣ slug` in its
details border and `B4@relay <slug>` in text, a form no ID of this
repository takes; and left out on every
row, the marker keeping two blanks, when the pane is narrower than 36 cells,
where, if any row is another repository's, the ID's cells stay to hold a
server glyph on those rows and stand blank on the rest, so titles still
start in one column),
the title exactly as named (issue
identity appears in details, never as a title prefix), a dim `→ Section` when a stack member sits apart
from its parent's section, and a right-aligned glyph cluster. The cluster's
fixed order is what the row owes (see [What a row owes](#what-a-row-owes)), action
running, dirty, rebase or conflict, deploy, AI session
state, review bot, review decision, PR state or merge-queue position, and CI
checks. A row's glyphs sit together against the right edge with no
gaps, so a row wearing few of them gives its title the rest. `[ui].hidden_badges` removes slots by name (`watch`, `action`, `dirty`,
`rebase`, `deploy`, `session`, `review_bot`, `review`, `pr`, `checks`).
While the row's agent holds the merge (`wt babysit`)
and its pull request is open or not opened yet, the row's work-status marker
is a baby carriage (󰚏) in the colour the marker would have had, so the status
still reads from the colour; the details pane's status line wears the same
carriage in the same colour. The PR slot draws as it always does. A merged or
closed pull request, or a landed row, draws its usual marker.
The cursor keeps three rows of context while scrolling and the
list border carries a scrollbar when rows overflow. When the board changes on
its own (a refresh adds, removes or moves rows), the cursor's row stays on the
same screen line, and a viewport scrolled with the wheel keeps its top row.
At startup the cursor stays on the top row while rows arrive and sort into
place, until a key is pressed or wt selects a row it created; from then on it
follows its row.

Work-status markers use color for state: red for needs-human, yellow for
needs-testing or blocked, cyan for working, purple for review, green for ready
or verified, and a dim hollow dot for todo or unset. A slash marks a gated or
dropped status. A hollow marker in a state's color means the saved status SHA
differs from the current observed HEAD, and overdue post-merge verification is
red. A yellow hourglass replaces the marker while a
worktree initializes: from the creation request until its checkout exists, and
then while the dependency install that creation started is still running. The
ordinary marker returns when the worktree is ready for a session. While the
row's agent holds the merge (`wt babysit`)
and its pull request is open or not opened yet, a baby carriage replaces the
marker, in the colour the marker would have had. A row with a review stamp ([`[history] stamps`](configuration.md#history-which-skill-uses-a-worktrees-history-records)) wears a star in place of its status circle, solid while HEAD is the stamped commit and hollow once it has moved; gated, dropped, initializing and landed rows keep their own marker, and the details status line ends with the star and `<skill>`. A landed row's marker says where the change is with its shape and what the row still needs with its colour, not its asserted state. The shape is the merge glyph, or with `[branch] production` set the production glyph once the change is released. The colour is red when the row asks for a person (one of its sessions waits on one, or its status is needs-human: landing answers neither) or something it owes is overdue, yellow while something is due, blue while everything it owes waits, and green when it owes nothing. A row that ended with nothing to land keeps its own shape (the dim merge glyph of `verified`, the slash of `dropped`) and takes those colours only while it asks or owes. Landed
means the branch's own commits reached the base: its PR merged at this HEAD,
or at a head this checkout holds only copies of (rebased onto a newer base,
or with the base merged in, after the push), or its HEAD is in the base and
was either merged in or committed on the branch itself. A
worktree only fast-forwarded (or reset) to a base commit is never landed, even
when its recorded fork anchor is older. The same
answer drives the glyph and `c`, and `c` never offers a row whose status is
working or needs-human.

A section is on screen only while at least one row is drawn under it. Rows
drawn in the Landed block or the history list do not count, so a section
whose worktrees have all landed, been removed or moved away disappears with
no header and nothing to clean up. It is remembered, not deleted: its place
in the board order and its fold stay stored, and it comes back in that place
when a row is filed in it again (`v`, `wt section mv` or `wt new
--section`). A remembered section with no worktree filed in it is forgotten
30 days after it was last used, or sooner when more than 32 such names pile
up; a section's last use is the last time a row was moved or created into it.
The Inbox and the Landed block follow the same rule. `D` dissolves a section
that has rows, after a confirmation, moving them to the Inbox.

Sections fold with `Tab`; `h` folds the section of the row under the cursor
and `l` opens a folded one. Only folded sections are cursor stops; an
expanded section is just its rows. A folded header reads `[×NN] Name` with a
right-aligned count of each marker its rows wear, most urgent first, so it
shows exactly the glyphs you would see expanded (dim markers such as todo,
finished and being removed are left out), plus conflicts and failing checks. Selecting it shows the
[section's pane](#a-section-headers-pane) in the details pane. Rows in a
section are ordered by work-status urgency (`ready`, `needs-human`,
`needs-testing`, `review`, `working`, statusless, `todo`, then merged or gone
last), with the manual order as the tie-break; manual section placement
remains separate. Within a status, rows without a manual order sort first, and the rows of a stack drawn in the same section sort as one unit,
placed by the shallowest of them. A stack member
whose own work has landed is drawn as a single row and its children as roots,
so moving a merged head (`v`, `J`/`K`) moves only that row.

Every landed local row, and every row whose work ended with nothing to land
(asserted `verified` or `dropped` with no commits or changes of its own:
[owed.md](owed.md#the-landed-block)), is drawn in one derived block,
**Landed**, instead of its section. The block sits after the manual sections and the Inbox, is
hidden while empty, and folds like a section. Its header counts its rows by where they stand, leaving out a count
of zero, open or folded. `N needs you` (`N need you`) comes first, in red: the rows that
ask for a person, each counted there alone whatever it owes. Of the rest
only `N due` is coloured, as its rows' own `due`
labels are (red once anything is overdue). Folded, the name is on the left
and the counts are at the right edge (`[×29] Landed      3 due · 24 waiting ·
2 done`); it shows no marker tally, since a landed row's marker says only
what the counts already do. The counts outrank the rule: a pane too narrow
for the whole header says `wait` for `waiting` and `human` for `needs you`
(`Landed · 3 due · 24 wait · 2 done`). Open, it then drops its quietest
counts whole, `done` first and then the waiting count, keeping its rule
and name (`── Landed · 1 human · 3 due ──`), and gives up the rule only
when even that does not fit; the folded header instead drops the name
(`[×29] 3 due · 24 wait · 2 done`). A word is cut only in a pane
narrower than the shortest form.

    ── Landed · 3 due · 24 waiting · 2 done ──────────────
       Renew the add-on expiry             due staging  …
       Retire the Edge fallback             production  …
       Rerun the renewal check            Mon 10:53AM  …
       Drop the old topic sweep               verified  …

Rows are in landing order, oldest first: a row never moves inside the block
when what it owes changes or on a later refresh. The landing time is the one
the row's first `landed` history event recorded: the pull request's merge
time where GitHub gave one, else the committer time of the base commit that
brought the branch in (the merge commit on the base's first-parent line, or
the branch's own commit when the base fast-forwarded to it). So several
merges that wt first sees in one refresh are still in the order they merged.
An event from before that was recorded, or with neither known, counts as
landed when wt saw it, which also breaks a tie; then the slug does. A row
with no `landed` event is placed by the newest commit of its branch, then by
when its checkout was created. History loads after the
first frame, so until it has loaded every row is placed by its last commit
time and the order can change once when the landing events arrive.

Each row says, dim and right-aligned just left of its glyph cluster, what it
waits for next: `due staging`, `due production` or `due` (yellow, red once
anything is overdue), `staging`, `production`, the time its next item comes
due (`10:32PM`, `Fri 06:12PM`), or `other work`. A row that owes nothing
more says how its checks ended instead of `done`: `verified` in green
when every check it had is closed, `no check` dim when there was nothing
to check ([where a row's checks stand](#where-a-rows-checks-stand)). A row
with some checks closed and some open adds the fraction (`due staging
1/3`). A row with an open check that holds the next release says `blocks
release` in red, whatever else it waits for, and the header counts it
first, as `N blocking` in red, instead of under `due`: that count is
never dropped, whatever the width. A row that asks for a
person says `needs-human` there instead, in red like its marker: that is
what it waits for, and its own pane says what it owes and what it asks. Otherwise the label is the
heading `wt owed --all` lists the row under
([how a row is filed](owed.md#the-landed-block)), so the two agree. The
labels end in one column, two cells from the title, whatever glyphs a row
wears beside its label. The label
and the glyph cluster outrank the title: a long title is cut with an
ellipsis to make room for them, and the label goes only in a pane too narrow
for it and eight cells of title.

A row being removed stays where it was drawn, in the Landed block or in its
own section; there is no separate group for removals. Its title is struck
through while the removal runs, and stays struck through if the removal
fails. In the Landed block its label says `checking removal`
until the worker has recorded the removal, then `removing`, or `removal
failed` in the error colour, in place of what the row waited for, and the
header stops counting the row.

#### A section header's pane

Selecting a section header shows a roll call. The border names the section
and its row count (`To Merge · 12`). The counts by state come first, with
the glyphs and colours their markers wear (`● 3 ready · ● 1 needs-human`).
When they do not fit on one line they wrap over two lines (three in a pane
24 rows or taller), and only a pane short of both width and height drops the
words for glyphs and counts alone (`● 3  ● 1`). An ordinary section and the
Landed block follow the same rule. An ordinary section adds its risk counts
and the mechanical facts (the shield and `1 high` in the risk colour, PR-open, failing-check, dirty,
restack and conflict glyphs with their counts, stale statuses, what landed
rows owe). The conflict and restack counts, here and in the folded header,
count the rows whose badges show those glyphs: a branch that will not rebase
cleanly onto its base wears the conflict glyph, a rebase in progress the
restack glyph, and so does a conflicting branch whose agent is working now
(one whose turn is over, even with a background `wt wait` running, is not
resolving it). The facts lead with what holds rows up: `N needs you`
with the needs-human marker and `⊘ N gated` (rows waiting on a merge gate).
Then each row takes exactly one line and nothing more: its marker, its title,
and against the pane's right edge its risk once ready (shield and word) and the
badges the list gives it, each badge kind in a column of its own so one glyph
reads down one column. The title takes everything those columns leave and is
cut with an ellipsis only when it does not fit. A narrow pane keeps at least
8 cells of title: badge columns give way from the right, then the risk word. A row being removed is crossed
out as in the list. When the pane is too short, rows past what fits fold into
a `+N more` line. A pane too short for five rows drops the facts lines, then
its blank lines, then the state counts, before it shows no row: a section
with rows always shows at least one, or its `+N more` line. Without the facts
line it still says what is blocked: the counts ride on the `+N more` line, or
lead the key line when every row fits.

`V` shows notes beneath the rows that have something to add, each at the
pane's full width under the row's title and wrapped, never cut: `asks` with
a needs-human row's ask, `gate` with what a gated row waits on, `failing`
with the checks failing on its open PR, `removal failed` with why, and for a
landed row each thing it still owes with where (`staging  Import preview
renders`, `since 07:34PM  delete the flag`). A row with none of these adds no
line; its own pane has the rest. While notes show, every row is drawn under
the same head the pane keeps collapsed (a short pane keeps the notes in view
rather than the facts), and the pane scrolls with `Ctrl+J`/`Ctrl+K` (with a scrollbar when it overflows).
`V` again hides them, and they hide whenever the pane shows another row,
or header, whether the cursor moved or a refresh moved it. With nothing to show, `V` says so and changes nothing. The key
hint sits on the pane's bottom edge in the key chips every hint line uses
(`tab fold · V notes · y copy · L rename · D delete · J/K move`, each key
bold), says `V notes` or `V hide notes` when there are notes, and drops
whole keys rather than cut one.

#### The Landed block's pane

The Landed block's pane counts what its header counts plus the rows on
their way out (`1 needs you · 3 due · 8 waiting · 4 done · 1 removal
failed · 2 removing`). Each count wears the marker its rows wear in the
list: the merge glyph (or the production glyph, with a production branch) in
the colour of what the rows need. Below the counts its rows are drawn by the
block's own row code, so each reads exactly as it does in the list (prefix,
title, what it waits for next, its glyphs), under a heading for what they
need, most urgent first: `needs you`, `removal failed`, `due` (`due,
overdue` in red), `waiting`, `done`, `removing`. Inside a heading rows
go by what they wait in, then in the block's landing order. Two things the
list has no room for are added for a person deciding what to act on or clean
up: a dim column on the right says how long ago each row landed (headed
`landed`, in a pane at least 56 cells wide), and the `done` heading says how
many `c` would remove (`done · 1 of 2 safe to remove (c)`), with what
keeps each other done row beneath it, in the cleanup review's words:

    1 due · 4 waiting · 2 done

    due                                                   landed
    ◆    Renew the add-on expiry          due staging         3d
    waiting
    ◆ B4 Retire the Edge fallback          production         5d
    ◆    Rerun the renewal check          Mon 10:53AM        1w
    done · 1 of 2 safe to remove (c)
    ◆ NH Drop the old topic sweep                done         2d
    ◆ C7 Landed work, then kept going            done  ✎      4h
         kept: 2 files changed

A short pane gives up those reasons first, then the headings (the rows then
run most urgent first in one list), then folds rows into `+N more`, as other
section panes do. What a row owes is listed in its own pane, and beneath it
here after `V`. There is no rollup of asserted states or risks, no attention
count and no "blocked on" group: those describe rows before they merge. The
keys add `c clean up` while a row owes nothing.

The block cannot be renamed, deleted or used as a move target, and a row in
it cannot be moved or reordered: the notice reads `Landed is derived from
what landed rows owe; its rows cannot be moved by hand`. The row's stored
section is untouched. A section whose rows are all drawn in the block is not
shown until a row is filed in it again.

Wherever a worktree is a row of its own it draws one prefix: the row's
glyph, one blank, its two-character ID, then one space (`◆ B4 eng-12-fix`).
The list, the history list, section panes, the cleanup review and the feeds
draw it; a row with no ID keeps the ID's cells blank so titles stay in one
column, and a pane too narrow for IDs draws the glyph and two blanks. The
cell after a glyph is always a plain space: Ghostty draws a Nerd Font icon
full size, as wide as the badge cluster's, only when a space (or nothing)
follows it, and shrinks it to one cell before a letter or a no-break space.
Where the glyph would only repeat the row the pane was opened from, the
worktree is named by its bare ID: the details pane's border
(`B4 eng-12-fix`), the history page's record and the row history modal's
heading.
Every menu, confirmation and toast that names a worktree in plain text says
`B4 eng-12-fix` (`Status for B4 eng-12-fix`, `Removed B4 eng-12-fix`), and
help's row badges explain the ID. A toast reporting a result is one
sentence-case line in the past tense that names what it acted on (`Moved
B4 eng-12-fix to Fan`, `Set B4 eng-12-fix to ready`, `Removed 2 worktrees`);
progress names the local host `this machine`, and a success the board
already shows, such as a swap within a section, clears the toast instead of
saying `done`. One blank row always separates the
border from the title, which wraps in full, and one separates the facts
from what heads them, with or without a status banner; only a title a person set is
tagged, with a dim `(user)` (see [Worktree titles](#worktree-titles)).
The work-status banner follows: a header line, then the note behind a rail in
the state's color. Until the row's own work
lands the header is the asserted state (`blocked · ready`, or `blocked ·
working` and the like for a gate carried onto another state, with the gate's
slash while a gate is set), risk as its shield and word in the risk colour
(`⛉ high`, as the feed and timeline draw it), age, `commits since` when the status
predates HEAD, and `owes N` when the row owes anything: the list itself
follows the labeled rows (see [What a row owes](#what-a-row-owes)). The
fields of a ready note (`REVERT`, `IF WRONG`, `UNTESTED`, `OPS: none`)
and of an escalation (`ASK`, `RECOMMEND`, `WHY`) align under a hanging
indent, with `ASK` in the rail's colour; any other `OPS` text is prose like
the rest, because what a worktree owes is in its list, not its note. A web
address in a note or in what a row owes is underlined in the link colour
and opens in the browser on click, from any row it wraps to.

Labeled rows follow, with dim right-aligned labels and each value's text
after its glyph (the branch's too), so every value starts in one column; a
row with no value shows a dim `—` there. `[ui].rows` controls their
order and visibility: `branch` (with its landing base), `issue` (also
`linear`), `stage`, `dev`, `pr` (number, merge queue or auto-merge, checks with
failing names, review, review bot, and with `[guides] enabled` the change
guide last), `claude` (every Claude and OpenCode
session, the F12 target first), and `git` (dirty or clean, diff against the
merge-base, last commit and creation ages, upstream counts in parentheses, base
counts in brackets). The git row's counts are body text, never the status
yellow or red, and leave out a zero side (`+12`, not `+12 −0`); a row with no
commits ahead of its base shows no `committed` age, because its last commit
is the base's. A worktree whose session follows links
([`wt follow`](automations.md#following-a-link)) has a `follows` row for as
long as it does, one line a link, whatever `[ui].rows` lists. The pane no longer shows a `path` row: the id is ignored
where it is still listed, as unknown group names are. On narrow panes the `pr` and `git` rows drop their least important
parts first. When GitHub removed the pull request from the merge queue after
wt armed it and nothing holds the merge, the `pr` row says `removed from the
merge queue: <reason>` in the warning colour, with GitHub's own word for the
reason (`removed` in a narrow pane). It is the rule `wt wait` and `wt fleet`
use, and it is shown only from a live GitHub read. A GitHub or host error
remains visible as an error, and an unavailable fact shows `—` rather than
reading as clean.

Below the rows come a rebase block when the branch would not rebase cleanly
onto its base (listing up to eight conflicting files from a `git merge-tree`
pre-flight), paused automations, the session summary, PR comments, and the
unresolved thread count (`+N or more unresolved threads` when GitHub holds
more threads than one read returns, so N is a lower bound). The status line wraps only between its ` · `
separated items, so a continuation line starts under the first line's text
and never with a separator. A folded section's details are described under
[A section header's pane](#a-section-headers-pane). The details pane scrolls with `Ctrl+J`/`Ctrl+K` and
shows a scrollbar when it overflows.

`n` puts the new row at the top of the Inbox, wherever the cursor
is. Move it with `v` once you know where it belongs, or have the manager file
it ([`[manager] organize_new`](manager.md#filing-new-worktrees-opt-in)). `N`
creates at the selected row, so its new row appears below that row or stack, in
its section; it forks from the trunk like any other, and `--base <branch>` in
the prompt stacks it. A folded section, the Inbox included, opens and receives the new
row at the top. This position is stored on the controller,
including for a remote checkout. An unstarted row keeps this position across
restarts. Its work status takes precedence once assigned. Until then the
row keeps its place behind the row it was created after through `J`/`K`
presses, its own and its neighbours', and takes a stored order only when it
crosses into another section. A new row also keeps its drawn place when the
row it was created after is moved, lands, is being removed or is gone, and
removing a row does not change the order of the rows that remain in its
section. One limit: when the followed row moved to another
section, or was a remote row that is gone, the new row is placed by that
row's stored order, which need not be where it was drawn; it does not jump
to the top. Deleting a section moves its rows
to the Inbox in the order they had. Filing a row in a remembered section
puts the section back at its stored place; a new name goes after every
stored section.

Creation immediately selects one optimistic row with its title and the
initializing hourglass. Normal list navigation, attention controls and default-harness switching
remain available. The
chosen host resolves the exact checkout identity before creation starts, so
inventory replaces that row without a duplicate. Navigation away is preserved
when preparation or creation finishes. Worktree actions, including F12, become
available when the real checkout is ready; F12 is never queued automatically.
Dependency installation continues as a background action; the row keeps the
hourglass until that action ends, whatever its outcome. Its details git line
reads `waiting to install` while the install is queued for one of the three
install slots, then `installing dependencies`. A removal request
keeps the row in place with a dim gray, struck-through name while safety
checks run. When the worker accepts removal, the row stays where it is drawn,
still struck through, and file cleanup continues in the background
([the Landed block](#the-landed-blocks-pane) describes the label a landed row
wears meanwhile). A row being removed does not reorder, cannot be filed in
another section, and is never the row a new worktree is created after. Active
removals reject duplicate requests, and session entry on that row (F10, F11,
F12, Shift+F12, `;` and their pickers) says **removal is already in progress**
instead of queuing behind the teardown. A failed removal stays in place,
struck through, with an alert marker in place of the trash marker; the details git line wears the same
marker and reads `removal failed`, and the details and attention panels show
the error.
Press `d` to inspect the failure and review a retry; the host repeats all
safety checks. If checkout identity is missing, the menu permits inspection
only. When the failed record's checkout is no longer in Git inventory, `d`
instead offers **Dismiss failed removal**, showing the error. Dismissal
forgets only that record: it deletes no files or branches, so delete any
leftover directory by hand. The host refuses it as stale unless the record
is still the same failed job, path and branch, and the checkout path is
absent and unlisted. Rows being removed survive restart, even after partial deletion. A row leaves
the list only after the worker confirms success and inventory drops it. A request
cancelled before worker startup restores the normal name style. Delayed hazard reviews are queued separately for each checkout
and host. They appear one at a time after the current menu closes; navigation
does not discard them, and neither does a dialog that another request opens
over one. Each confirmation still rechecks its checkout witness.
A confirmation you did not ask for (a hazard review, a sign-in prompt, or a
"Stop …?" prompt answering a palette key) ignores Enter and `y` for its first
400 ms, with a notice, so a key meant for the board cannot confirm it. Cancel
and scroll keys work at once. A confirmation reopened after the host
refused it as changed keeps `Changed since you looked: …` as its first line.
While it still names what was refused it reads `Reading what changed. This
updates, and takes Enter, in a moment.` and takes no commit; it is rebuilt
when the board shows something newer and then waits the 400 ms, closes with
the notice when the newer board does not offer it, and takes the commit
after 5 seconds if the board has not changed. Two rules guard the board for
400 ms after a layer you expected is not there. When a key asks for a menu
and gets a notice instead, keys that act are ignored, `q` and Ctrl+C
included, and the footer adds `key ignored: no menu opened`; keys that only
move or scroll, the mouse and Esc pass. When a confirmation closes by commit
or cancel, only a second Enter, `y`, `n` or `q` is absorbed (`key ignored:
the prompt just closed`); every other key acts at once. A layer opened by a
key ends the window, and so does Esc. A confirmation that opened while you were in a
session waits again when you return.
Commands taking more than three seconds show elapsed progress. A queued command
names the conflicting operation or capacity wait; this is progress, not a
completed request. Independent controls do not wait for checkout creation.

### Cached, pending and failed states

**How soon a change shows.** A commit, a checkout, staging, or a file at a
checkout's top level shows within about a second on any row. An edit below a
checkout's top level that touches nothing else is not watched: the row you
have selected is read again while it is on screen: every 5 seconds at
first, then 10, 20, 40 and at most 60 while those reads find nothing new
and no key is pressed. Any key, a new selection or a change starts it again
at 5. So the edit shows there within 5 seconds while you are at the
keyboard, and within a minute on any other row or after a long idle. A
dirty row on screen also reads its line counts (`+N −M`) again with each
of those rereads, so a further edit to an already changed file shows there
on the same schedule. Nothing is reread for selection while a session holds the terminal.
The details pane's base counts (`[↑a ↓b]`) and conflict check come from a
second, heavier read after the status, so they follow a commit a little
later than the list's dirty mark.

At launch every pane shows the last data wt saved for it, so the board is
populated before the first fetch. Each pane's title names its state the same
way: `GitHub cached 3m` while that domain shows saved data, or
`MaxBook GitHub cached 3m` for a remote host in the fleet summary,
`loading…` before any data exists, `↻` while a fetch takes a moment, and
`<source> failed` when a fetch failed (the last good data stays visible; saved
data that also failed to refresh reads `GitHub cached 3m · GitHub failed`).
A worktree whose Git details cannot be read shows why in its own details at
once; `Git details failed` waits until its retry a few seconds later fails too.
The app log records each failure a title names, once, with its cause.
The age belongs to that saved domain, not the whole board or its last refresh.
A successful read clears its cached marker even when the data is unchanged;
a failed or skipped read does not. Unused tracker answers do not mark the list
stale. The list summarizes every host; a row's details reflect only that row's
host. The top bar does not repeat source freshness labels from pane borders.

Every change you make appears at once. Worktree rows contain their title,
stack references and status glyphs only, never issue prefixes or status text.
One fixed-width pending glyph marks `…` while a request is in flight, `↻`
once accepted, or `?` when its outcome is unknown. Uncertainty takes precedence
when several changes are pending. Full explanations, such as
`? arming merge (unconfirmed)`, stay in the details title. Unknown action
outcomes and expired updates also enter the attention feed. Board-wide changes,
such as switching the primary harness, show progress in the bottom status line.
A board that loses the wt service keeps its last data under a red notice
there ([service.md](service.md#when-the-board-loses-the-service)).
Uncertain board-wide outcomes stay in Attention, without replacing the top bar.
A failed request
rolls back at once with an error toast. A failure or notice from an earlier
request of yours is shown even while a later one is pending; the failure then
stays beside that request's progress and result until your next action. The
board's own background reads never interrupt. A change that a fresh read still does
not show after its deadline (30 seconds for GitHub, reviews and issue statuses;
12 seconds for local state; 10 minutes for creating a worktree and 30 for
removing one) is dropped with a notice; nothing is resent automatically. While
no read that started after the change has finished, a GitHub change waits up
to 120 seconds and a local one up to 60. A key that turns out to
have nothing to do ends its marker at once. Toggles act on what the row shows, and GitHub writes are refused
if the PR or its head commit changed since you saw it.

The bottom pane shows the attention feed; its title says how much is new,
such as `attention · 2 new`. Attention is what may need you: a worktree that asks for you, is ready to
merge, was verified or dropped, a section move made elsewhere (agents, the
manager, another process), a comment from someone else, a removal, a dev server
crash, the manager waiting, and every failure, conflict and warning. Progress
(`working`, `review`, `todo`, `needs-testing`, tracker status changes,
actions that succeeded or were skipped, agent tool errors) is recorded only
in the app log, as are your own moves in this TUI, including rows a deleted
section returns to the Inbox, and statuses you set with `u`, which also show
as the toast.

The feed draws one entry per row in fixed columns: a dim local time to the
minute (entries keep the order of their instants, and the seen rule falls
between two entries of one minute by instant), then the kind's glyph in its
colour and the worktree's two-character ID, the prefix the list
draws for a row (the ID blank for anything that is not a worktree, and for a
worktree removed before it had one; IDs are left out wherever the list
leaves out its own), then the message. The ID is logged with the line, so a
worktree removed since keeps it. A message is a bold headline, compact
glyph-and-word facts, and the note last in body gray:

```
04:51PM ⑂ QP ready to merge  ×2  ⛉ medium  ○ production  MCP tag errors name rej…
04:49PM ⊗ 4E clean worktrees  its agent is not idle (running git -c
    protocol.ext.allow=never fetch)
04:51PM ↻ E5 Restack stack  ⚠ michael/move-webhook-recei…n-delete-them
    conflict, handed to its agent
04:48PM ⏻    MCP credential refused  ×4  mcp-feedback  https://api.example/mcp (HTTP 401)
02:25PM 🗑    removed  coz-4710-old-cleanup-before-ids
04:46PM ──── SEEN ────────────────────────────────────────────────
```

The example spells the Nerd Font glyphs as plain symbols. A status line's
glyph says what the status asks, in the state's colour: a raised hand for
needs you, a beaker for needs testing, the merge glyph for ready, an eye for
review, a wrench for working, an open circle for todo, a checked badge for
verified and the slash for dropped. Each fact wears the
board's glyph: risk its shield in the risk
colour, a gate the blocked mark in yellow, an owed check `○` and its stage, a
section move the folder before the section, a restack conflict the conflict
mark before the branch (a long branch is cut in the middle), a comment the
speech bubble before its author, a tracker change the tracker status glyph.
Removals are a dim trash can (red when refused), a dev server crash a red bolt,
the manager waiting the people glyph in the session-needs colour, an action a check (green done, dim
skip, yellow when its outcome is unknown, red failed), MCP event delivery a
plug (green arriving, yellow unavailable, polled where a stream was asked for,
or events dropped, red when the credential is refused), an automation that
failed or waits long the gears (red failed, yellow outcome unknown or still
waiting), merge when ready that did not arm the merge-queue mark before its PR
number, timed watches that fired late the bell, a wake-up or check prompt not
confirmed a paper plane, a session's failed terminal command the terminal prompt,
a configuration warning the gear, a deploy probe a rocket, a refused
credential a red key (green when it works again), and a notice an
info mark, a yellow warning or a red cross by level. Routine news from the manager, the
git remote or configuration wears that source's glyph. Anything that is not
a worktree is named in the message by its own words (`origin`,
`mcp-feedback`), and a worktree without an ID by its title or slug, dim.
Help (`?`) lists these glyphs under "attention and activity". Text cut to the
pane ends in `…`. In attention, a question, a failure and a conflict wrap at
word boundaries onto rows indented four cells from the pane's edge, and show
every word: a fact that does not fit its row starts the next one whole (an
over-long branch keeps its two ends); everything else stays on one row. A worktree that says the same thing again folds its earlier
line into the later one with a dim `×N`. MCP delivery for one
rule folds into its latest state (`after N reports` once it recovers), as
do each stage's deploy probe and each credential; events that may have been missed stay their
own line, since a recovery does not undo the loss. Scrolled back, the pane keeps its top
entry in place as lines fold or age out below and above it. Lines
about the selected worktree (its ID, or its tracker issue) wear an accent bar
in the pane's left padding cell, wrapped rows included, and draw their time
bright and their ID in the accent colour. Nothing fills behind them, so they
read at least as clearly as other lines, and no text moves as the selection
changes. While following, the newest entry
ends on the bottom row and an entry cut off at the top shows its rows from its
first, in order, with `…` on the last one the pane has room for. Entries already marked seen are muted whole, glyphs and
emphasis included (a line about the selected worktree keeps its bar, time
and ID), above a `SEEN` row carrying the watermark's time (blank
for the moment after `x` before that time's local label arrives; every row
keeps its columns); when
nothing new follows it and the feed overflows the pane, that row takes the
bottom row, and an empty attention feed reads "nothing needs you". The
attention watermark is saved and `x` marks the current feed as seen.
`Ctrl+E`/`Ctrl+Y` and the
mouse wheel scroll the pane, and `Esc` returns to the newest lines. A session's own output is its terminal
(`F12`). The feed is restored from the app log on startup.

The header shows worktree and removal counts, refresh motion, paused or queued
automations, a dim `↑` notice when a newer wt release is available or installed
and awaiting a restart ([updates.md](updates.md)), GitHub's GraphQL budget once
less than a quarter is left (`gh 12% left (23m)`, warn-colored; see
[github-events.md](github-events.md#graphql-budget)), the primary harness's rate-limit windows (colored as they near
the limit, with time to reset), and the primary harness glyph. Claude's
windows come from `~/.cache/claude-statusline-usage.json`, written by a
statusline outside wt, and read like Claude Code's status line:
`5h 52% (5m) · 7f 20% · 7d 20% (1d13h)`. The order is the session window, each
per-model weekly (`7` plus the model's initial, busiest first), then the
account weekly; a window the plan lacks is left out, countdowns use the two
coarsest units, and a countdown repeated by a later window shows only on the
last. A reading over 30 minutes old turns dim and ends with
`as of <age> ago`, and a window it saw reset shows `?` instead of `0%`. Refreshing uses
a traveling bar wave in a reserved 12-cell slot, so counts and
right-aligned telemetry stay put as refreshes start and finish. The wave follows
the number of refreshing source lanes across hosts and eases to rest. Its 10 Hz
timer stops when idle or covered by a modal; animation only repaints the header.
The footer shows
the active prompt, a toast (failures in red with a glyph), a source error,
board-wide action progress, or a
static key hint (`? help · t title`, or `? help · n new` on a board with no
worktrees, whose details pane then says what a row will show), and on the right a
fixed legend of the special slots: `[m] manager  [,] wt  [.] dotfiles` whenever
the footer has room for it beside the key hint and a 40-cell toast, otherwise
`[m] [,] [.]`. Every enabled slot is always listed, running or not: the
manager and wt always, dotfiles while its checkout (`paths.dotfiles`) exists.
A slot's key takes its session's state colour (as in [Session
colours](#session-colours)) while one runs there and is dim while none does;
the brackets and names stay dim. The manager Claude session also shows
context occupancy after a transcript turn provides usage. It is the
percentage Claude Code's own status line shows: the last reply's prompt
tokens against the window Claude Code compacts at. That is
`CLAUDE_CODE_AUTO_COMPACT_WINDOW` (wt's environment or a settings `env`
block), else a window `/autocompact` saved for the model
(`modelSettings`), else `autoCompactWindow`; unset or `auto`, it is 400K
on a model with a native 1M window and the model's window (200K) on older
ones. The details pane's `% context` is the same figure, and names the
window. These are status
labels, not clickable buttons.
Physical terminal presence is separate from conversation identity. A live
terminal without a reliable activity signal uses the unknown-state color rather than the absent-terminal muted style. Title signals
never assign history, route messages, or establish that automation may act on
an idle session.

Modals share one frame: a rounded border (yellow for destructive confirms), a
title, and their keys listed along the bottom edge. Pickers show chords or
digits in a key column and a `›` cursor. Confirm hazards are red. Help (`?`)
groups the keymap by area and ends with a glyph legend built from the same
rules the list uses; `/` filters with a match count and highlights hits.

History rows are prepared in the background and retained when the pane closes.
`T` shows them immediately while tracker and landing facts refresh.
When `T` opens removed-worktree history, the list pane reads `removed · N`,
with `· B blocking` when B rows have an open check that holds the next
release and `· K loose` when K rows have a loose end, and, under a blank row as the board's list starts, groups rows under day rules, each day starting at 04:00AM local time. A row
shows one marker for how it ended and the ID it held,
as the list draws a row (a record from before IDs existed keeps
the ID's cells blank, so its title lines up with the rest), the title, at
most two words saying what needs a look, and the time of day it was removed
(its age when it has no day rule). The outcomes:

- shipped: in production, or merged on the base where no `[branch] production` is configured; a quiet green check.
- not deployed: merged on the base, not yet in production; the blue merge glyph and `not deployed`.
- abandoned: the PR closed or the work dropped; a dim cross and `PR closed` or `dropped`.
- no code: nothing to land and nothing saying there was (no PR, `verified`, `todo` or no status); a dim hollow circle and `no PR`.
- not landed: removed without landing while the record says there was work (an open PR or one whose state was not recorded, a merged PR whose later commits did not land, or a status still in progress); a yellow warning and `PR open` or `not landed`. This is the row that may have lost work.

The words beside the title, most pressing first, are a check that is due,
broken or holds a release (`check due`, `check broken`, `blocks
release`: [where a row's checks stand](#where-a-rows-checks-stand)), a
step that is due (`owes <its first line>`, yellow, red when overdue),
work that did not land, a tracker task still open (`task In Review`: the
tracker is read live, so this is the task's status now, while the marker is
what the record saved at removal; a done or cancelled task says nothing),
where its checks stand when that is quiet (`verified`, `no check` on a
row that landed, `check waiting`), a step owed later, then the outcome
words above. A check has no other word: an owed check is said by its
standing, once. The last words give way first when the
pane is narrow, so the title keeps at least 16 cells. A row has a loose end
when it did not land, owes something, has a check still open, or its task is still open; `l` shows
only those rows and says so in the pane title, keeping the selected row
when it is one of them. Older records can be checked
against a bounded local GitHub-merge and production-history scan while history
is open. A landing only moves forward: once a removal is proven in
production its record keeps that (`landedOn`), so a later refresh or restart
never shows it back at the base. The `removal record` pane shows the title and branch, then one sentence saying how it ended and when it went, and by what when its `removed` event says (`Merged into main, not deployed yet. Removed today at 04:12PM by the board's cleanup.`), then `Loose ends` (`none` when there are none): work that may not have landed, what the record still owes (one line an item, each ending with the command that closes it there: `wt done <id> --slug <slug>` for a due step, `wt done <stage> --slug <slug>` for a check), a task the tracker still has open, and paused automations. A verification provider's open checks are one line there (`1 of 3 checks done · 2 due · blocks the next release`, with `Z opens its page` where it has one). Reference facts follow: `checks` for a row with none open (`verified · all 3 checks done`, `nothing to check`), the PR as `#<number> <state>`, the tracker task and its status, the slug when it differs from the title, the host of a remote row, the status it asserted where the sentence does not already say it (a landed row's was about the merge), what it was blocked on, the last status `note`, and the row's recorded history when it has one. A branch or slug too long for its row breaks after a `-` or `/`, never cut. Both panes draw a scrollbar on their border when they overflow, and the record pane scrolls no further than its last line. `Enter` restores (a restore of a branch that still exists keeps its stack base, its owed verification and, within the 30 days an ID is held, its ID), `H` opens the row's history modal as on the board, `p` opens the PR, `i` opens
the issue when known, and `y` copies the branch. `j`/`k`, `g`/`G`, and `PgUp`/`PgDn` move the cursor, `Ctrl+J`/`Ctrl+K` scroll the record pane, `r` refreshes, and `Esc` or `T` returns to the board. The attention feed's own keys also work: `x` marks it seen and `Ctrl+E`/`Ctrl+Y` scroll it. Global keys (help, performance, create, manager and slot sessions, automations pause) work as on the board, and `q` quits the app. `p` and `i` toast when nothing is recorded, and `O`
opens the main clone as it does on the board.

### Where a row's checks stand

A landed row and a removal record each say where their post-merge checks
stand, in one word that reads the same in the Landed block, the removed
view and both panes:

| word | means |
|---|---|
| `no check` | nothing was to check: no check was owed, and a [verification provider](owed.md#checks-a-provider-keeps) lists none for its pull request |
| `verified` | every check is closed (done or waived), or the worktree's own status is `verified` where no provider lists a check |
| `check waiting` | a check is open and cannot be run yet: its stage does not have the change, the provider runs it itself or has not listed it, or a fix is awaited |
| `check due` | a check can be run now; red once overdue |
| `check broken` | a check was recorded broken and no fix is linked |
| `blocks release` | an open check holds the next release: a provider's check marked `holds` on a stage that runs it, or a due check of the worktree's own set `--before-release` |

`1/3` follows while some checks are closed and some are not. The counts
take the provider's checks from its record, open and closed, and the
worktree's own open checks from the owed list. A landed row's pane says the
same in its header after the phase (`done · verified · all 2 checks done`,
`2 due · 1 of 3 checks done · blocks the next release`). The provider
forgets a settled pull request once its worktree is removed, so the removal
record keeps how many of its checks were closed
(`providedChecksClosed`); a record written before that was kept reads
from the status it saved. A host on an older build prepares no summary:
its rows read from their owed list alone.

### More than one pull request

A worktree is for one branch and one pull request. When its checkout has
been on another branch that carries an open pull request, or one GitHub has
not answered for, the details pane says so in one warn-coloured line:
`Holds more than one PR: also draft #12 on <branch>, <branch> (PR unknown)`.
That pull request has no row, so nothing else on the board shows its checks
or reviews, and the worktree cannot be removed until the branch has its own
worktree ([fleet.md](fleet.md#one-pull-request-per-worktree)).

### What a row owes

A worktree has one list of what it still owes ([owed.md](owed.md)): its
merge gate, the check owed in each stage, and the steps it comes back for.
The details pane lists it after the labeled rows and one blank line, always
in full: nothing folds, and the pane scrolls (`Ctrl+J`/`Ctrl+K`, the wheel)
to its last line. Each item is a line with its mark, its "when" and one
detail at the right edge, then all of its text in the same column as the
"when". When any item says more than its one line, a blank line keeps each
item apart from the next; a list of
one-liners stays tight. The lines below show every form; the gate is
listed only until the row's own work lands, so a real row never shows it
beside a landed header:

    ● since 11:36AM                                       wt done 93co6q
      confirm prod logs, then open the PR retiring the old path

    ○ staging                                                     3 steps
      Chat topic sweep and queue run on the Worker crons.
      1. post three 50+ char messages in one channel of a brand with topics
      2. after the next :07/:22/:37/:52, entity_topics rows exist for the
         brand and the queue table is empty again
      3. the Worker log shows one sweep and no retries

    ○ production +7d                                                in 6d
      retire the Edge function fallback

    ○ Fri 06:12PM · by manager                                  in 1d21h
      rerun the renewal check

    ? check vault · exited 2: vault sealed
      rotate the key

    ○ merged                                               before release
      Before the release carrying #3879: confirm the add-on route.

    ⊘ before merge
      prod secret missing
      clears when ○ #3806 in production

    ● staging · relay #412 deploy-config                   before release
      Confirm SIGNING_KEY_ID is set in staging
      pass  relay pass 412 deploy-config --evidence "<what you did and saw>"
      fail  relay fail 412 deploy-config --note "<what went wrong>"

- **A provider's check.** A check a
  [verification provider](owed.md#checks-a-provider-keeps) keeps is named
  after its "when" by the provider's own name for it, and lists under its
  text the commands that record a result there, whole. Its detail says
  where it stands when the mark does not: `needs a person`, `runs by
  itself`, `awaiting fix #436`, `fix #436 deployed`, `not listed yet`, and
  `broken, needs a fix` in red with a red mark and a `why` line. `as last
  read` in yellow means the provider cannot be reached.
- **Order.** What is due first, then what waits for staging, for
  production, for a known time (soonest first), for anything else, and the
  merge gate last.
- **Mark.** A filled dot in yellow once the item is due (red when overdue),
  the gate's slash, `?` while a condition it waits for cannot be read, and a
  dim hollow dot while it waits. That an item is due is its mark and the
  color of its "when", never a word.
- **When.** As few words as place it. A check,
  or a step waiting for the row's own stage, is the stage: `staging`,
  `production`, with a delay `production +7d`. A condition on another pull
  request or commit is `#3889 production`, `#3889 merged`, `be228d9
  production`; on another worktree `<slug> merged`; on a
  release `production release`; on a probe `check <id>`. A time is `10:32PM`
  today, `Fri 06:12PM` within six days, `Dec 2 09:24AM` beyond. Several
  conditions are joined with `&`. A due step reads `since 07:34PM` and the gate
  `before merge`.
- **Detail.** One thing, dim, right-aligned to the pane, the first of:
  `overdue` (red), `awaiting deploy` while a check's stage does not run the
  landing yet, `wt done <id>` for a due step (a pointer: the command also
  takes `-m`), a countdown for anything whose time is known (`in 6d`, `in
  1d21h`, `in 40m`: a time, a check put off, a delay that is already running),
  `N steps` for text with numbered steps, and `before release` for a step
  set with `--before-release`.
- **Tails.** Short dim words after the "when": `before release` when the
  detail says something else, `by <who>` for a setter that is neither
  the row's own agent nor you, `delivery not confirmed` for a wake sent
  without proof it arrived, `delivering` once the conditions held, `held:
  automations paused` while a pause holds the delivery, and the reason a
  condition cannot be read.
- **Text.** All of it, wrapped under the "when", with the author's line
  breaks kept: a check's opening line and then why only that stage can prove
  it, or a step's prompt; then its numbered steps (`STEPS: 1. … 2. …`), each
  wrapped under its own text. The opening line, or a one-paragraph prompt's
  first sentence, is in the item's colour and the rest a step dimmer, so
  what the item is reads first. Note fields in the text (`ASK:`, `WHY:`,
  `IF WRONG:` and the rest) align under a hanging indent as in the banner. A check set by a build from before line
  breaks were stored, or restated by one, is one line and reads as one paragraph before
  its steps. A gate's text is followed by a dim line
  saying what clears it, `clears when ○ #3806 in production` (`clears at
  05:00PM` for a time, `, then wakes the session` with a `--then`), or `a
  person clears it`.

A pane too narrow to set the detail apart puts it after the "when". Times
are in this machine's clock, and countdowns are refreshed at least every 30
seconds while anything waits.

Once the row's own work has landed, the header reads from the list instead of
the asserted state, and says nothing else: `● due` for one thing due, `● due
· 1 waiting` when more waits behind it, `● 2 due · 1 waiting` for several
(the lines below say what), `◷ waiting for staging · 2 owed` (or `waiting for
production`, `scheduled`, `waiting on other work`, as
`wt owed --all` heads them), or `✓ done`. The claim's
risk and age are not repeated: they were about a merge that has happened. A
row that asks for a person leads with that instead, in red (`● needs-human ·
✓ done`, or `● needs-human · live` while one of its sessions waits on
someone), and its note's rail is red too. A row someone is still at work on
says so after the phase (`· working`, `· review`). A row with nothing owed lists nothing.

In the list, the first slot of the badge cluster (`watch` in
`[ui].hidden_badges`) carries one mark for what the row owes: a filled dot
while something is due, with the count when more than one item is (`+` from
ten), red when anything is overdue; a dim hollow dot while everything waits,
yellow when a condition it waits for cannot be read. A gate only a person
clears is the marker's slash already and adds no mark. Once the row's work
has landed its marker on the left carries the phase, so the mark is shown
only as the count of two or more things due. A folded section's
header counts markers only, so it never shows a mark its rows would not, and
its rollup in the details pane counts rows with something `due`, `owed,
waiting` and `overdue`. The Landed block has [its own pane](#the-landed-blocks-pane).

### Waiting rows

Watches are delivered by the automation engine, so `Q`, `A` and `Ctrl+A`
work whenever a row waits or a fire is queued, even with no `[[automations]]`
configured. Pausing holds deliveries; conditions keep being evaluated.

### Row history

`H` opens the selected row's history as a modal, for a live row and, in the
`T` view, a removed one too. Its header is the row's
marker, ID and title, the slug beside it (on the next row, whole, when it
does not fit), then one summary line built from the events, such as
`created 3d ago · ready for 2h · 4 review rounds · 2 automations` (a landed
row leads with its phase instead of its asserted state: `due · merged 3m
ago`), showing
only the parts the events support. After a blank row the timeline reads
newest first under day rules drawn as the `T` list draws them (`── today
───`). Each event starts with a time and the glyph and color the board uses
for the same fact (a status wears its work-status dot, a gated status the
warn circle-slash, failing checks the red check glyph), then a headline in
that color, the facts the attention feed draws as tokens (a risk as its
shield and word in the risk color, `blocked on <gate>` in warn, an owed
check as the hollow dot and `check owed in <stage>`), dim metadata (who, PR
number, rule, check names, delivery state), and a status note or a quoted
message in body gray; a note's own lines and labelled parts (`REVERT:`, `IF WRONG:`) run on
with ` · ` between them (`fabricated · IF WRONG: nothing`). An event too long for its row wraps, every word kept,
its further rows indented four cells as the feed's are; a message, a copy
of what the session already holds, stays one row cut with an ellipsis.

A status line says only what is new. `by <who>` names whoever asserted it
unless that was the row's own agent, and is left out when no one was
recorded. A gate and an owed post-merge check are carried by every later
status, so `blocked on <gate>` and `check owed in <stage>` appear only on the
status where they first appear or change, compared with the status before
it; a status that drops the gate says `gate cleared` once, and a note the
status before it already carried is not repeated. A gated status keeps its
warn circle-slash on every line.

Runs of noise fold into one line carrying the latest time: three or more
status changes back and forth between the same two states (`ready ↔ review
×4`), review rounds in a row from one reviewer (`review: 2 findings` with
the round count), and the same automation outcome repeated within ten
minutes (`×3`). Only neighbouring events fold, so a line never hides
something that happened in between. A status that sets or clears a gate or
an owed check is never folded.

A watch reads as at most two lines, both wearing the bell: when it was set,
and what wt did. Set (teal) says what it will do, with `at` for a time and
`when` for anything else: `will wake the session  at 11:08PM`, `gate clears
when #3806 in production · then wakes the session`, with `by <who>` unless that was the row's own agent or you. What wt
did (green) follows: `woke the session  at 11:08PM`,
`cleared the gate and woke the session  check flag=go held`. That one line
stands for everything recorded about the firing: the conditions holding, each
action taken within a minute of the one before, and the status change that is
wt clearing the gate, so no separate `gate cleared` status line appears. A
wake whose delivery nothing confirmed reads `wake sent, delivery not
confirmed` in yellow, and the attention feed says so once; it is not sent
again. `held  <what>` appears alone only while the conditions hold and nothing
has been done yet (automations paused, a busy session), and an action
delivered more than a minute after another keeps its own line. When the
conditions already held within ten seconds of the watch being set, its set
line folds in too and the line ends `as soon as it was set`. `stopped
waiting  for <what>` (dim) is a cancel, and `gave up waiting  for <what> ·
<why>` (yellow) is a watch wt dropped.

What the row owes reads as one line a change. `due: <what>` (yellow dot)
when a wake was delivered after the row's work landed, with `wt done <id>`
dim beside it; it stands in for that wake's `woke the session` line, and
`wake sent, delivery not confirmed` follows when nothing proved the delivery.
`done: <what>` (green) carries the evidence dim beside it, `again <when>:
<what>` (hollow dot) is an item put off with `--again`, and `dropped:
<what>` (dim) one that was let go. A check is named by its stage: `done:
staging check: <first line>`. `by <who>` follows unless that was the row's
own agent.
`wt history` says the same in sentences: `will wake the session at 11:08PM`,
`gate clears when <what>, then wakes the session (set by manager)`, `woke the
session: check flag=go held`, `cleared the gate: <what>`,
`held: <what>`, `stopped waiting for <what>`, `gave up waiting for <what>:
<why>`.

A skill or slash command used in the row's Claude Code session, when
`[history] skills` lists it, is one line with a terminal glyph: the command
in bright text, then its arguments and who ran it in dim, such as
`/fable-review` or `/check  src/foo · by agent`. Nothing follows a command
the person typed; `by agent` is the row's own agent invoking the skill, and
`by <who>` anyone else. The summary line counts them (`2 skill runs`). A
`wt mark` note wears a sticky-note glyph and reads `note  <text>`, with `by
<who>` unless the row's own agent or you added it. `wt history` says `ran
/fable-review`, `ran /check src/foo (by <slug>)`, and a note's text alone,
ending `(by <who>)` when an agent added it.

The modal is drawn from the board on every frame. While it is open, new
events appear at the top; a reader who has scrolled down stays on the line
they were reading. In a terminal too short to keep the header pinned, the
header scrolls with the timeline. A row with no events says that recording
starts from now. Times are local clock times under `today`, `yesterday`
and dated rules, each day starting at 04:00AM local time as in the `T`
list, when the board carries prepared local labels for every
event shown; otherwise each line shows its age under elapsed-day rules
(`past 24 hours`, `2 days ago`). The `removal record` pane of `T` shows the
same summary (less the removal it already states) and timeline, wrapped to
the pane, for a removed row that has recorded events.

## Actions

### Several repositories

When the user config lists several repositories
([configuration.md](configuration.md#several-repositories-in-one-user-config)),
a bare `wt` shows them all on one board: the primary repository's rows and
sections, with every other repository's rows filed among them by their own
section names. Each repository keeps its own engine; the board is a client of
each and sends every request to the repository that owns the row. The rest
of this guide calls such a row a remote row and its repository its host.

- A row's details name its repository, and the attention feed prefixes the
  lines of another repository with its name.
- A section is one name across repositories: folding, renaming or dissolving
  it applies in every repository that has it. `J`/`K` moves a row among rows
  of its own repository, since each repository stores its own order.
- `c`, `C` and `S` act on the rows of every repository shown, each handled
  by its own.
- The manager (`m`, `M`), the `,` and `.` sessions, automations (`Q`, `A`)
  and `:` on a section header belong to the primary repository. `M` asks
  about the selected row only when it is one of the primary's, and `w` sets
  aside only the primary's rows.
- A repository whose service stops while the board is open keeps its last
  rows, marked unavailable in their details, and its keys answer with the
  reason; it returns by itself when the service does. One that could not be
  started when the board opened is named in the header (`relay unavailable`)
  and tried again, 5 seconds later and then at most a minute apart; a key
  that needs it answers with the reason, and its rows join when it answers.
- `wt --repo <name>` opens one repository's board alone.

### Worktrees and organization

The create prompt shows `New worktree name: ` before an empty editable field.
The name takes `wt new`'s flags: `--base <ref>`, `--attach` and `--any`.
`n` creates in the board's own repository and files the row in the Inbox;
`N` files it at the selected row. When the board shows several repositories
(below), `N` first asks which one, with a digit to pick each, and the prompt
then reads `New worktree in <repository>: `.
A failed create keeps the name and its host editable, with the error shown
in red above the prompt.
Submitting selects a pending row immediately. Inventory and metadata replace
that same row once creation finishes; progress stays until then. Its group
opens while the pending row remains selected. Navigating elsewhere prevents
the later creation result from changing selection.

Clean and delete use the host's existing GitHub data. They do not refetch PRs
when you press the key or confirm. A merged PR must match the current worktree
commit, or the checkout must hold only copies of the head it merged from
([owed.md](owed.md#what-holds-cleanup)). Local file changes, unpushed work, and checkout identity are checked
again before removal. When landing evidence comes only from Git ancestry,
WT still checks the published base. Missing evidence does not mean merged.

A status picked from the board keeps the row's merge gate and its `--until`
watch, as `wt status` does; only verified and dropped clear them, and a pick
that starts the work clears a start gate. Picking verified on a row that owes
checks closes the due ones and keeps the state while one remains.

Reordering moves the selected row, stack or folded section and shows at the
keypress. The cursor follows the row across sections on screen, never into a
hidden one. A row passes only neighbours of its own status, and one that
crosses a section edge enters first or last among the rows of its status.
Rows being removed and rows in the Landed block do not reorder. When the
stored order differs from the one on screen nothing is written and the reply
reads `Changed since you looked: …`.

The section picker is one list: the Inbox, the sections on the board in board
order with their sizes, then up to six hidden sections used in the last 30
days. A searched name that matches no entry offers to create that section.

`w` sets the selected row aside for later, with the rows stacked on it in
its section; on a folded section it takes every row. Rows set aside leave the
board and are listed by `W`, under the sections they are filed in, where `w`
brings one back to its place. The board's title counts them (`worktrees · 2 later (W)`) and says
nothing else about them; their own view's title says when one needs you
(`later · 2 · 1 needs you`).
Only the board reads the mark: the row stays filed, ordered and worked on as
it was, and `wt ls`, statuses, automations and agents see no difference. A
row filed in the same section afterwards has no mark, so it is on the board.
A row whose work lands is drawn in the Landed block whatever its mark, and a
restored worktree comes back without one. The later view lists and brings
back: filing, folding, reordering and creating stay on the board. A row of
another repository on the board is set aside by that repository; another
machine's row cannot be set aside. `v` on a row moves the rows stacked on it
that are set aside with it; `J`/`K` moves only what is on screen.

### Notes for the agent

`F` opens the selected row's notes: things you want its agent to know the
next time it works, without starting it or interrupting it now. `a` writes
one in the textarea along the bottom (the list stays in view above it), and
`d d` deletes the one under the cursor; with nothing waiting, `F` goes
straight to writing. The worktree pane says when notes wait.

Notes are handed to the agent with the next prompt its session gets, from
you, the manager, an automation or `wt agent send`, as background beside that
prompt, and they leave the inbox as they are handed over. wt cannot see
whether the agent read them: an emptied inbox means they were given to the
session. They go to a Claude Code session wt started in that checkout (the
first to get a prompt, when there are several); a session you started by
hand, a headless action run and an OpenCode session do not take them, so the
notes keep waiting. How they travel is in
[manager.md](manager.md#how-a-message-reaches-a-session).

Recording a fork base never rebases. A restack goes to the engine, which
fetches and then decides, and the row's `Action:` line and the feed say what
it did (`restacked 2 of 4 worktrees`, or `nothing to do, 4 worktrees already
on their base`). Restacking every idle stack is in
[stacked-prs.md](stacked-prs.md#restacking-idle-stacks).

### Worktree titles

wt never generates titles or summaries; a title is only ever set on purpose,
and the latest `wt status` note is the row's running summary. Each saved title
records its source, and a lower source never replaces a higher one:

| Source | Set by |
|---|---|
| `user` | `t`, or creating from the TUI. Final |
| `agent` | `wt new <words>`, `wt next --title`, or `wt title` from an agent. It may replace any title but a person's, as often as the outcome changes |
| `issue` | `wt new <ID>` with no title words: the tracker's title (`[issue_tracker] status_command`) |
| `fallback` | The same, when the tracker gave no title: the bare ID |

A creation from the TUI with a bare issue id does not wait for the tracker:
the row shows the id (`fallback`) and takes the tracker's title (`issue`) when
it arrives within a minute, unless the row was retitled meanwhile.

A worktree nobody titled (created from a branch or a one-word slug) shows its
PR title, then its first commit, then its slug. The details pane tags only a
person's title, `(user)`. Titles change only the display, never the branch or
directory.

Titles read in sentence case: `wt new fix calendar week` shows `Fix calendar
week`. Only a plain lowercase first word is capitalized, so `iOS` or `wt.toml`
stay as written, and a person's `t` rename is shown exactly as typed.
`wt next`
starts new work, so its title replaces any earlier one, even a person's.

Creation selects the row after it appears in the prepared board. A row still
being created can already be filed with `v`: it shows in the chosen section at
once and moves there as soon as it exists. Everything else that needs a
checkout waits, including `J`/`K`. Removal and
cleanup revalidate current hazards; unknown state does not authorize force
removal.

The `c` menu opens at once from the prepared background board. It does not wait
for Git, GitHub, or SSH. It also requests the same background refresh as `r`.
Every worktree takes one line: its marker glyph, its title as the board shows
it, and one reason, cut with `…` to the width. A summary line comes first
(`6 to remove · 14 kept: 5 still owed, 2 with changes, 1 in progress`, or
just `6 to remove · 14 kept` when that does not fit on a line), with a line
per host the board could not read. Candidates follow under `Remove` with
green trash glyphs, each with why removing it is safe (`PR #123 merged`,
`landed on main`, `in production`, `nothing to land`, `finishes a failed removal`); they are
never collapsed, because the confirmation shows everything it removes. Kept
worktrees follow, grouped by the reason that holds them first, each group
with its count: `Needs you` (its work is `needs-human`, the Landed
block's `needs you` count), `Still owed` (what is due first), `Local changes`, `Another
branch has a PR`, `Never landed · N · remove with d`, `Landing not proven`,
`In progress` (an operation, an agent or a read under way, which clears on
its own) and `Cannot be read` (the host, checkout or Git state, which needs
fixing). A kept row's reason wears its group heading's colour. A row whose checkout was on another branch with an open pull
request (or one GitHub has not answered for) is kept rather than offered:
removal refuses it, so confirming never sends a removal the host turns
down. Unpushed commits are left to the host: the board counts commits ahead
of the upstream, while removal forgives copies of pushed commits and the
base's own, so a candidate with commits only here is refused when it is
removed, and the board's count shows on kept rows as `N commits ahead of
upstream`. The `d` menu leaves both to the host, which lists them as
hazards. A group longer than six shows five rows and `+N more`.

A kept row's reason is short phrases, most blocking first, joined by commas:
`staging check due`, `production check after deploy`, `staging check at
12:30PM`, `step waiting on other work`, `2 files changed + 1 untracked`,
`rebase in progress`, `dropped (not on main)`, `PR #123 closed unmerged`,
`landing not proven`, `restacking`, `agent working`, `terminal attached`,
`agent state unknown`, `Git state unknown`, `host
unavailable`, `PR #45 open on other-branch`, `2 commits ahead of upstream`,
then `removal failed: <first line>` when an earlier removal failed. A gate
whose `--then` wake holds cleanup reads `wake waiting`. `wt clean` words
owed items, unlanded rows and candidates with the same phrase rules; its
other reasons keep removal's own words, in removal's order. Phrases that do
not fit are counted, as in `staging check due … +2`. `V` shows every kept
row with each reason in full beneath it, in the words below, leaving out a
reason its phrase already says in full, and `V` again collapses them.
Neither changes what `y` or `Enter` removes. The menu is sized to its
content: each row is named by the list's prefix, its glyph and its ID, the title
column fits most titles and cuts the longest, and on a
wide terminal the menu may pass the usual dialog width rather than cut
reasons.

**The menu keeps only rows you could be surprised to see kept**: a row whose
own work landed or ended with nothing to land, whose status is `dropped`, or
whose PR merged or closed, and that something still holds. In full (`V`), an owed item reads `<first line>
(<when>)`, one line per item (a check, a pending wake or a due step, never a
gate alone; the `d` menu and removal say `still owes: <first line> (<when>)`,
with `(+N more)` when it owes more), and the other reasons are `uncommitted changes`, `rebase or merge is in progress`,
`operation in progress`, `its agent is not idle (<why>)`, `a terminal is
attached to its agent session`, the unknowns (`checkout is unavailable`, `Git state
is unavailable`, `checkout changes are still loading`, `its agent state is
unknown`, `host is unavailable`). Cleanup waits for the row's agents: every
session closed or idle, with no terminal attached
([owed.md](owed.md#what-holds-cleanup)); removal checks again under its lock. A row whose work ended with nothing to land
([owed.md](owed.md#the-landed-block)) has nothing of its own to lose, so
cleanup takes it as a landed row: it is kept by what it still owes and
removed once it owes nothing, as `nothing to land` (the confirmation then
reads `Clean N finished worktrees?`); its removal still refuses
uncommitted files and any commit origin lacks. A branch that will never land is still never removed by
cleanup, because its commits exist nowhere else, and its reason says how to
remove it deliberately: `dropped, but its commits are not on <base>: remove
it with d`, or `its PR was closed unmerged, and its commits are not on
<base>: remove it with d`. A row whose PR merged but whose landing wt cannot
prove reads `landing of its own work is not proven`. Work that is simply
unfinished or not started (not landed, not dropped, no merged or closed PR,
or a status of working or needs-human) is not cleanup's business and is left
out of the menu entirely. `wt clean` lists the same rows for the same reasons. With no candidates the overlay
stays open, starts with `Nothing is ready to clean` and lists the kept rows,
if any.

While the menu is open the worktree list shows the same decision, so rows the
modal does not cover still read. Rows it will clean fill with green, and a
folded section holding one takes the same fill. A row the menu lists as kept
recedes to dim with only its title colored by why it stays: yellow when
something still holds the checkout (it still owes something, uncommitted
changes), the theme's info color (a muted purple, as review status uses) when
wt cannot tell yet (the host, checkout or Git state is unavailable, an
operation is in progress, changes are still loading), and
dim for `landing of its own work is not proven`. A row the menu leaves out wears no mark at
all and reads as it does on the board. The menu's reasons use the same colors.

Press `c` or `Esc` to close it. Reopen it to use newer
background results. Confirmation checks only the displayed candidate identities
against current landing evidence and removal hazards before queuing removal.

Remote worktree names have a server icon in salmon before the name. Rows
being removed use the dim foreground color for this icon.

### Pull requests

Merge-when-ready uses the PR's base branch to choose merge queue or classic
auto-merge. `a m` arms or disarms based on what the row shows, so a quick
second press cancels even before GitHub reports the arm. Pending-check retries
retain the expected head SHA. A second `a m` cancels an idle retry; an
uncertain external result (a timeout or interrupted request) is shown as
unconfirmed and never resent; arming again is refused until a read shows the PR
armed or the unconfirmed attempt expires.

### Sessions and actions

Each row has one session per harness. Its session palette acts on the row's
harness: attach or start it, switch the harness the row uses, start a fresh
conversation or go back to the one before it, switch
[full permissions](#full-permissions), close gracefully or kill. Nothing asks
for confirmation. The manager and the wt and dotfiles slots have palettes of
the same shape. Closing idle sessions in bulk is described
[below](#closing-idle-sessions).

#### Full permissions

`p` in a session palette (`P` on `M`) starts that target's agent sessions
without permission prompts: Claude Code with `--permission-mode
bypassPermissions`. The option reads `session: Full permissions`
while it is off and `session: Normal permissions` while it is on, and the
palette title and the row's session line in the details pane say `full
permissions` while it is on. OpenCode takes its permissions from its own
configuration, so its palette does not offer it.

The choice belongs to the session target (a worktree, or the manager, wt
or dotfiles slot), not to one process: wt records it with the target's
harness choice and applies it every time it starts or respawns that target's
Claude Code session (`F12`, the palette, a message or automation
that starts one, a dead pane started again, a fresh or back step). It
survives idle close, `wt claude stop`, a crash, a wt restart and a fresh
conversation, and is forgotten when the worktree is removed. A harness keeps
the mode it started in, so switching it on a live session ends that session
as `; n` does and starts it again on the same conversation in the new mode;
the board must still show the session that runs, or the request is refused
and nothing changes. On a target with no live session only the choice
changes and the next start uses it. The dotfiles slot starts in full
permissions when `[harness] dotfiles_session_full_permissions = true`, until
a person switches it off with `> p`; that choice is kept like any other. Claude Code may ask once per machine to
accept bypass mode, and managed settings can disable it.

#### Session colours

An agent session's glyph, in the list, the footer's slot sessions and the
details pane, takes one colour per state, the same for every harness except
the two that wear the harness's own pair: cyan (OpenCode green) while it works, on a turn, a command or a subagent; blue
while its harness compacts its conversation, whoever asked (Claude Code's
hooks and OpenCode report it), and while a close waits
for that compaction (`compacting, then closing`, then `closing after
compaction` until it closes; see [Compacting before a
close](#compacting-before-a-close)); purple when it needs you, at a question, an approval or a plan;
teal when its turn is over but it will wake by itself, with background work
running or a wake or loop scheduled; the harness's brand colour (Claude Code
orange) when it finished with nothing pending and it is your turn; yellow when
its last turn stopped on an error or a rate limit; a muted mauve-grey when wt
cannot say yet (it is starting, its state is not known, or its turn is over but it
may still have background work or a wake wt cannot see, such as a session
launched without wt's hooks); red when its process went away mid-turn and dim
when it is not running. A session that went away abnormally keeps its glyph in
the list: dim when tmux still holds its slot with a dead pane (it was killed
or crashed), red when it went away mid-turn; a slot that is simply gone (never
started, or closed with `C` or `; d`) draws nothing. The session hues are
tuned so that every two of them, with each harness's own pair, differ by at
least 25 (CIE76 on the theme's background), and the not-known mauve-grey is as
far from body and dim text, so one glyph's colour names its state and an
unknown one does not read as plain text. The help overlay (`?`)
shows the same legend. The details pane says
the specifics in words: `running Bash`, `compacting`, `waiting on an
approval: Write`, `finished · 1 background command · scheduled wake, next in
12m`, `stopped: rate limit · resumes in 40m`, `starting`, `state unknown:
launched without wt's hooks`, `finished · may have a scheduled wake (launched
without wt's hooks)`, and how old a reading is when it rests on a transcript
or a saved snapshot (`· as of 5m ago`). The session palette (`;`) names each
session's state in the same words, and a section header's notes (`V`) give a
row's agent the line `agent` when it waits on you, stopped on an error, or has
background or scheduled work.

#### Closing idle sessions

`C` closes agent sessions that only hold resources, typically on the
Landed block. Idle means the session finished its turn and nothing will start
another by itself (no background command or subagent still running, no
scheduled wake or loop), as the live process itself reports it now. A session
at a question, approval or plan prompt is mid-turn, so it is kept as `waiting
on a question`, `waiting on an approval`, `waiting on a plan approval` or
`waiting on a prompt`, and one whose last turn stopped on an error or a
rate limit is kept as `stopped on an error`. `S` uses the same evidence with
one difference: a turn that stopped on an error that ends it for good (an
authentication or billing failure, a model that was not found), with
nothing pending or queued, counts as over and lets its stack restack, while
`C` keeps that session so its error can be read. Any other error (a rate
limit, which continues by itself when it resets, a server error, one wt does
not know) may start the turn again, so both `C` and `S` keep that session
("may continue by itself after a rate limit"); wt does not know when. An attached
terminal keeps a session from `C` but does not block `S`.
Evidence comes only from the harness's own live status, never from a
transcript:

- **Claude Code**: the running process's registry entry, for the
  conversation the slot was launched on, says `idle` (finished); `waiting`
  (a question or approval) is kept. After `/clear` or `/resume` the
  process's current conversation decides, read the same way on the board
  and by the host: with wt's hooks it is kept as `background work not known
  yet` until its first turn stops, and without them it stays kept (crons
  from before the switch may survive it). While Claude Code switches
  conversations it stamps its registry `busy` with no prompt; that reads as
  starting, never as working. Text typed in its prompt box and not sent
  keeps it (`has an unsent draft`), read by wt's Claude Code mod as the
  host closes it. A mod that can read the box and does not answer keeps
  the session; one started before wt's mod could read it (or with mods
  refused) closes without this check, as before.
- **OpenCode**: no live status is used yet, so its sessions are always kept.

A session whose turn is over but whose pane still runs a command is kept
too, as `running <command>` (`running wt wait green --timeout 9m`): a
`wt wait` an agent started as a background command is how it waits to be
woken, and closing the session would kill it. Every window of the slot
counts: a command in a window you opened there keeps the session too. The host finds the agent in
its pane: Claude Code by the pid its registry entry names, OpenCode by its
program (`opencode`, or the script a `node` launcher runs). When
the pane or the agent is not found, the session is kept as `state unknown`.
Under the agent, every process counts as a command unless it is on an
explicit allowlist: `caffeinate`,
matched on the program and never on a word in its arguments; Git's file
watcher, which Claude Code keeps running under the agent (`git` whose
command line ends in `fsmonitor--daemon run`, and the shell it runs in,
whose command line names `git` and ends the same way); and the MCP
servers the harness's configuration starts, matched on their whole command
line (Claude Code's `~/.claude.json` and the checkout's `.mcp.json`; a
server added by a plugin counts as a command). Exited processes waiting to be
reaped are left out. Shells and
sandbox wrappers (`sandbox-exec`, `bwrap`) are
commands too, and the notice names the command inside them; a command a
shell replaced itself with is seen as itself. Only the host knows its
processes, so the board cannot see this; the host's recheck keeps the
session and names the command in the notice.

A Claude Code background agent (an Agent started in the background) runs
inside the Claude Code process, with no process of its own, and leaves the
registry idle. The host keeps the session as `a background agent is
running` while one of the conversation's agents has not been marked
finished (`subagents/agent-<id>.meta.json`) and its transcript was
written in the last 30 minutes. An unfinished agent silent for longer is
taken to belong to a process that has exited, so one that thinks for over
30 minutes without writing is not seen.

Claude Code's in-process scheduled work (`/loop`, a scheduled wakeup, a
session cron) has no process of its own. For the sessions wt launches, wt's
hooks record the background tasks and scheduled wakes Claude Code reports at
the end of each turn, so a session with one pending is kept as `has a
scheduled wake` or `running background work`. A session launched without
wt's hooks (started before them, or outside wt) counts as idle only when a
bounded read of its current conversation finds no scheduling call at all
(`CronCreate`, `ScheduleWakeup`, a `/loop`) since it began or since the
matching delete; any such call, or a conversation too large or unreadable to
check, keeps it as `may have a scheduled wake (launched without wt's hooks)`.
OpenCode has no scheduler of this kind.

Everything else is kept and listed as kept with why: a session that is
working, one waiting on a person (`waiting on an approval`, `a question`,
`a plan approval` or `a prompt`), one that stopped on an error,
one running background work (Claude Code's `shell` status means the turn is
over and a background command still runs; a foreground command such as `wt
wait` reads as working), one with a scheduled wake, one with a message queued,
one a terminal is attached to, one still starting, and one whose state is
unknown (no live status, or any ambiguity). Only worktree rows' agent sessions are listed;
the manager, wt and dotfiles slot sessions, shells, diff viewers
and dev servers are never closed.

`C` also asks for a fresh read of every session's state; the picker's
counts (`2 idle · 1 kept`) follow it while the picker is open. The
confirmation is built from the board when the scope is chosen and, like
every confirmation, never changes what it will do while it is open: a
session that turns busy after that stays listed under Close, and the
host's recheck keeps it and says so in the notice. `C C` takes the highlighted choice, the section under
the cursor at first; when the cursor has no section (a
board without sections) only the whole board is offered, and `C C` says so
instead of widening to it: press `a` for the board. The
confirmation says how many finished their turn, lists each session it closes, and lists each live
agent session it keeps with why. Rows whose sessions a host has not listed
yet are named and left out.

Each session closes as `; d` does, and its conversation stays, so F12 or
`;` Enter resumes it later. The commit names every session by its tmux id and
creation time, and the host that owns it checks again just before closing
it (a session now at a question or approval prompt is kept):

- **Claude Code**: under the slot's session lock, which its start and stop
  take, and only when no message is being delivered (the send lock that
  `wt send`, wakes and manager nudges hold is free); then its tmux session
  is ended.
- **OpenCode**: under the slot's start lock, and only when its send lock
  is free; then Ctrl+D twice. The close counts only once the pane has exited: one
  that ignores Ctrl+D (a draft in its composer, an open prompt) is reported
  as still running.
- Each waits at most 5 seconds for a start or stop of the slot to finish,
  and otherwise keeps the session as `it is starting or stopping`.
- Each lists the pane's processes just before closing and keeps a session
  that runs a command, as above.

A session replaced since, attached since, found in another kind than shown,
busy, or without live status is left running, and the notice says which and
why: one sentence per outcome, each leading with its count, naming the
first five sessions and counting the rest (`Closed 3 idle sessions.
Kept 7: a: why; b: why; +5 more`). Sessions on remote
rows are closed by their own host.

With [`[harness] close_idle_landed_after`](configuration.md#harness--coding-agent-default)
set (`"30m"`, say), wt also closes idle sessions on its own, on the Landed
block only. A session `C` would close there is closed once it has been seen
idle without a break for that long; any turn, a new process or conversation
in the slot, or a restart of wt starts the time again. It is left running
while an automation for its row is queued, settling, deferred or running,
while a wake on the row comes due within that time (a timed `wt wake`, a
watch waiting out its delay, a check put off to a time), and while
automations are paused (`A`, or `Ctrl+A` on the row). A wake that waits on
a condition alone does not keep it: that wake starts the session again when
it fires. The process that runs automations tries about once a minute,
through the same recheck as `C`, and records each close in the app log
(`closed the Claude Code session after 30m idle in Landed`). A session the
recheck keeps is tried again the next minute.

##### Compacting before a close

Claude Code compacts a conversation left idle for about 54 minutes, while
its prompt cache (one hour) is still warm, so a later resume sends only the
summary. Only a live process does that: a session closed sooner is resumed
whole and uncached, and that one request can cost more than the work that
wakes it. So when an idle close finds a Claude Code conversation worth it, wt
asks the session to compact first (`/compact` through wt's mod, with no
instructions: `m` has the summary state today's date, and a session closed
or left idle may next be used days later, when that date would read as the
present), and closes it once the compaction has finished.
Worth it means all of these; any other close is immediate:

- [`[harness] compact_before_close`](configuration.md#harness--coding-agent-default)
  is on (the default).
- The session was launched with wt's hooks, which report when a compaction
  starts and ends.
- It is idle by the rule above.
- Its last reply put at least as many tokens in context as Claude Code
  compacts an idle session from: `CLAUDE_CODE_IDLE_COMPACT_MIN_TOKENS` in
  Claude Code's settings or wt's environment, at least 100K, 200K when
  unset. Below 100K, compacting costs more than the resume it saves unless
  the session is resumed more than about 29% of the time (16% at 150K);
  about 72% of the sessions wt closed on its own were resumed.
- Its last reply is less than 50 minutes old. A cold cache makes the
  compaction itself a full-price read of the conversation.
- Nothing compacted it since its last reply (Claude Code's own idle
  compaction, a person, or wt).

OpenCode is never asked. `C`, `; d` on an idle session and
the Landed close above all go through this; `; d` on a session that is not
idle stops it at once as before, and `; d` again on a session waiting for
its compaction closes it at once. Removal, cleanup and
`restart_idle_on_update` never compact, and no wt command line stops a
session. `restart_idle_on_update` instead leaves a session alone while
Claude Code may still compact it while idle (the hour after its last reply,
at least that idle threshold, not compacted since, and `idleCompaction`
not turned off), because a restarted session
loses that compaction. The notice says what waits: `Compacting 2 sessions before closing
them. Closed 3 idle sessions`, or for `; d` `Compacting the Claude Code
session before closing it. ; d again closes it now`.

A session that stays open is asked the same way (the manager's is also told
what to preserve and to reload its playbook), by the same test of worth,
once its last reply is 40 minutes old
([`[harness] compact_idle`](configuration.md#harness--coding-agent-default),
on by default): any row's, the manager's, `wt`'s and `dotfiles`', with a
terminal attached or not. Claude Code's own idle compaction leaves some
sessions out, and one it left out sends its whole conversation uncached with
its next message. The activity feed says `asked Claude Code to compact the
idle conversation (212K tokens, last ran 43m ago)`.

While it waits, the session reads `compacting, then closing`, then `closing
after compaction` until it closes. `C` keeps it (`closing after
compaction`), and the Landed close and `restart_idle_on_update` leave it
alone. The host that asked reads the session every 2 seconds and, once the
hooks report the compaction finished and the process idle, closes it through
the same recheck as `C`. Anything else leaves it open, takes the close back
and says why in the app log: a terminal attached, a message delivered
or queued, a new turn (also one that ran and finished right after the
compaction), another conversation, a compaction that did not start
within a minute or stopped without finishing, a session still working 30
seconds after its compaction, or a compaction still running after 10
minutes (wt never ends a session mid-compaction). A close that finishes is
an activity line too (`closed the Claude Code session after compacting it`;
on the Landed block `closed the Claude Code session after 30m idle in
Landed, compacted first`). The wait lives in the process that asked: the
wt service, a board running the engine itself with the service off, or for a
remote host's session the `wt _host` process of that connection. The mark
(a tmux option on the session) names that process's lock; once it ends (a
service restart, in place or not, a board quitting, a dropped SSH
connection) the mark counts for nothing at once: the session stays open,
compacted, and `C` offers it again and closes it without compacting. A
terminal attached to it likewise shows it as it is, not as closing. Every idle close
writes one `idle close` line to the service log with its decision, and for
Claude Code the context size and the cache's age.

Each worktree (and each special slot) has one session per harness. F12
enters the session of the row's harness: a configured pin, else the harness
last used there, else a live one, else the primary. Shift+Tab changes the
primary, which only rows with no harness used yet follow. `; Tab` switches
a row's harness, and the palettes of `<` `>` and `M` switch their
slot's. A configured `harness.wt_session` still selects the `wt` special slot.
`n` in a session palette ends the slot's process as `; d` does and starts the
slot on a new conversation; `r` returns it to the conversation it held before
(one level: a second `r` swaps back). A Claude Code slot keeps the new
conversation across restarts and F12. OpenCode starts without
resuming, and its `r` resumes the conversation that was live at `n`
(with none live then, there is nothing to go back to and `r` changes nothing). A
message sent during the swap waits for it and reaches the new process. A slot
started, replaced or ended since the palette was drawn is left alone, and the
notice says so.
A Claude slot whose process died (killed, crashed) is started again by F12 in
one press, in its own pane: a window you opened in the slot keeps running,
and the conversation is resumed when it exists (`--resume`), started when it
does not (`--session-id`). The dead pane's error output is not kept on screen;
it is in `<cache>/sessions/<slot>.err`. `Enter` on a dead pane's crash screen
retries the same way. A slot whose every pane is dead is not live for the
board, `C`, `S`, `wt fleet` or `wt agent ls`. A slot whose Claude died while a
window you opened keeps its tmux session reads `not running` at once (from the
registry entry or hook record the dead process left). A slot killed before its
first prompt starts again on the same conversation id, which Claude Code
accepts while no transcript exists. A conversation resumed in a new process
reads as having nothing pending when its last turn's stop was recorded and the
checkout keeps no durable scheduled tasks: background work and session crons
end with the process that made them. The attention line `Terminal command
failed.` leaves the feed once that pane runs again or is gone.

While session entry waits for a host, `Esc` cancels that connection attempt.
Navigation or another session request also cancels the wait. A cancelled remote
connection does not block entry to a local session.

When a matching remote build is unavailable, session entry stops without waiting
for the connection timeout. A “Cannot open remote session” dialog offers
Copy details (`c`) and Dismiss (Enter or Esc). Dismiss returns control to the
board. The copied details include the local build, remote platform, and release
lookup error, including GitHub 404 when that is the cause.

Every menu opens at the keypress, from the board on screen, for local and
remote rows: status `u`, fork base `b`, section move, sessions
`;`, start agent Shift+F12, stop a terminal Shift+F10/F11 (including one kept
after its process exited), close idle sessions `C`, GitHub `e`/`E`,
history restore, hard refresh, create (on this machine, a chosen host or
a remote row's host), removal `d`, cleanup `c`, and the action palettes (`a`,
`M`, `<` `>`). An open menu updates as newer data
arrives and keeps the highlighted choice. If the highlighted choice
disappears, the cursor stays in place, a notice names it, and the next key is
ignored unless it moves the cursor or cancels. If what the menu showed changed
before the host applied the choice (a PR moved, a session was replaced, an
agent set a status), nothing is written: the menu reopens with the current
data and the toast says what changed. An open confirmation never changes
what it will do: when its subject changes on the board (another run in the
slot, another pull request or checkout), it stays as shown and the host
refuses it. A "Stop …?" confirmation whose run ends while it is open reads
`<name> has finished`, its hint reads `enter / esc close`, and any answer key
only closes it.

A key whose menu the board cannot build answers at once in the footer
instead of opening one. `e`, `E` or `f` on a row with no shown pull
request reads `GitHub data is unavailable: <error>` when the row's GitHub
read failed, `no PR for this branch` when the read covered the branch, and
`GitHub data is still loading for this branch` otherwise. With
`WT_GITHUB=off` these keys, and every pull-request entry of a palette, read
`GitHub is switched off by WT_GITHUB=off` and nothing is asked or waited for. A remote row reads
`session list not loaded yet` before its host's lists arrive, and `session
list unknown: <error>` while that host is disconnected. An answer about
data that is unavailable or still loading also asks the sources of that
data to read again (GitHub for a PR menu, the session lists for a session
menu), not every source. `c` asks GitHub and the origin to read again as
the review opens: a landing is proven by the merged PR or by the merge commit
in the fetched base. It reads no checkout's status; those stay current
through the watcher. `no PR for this branch` asks its host to read that one branch from
GitHub: a pull request opened since the last read is absent only until the
next one.

Two keys fetch content only a host has: failed checks `f` and dev logs
`a l`. The overlay opens at the keypress reading `loading…` (`loading… 7s`
once three seconds have passed), its hint line names the keys that close it
(`esc / q / f`), and the reply fills it. While it loads, every key belongs to the overlay: Esc, `q`, Ctrl+C
or the overlay's own key (`f`, `l`) closes it and cancels the fetch, and
nothing else typed is kept or replayed. `f` answers at once, with no fetch,
when the board shows no failing check (`no failing checks`), no pull
request, or one that is not open.

In an action palette, choosing an unavailable entry says why in the footer
and keeps the palette open. An entry that needs a pull request, chosen before
GitHub has confirmed the row's branch, waits in the open palette marked
`waiting for GitHub… Esc cancels`, for up to 12 seconds, and the footer reads
`<name>: waiting for GitHub to confirm <branch>… Esc cancels`. Closing the palette
or any later key that does something ends the wait. When GitHub confirms, a
command runs; an entry whose next step is a prompt stays highlighted and the
footer reads `<name>: GitHub confirmed; Enter continues`, so no prompt opens
without a key. An entry for a pull request the board does not show yet reads
`<name>: the board does not show its pull request yet`. Recent values in an
argument picker for a remote row arrive with that host's live data; before
that the prompt is a plain text field.

A key pressed while 64 requests already wait for the host is refused with
`actions are busy; try again when one finishes`, and shows no change. A
follow-up wt queued for itself waits for room, and is dropped with `a queued
action was not sent: actions were busy` once another key has acted.
Host replies are still applied while a session holds the terminal, so a
worktree created just before entering a session starts its checkout without
waiting for you to come back.

The session palette runs on the selected host. A running OpenCode slot whose conversation ID cannot be proven is still that harness's
session: Enter reconnects to that exact terminal. Live selections capture the
tmux session ID and creation time. If the session changes or ends,
attachment and stop actions refuse the stale selection and ask you to reopen
the palette.

While attached to a worktree session, F10 opens its shell, F11 opens its diff,
and F12 returns to its agent. Press the key for the current session to return
to the board. Switching between sessions does not require a board visit.
Special slots such as the manager retain their board-return behavior. `/compact`
is available in harness command palettes that support it. Manager and special
session controls remain reachable by these keys. The footer shows live
special-session state and manager context usage when those facts are available.
If a terminal command fails, its output remains visible instead of ejecting you
to the board. Press Enter to retry that command, or press the current session's
function key to return to wt. Commands
that exit successfully close normally.

### Automations and output

The automations overlay (`Q`) shows running and queued fires, with when each runs,
and the last ten recorded fires, watch deliveries included. `A` there pauses
or resumes all automations and `c` clears the queue. Its first line
reads `off` when the process that runs the engine started with
`WT_AUTOMATIONS=off`.

### Performance and errors

`wt perf` prints the same snapshot as the performance view.
Command and source failures remain visible in the footer, source state, or
activity/attention feed. The native TUI does not provide a full-screen
uncaught-error recovery overlay.

### What's new

The first time the wt service runs a newer release than it last ran for the
repository, it adds one line to attention: the new version, its title and,
when several releases came at once, how many. It says nothing on a first run
or after a rollback, and the line clears like any other. The What's new
overlay is the release history from `releases.toml`, built into the binary
and read without the service: the running release in full, the four before it
lighter, and every earlier one on a line of its own. Releases newer than the
version the last update came from carry a green bar in the gutter, and the
bar stays until the next update rather than clearing when the overlay is
opened.

## Picker and text input

The performance view and log overlays (such as dev-server logs) share
one scroll keymap: `j`/`k`, arrows, and `Ctrl+E`/`Ctrl+Y` move three lines;
`PgUp`/`PgDn` and `Ctrl+U`/`Ctrl+D` move half a page; `g`/`G` or `Home`/`End`
jump to the edges; `/` searches logs (below). `Esc`, `q`, and `Ctrl+C` close them and help, and so does the
overlay's own key: `?` for help, `P` for the performance view, `f` for failed
checks, `l` for dev logs. Each overlay's hint line names its keys, key
before verb, in one order: moving, quick picks, the main action, then the
keys that close or cancel, ending with the overlay's own key (`esc / q / P
close`). The footer's text prompts use the same chips (`enter submit · esc
cancel`). Return is spelled `enter` there, as Escape is `esc`, so no key
depends on a symbol the terminal font may lack.

Every list-like layer (pickers, palettes, the section picker,
confirmations, the yank menu, help) shares one keymap: `j`/`k`, arrows and
`Ctrl+N`/`Ctrl+P` move one entry; `PgUp`/`PgDn` and `Ctrl+D`/`Ctrl+U` move
five; `g`/`G` and `Home`/`End` jump to the edges. `Enter`
confirms; `Esc`, `q`, and `Ctrl+C` cancel, and confirmations also cancel with
`n` or their opening key. `Space` never confirms. Repeating the opening key
confirms the current selection. Digits `1`-`9` pick list entries, such as sessions, saved values,
statuses, bases, and harnesses, but not palette rows,
which use their letters. No entry's own letter is `j`, `k`, `G`, `q` or `/`,
and only the action and session palettes use `g`: there it is continue work,
and a palette acts on its letters before moving. `Esc` or `Backspace` on an empty sub-prompt,
such as a session name, returns to its picker. Text fields support cursor movement, word movement
(`Alt+B`/`Alt+F`, `Ctrl`/`Alt` with the arrows), Unicode-safe deletion,
`Ctrl+W` and `Alt+Backspace` to delete the word before the cursor, `Alt+D`
the word after it, and `Ctrl+U`/`Ctrl+K` to clear to the start/end.

`/` starts a search in every picker and palette, in help and in log
overlays. Each of them keeps its search input on the top line at all times,
drawn by one shared helper: a dim `/ to search` while nothing is typed, the
accent `/` and a caret while typing, and the kept filter after `Enter`. The
list below never moves when `/` is pressed, and the bottom hints leave `/`
to the input and name only the search's own keys while typing. While
searching, typed characters go to the query (so `j`, `k` and `q` type),
and the arrows, page keys and `Ctrl+N`/`Ctrl+P` move through what matches.
`Enter` chooses the highlighted match in a picker and runs it in help; in
logs it stops typing and keeps the filter, which `j`/`k` then scroll. `Esc`
(or `Backspace` on an empty query) leaves the search and clears it, and a
second `Esc` closes; `Ctrl+C` closes from inside a search. Pasting into a
picker starts its search with the pasted text. Confirmations, the yank menu, the
timeline, the automations overlay, the performance view and the cleanup
review do not search, and show no input.

`/` on the board jumps to a row. The query takes the footer (`find:`, with
`enter go · esc cancel`), and as it changes the cursor moves to the first
row on screen whose ID, slug, title or branch contains it, in any case. The
arrows and `Ctrl+N`/`Ctrl+P` go to the next and previous match, wrapping.
A match inside a folded section lands on that section's header; the search
never folds or unfolds anything. With no match the cursor stays and the
footer says `no match`. `Enter` keeps the cursor where it is, `Ctrl+C`
closes there too, and `Esc` (or `Backspace` on an empty query) puts it back
where the search began. It only moves the cursor, so it never asks a host.

Help (`?`) has a cursor on its entries, moved by the list keymap above and
kept on screen as it moves; headings and blank lines are not stops. `Enter`
runs the entry under it: help closes and the entry's key or key sequence is
typed on the board, so help is also the place to find a rare action by name
and run it (`?`, `/merge`, `Enter`). The query matches the drawn key and
meaning and the hidden search words, and the cursor starts on the first
match. Only board-level entries run (navigation, worktree, pull request,
sessions, organize, automations, manager and global keys); their key column
is in the accent, and the rest (keys inside menus and sub-views, notation,
mouse, flags) are quieter and ignore `Enter`. A line that names several keys
with one meaning each (`i / I`) takes one stop per key, the key `Enter`
types underlined; a line whose keys cannot be typed as one sequence (`j / k,
arrows`, `a <letter>`, `M d t o n a s`) does not run. A prefix key that
opens nothing (`a` on a board with no actions) ends the run there, so the
second key never acts on the board.

`:` runs wt's own CLI from the board, as `wt doctor` or `wt ls` would run in
a shell. The command takes the footer (`:`, a leading `wt` optional) and is
split into words the way a shell splits them, with quotes but no pipes,
globs or variables, because no shell runs it. It runs in the selected row's
checkout, or in the main clone on a section header or a remote row, with the
configuration the board uses, no terminal, colour off, and a 60 second limit
after which it is killed and the panel says so. `Up`/`Down` and
`Ctrl+P`/`Ctrl+N` walk the commands run from this board, newest first, and
return to the half-typed line; the history lasts as long as the board.
The output, stdout and stderr in the order they came, takes the footer's
place in a read-only panel like the textarea, up to half the screen, titled
with the command, its exit status and how long it took. It scrolls with the
log keys, `y` copies all of it, `:` starts another command, and `Esc`,
`q` or `Enter` close it; closing it while the command runs stops the
command. When a command finishes, every source reads again, as after a
write.

The textarea and the output panel grow from the bottom edge over the panes'
last rows. The panes keep their size, so nothing above moves when one
opens, grows or closes.

Free text that may run long opens in a textarea that takes the footer's
place and grows with its text to a third of the screen, then scrolls: the
custom prompt (`a c`, `; c`, and the slot and manager palettes' `c`), an
action's extra instructions, the steps a `u` ready-with-check pick asks
for, and the `u m` status note. Names, issue ids, action values and the
`n` create line stay one footer line. Text wraps at spaces; `Up`/`Down`
move by the rows on screen and keep their column, `Home`/`End` and
`Ctrl+A`/`Ctrl+E` go to the line's start and end, `Ctrl+Home`/`Ctrl+End` to
the text's, and `Ctrl+U`/`Ctrl+K` at a line's edge join it to its neighbour.
`Enter` submits; `Shift+Enter`, `Alt+Enter` or `Ctrl+J` start a new line, and
pasted line breaks are kept. The status note is one line wherever it is
shown, so there a new line key does nothing and a pasted break becomes a
space. `Backspace` on an empty textarea does nothing rather than closing it.
Leaving a draft of 20 or more non-space characters, or of more than one
line, takes two presses: the first `Esc` (or `Ctrl+C`) turns the hint row
into `discard draft? esc again discards · any other key keeps editing`, a
second one discards it, and any other key takes the question back and does
what it does. A shorter draft closes at once.

## Mouse

The wheel scrolls the pane under the pointer. Over the list it scrolls the
viewport without moving the cursor; the next cursor move, or any key that acts
on the selection or opens a menu, scrolls back to it.
Dragging selects text within one pane and copies it to the clipboard on
release.
A click on a link in the details pane (an underlined web address, the change
guide) opens it in the browser through the host, like `p` or `z`; a drag
that starts on a link selects text instead. Over a link the pointer becomes a
pointing hand where the terminal supports OSC 22 (Ghostty, kitty), and links
are also written as OSC 8 hyperlinks for terminals that open them with the
mouse released (in Ghostty, Cmd+Shift+click while wt holds the mouse).
Nothing is a link while a menu or overlay is open.

## Deliberate behaviors

Several behaviors are intentional rather than incidental:

- The dirty badge stays on landed rows. Cleanup would discard those files,
  so the hazard stays visible until the row is removed.
- Folded section headers show a count per work state beside the row count,
  so a folded group still says what needs attention.
- Landed rows take their title from the landing commit when no title was
  set, rather than repeating the branch name.
- Modals use rounded borders and pane titles are dim, so the focused modal
  stands apart from the panes behind it.
- The perf overlay leads with a verdict on whether wt is the load, then
  meters, a per-category breakdown, and the heaviest processes inside and
  outside wt's process tree.
- Help adds selection, sync notation, and create-prompt flag sections, and
  its search finds keys by their aliases (`/rebase` finds `R` and `b`) and by
  words kept beside each entry that it does not draw (`/cleanup` finds `c`,
  `d` and `C`).
- The create prompt reads `New worktree name:` rather than `new:`, so an
  empty field says what it expects.
- A key with nothing to act on, such as `e` without a PR, shows a yellow
  toast and is not recorded as a failed action on the attention feed.
- Remove confirmation revalidates hazards before removal, and `f` keeps its
  log overlay.
- `Space` jumps through a broader attention set (status, checks, review,
  failed action) and toasts when nothing needs you.
- Errors appear on
  the attention feed rather than in a dedicated error overlay, and `F12` on
  a remote row does not queue an attach.
- The work-status header draws the risk as its shield and word in the risk
  colour (`⛉ low`), as the feed does, rather than by the state, so a high-risk `ready`
  never reads green.
- A landed row's git line names the base as the branch line does
  (`merged into main`) rather than always saying `origin/main`.
- The git line leaves out a sync group it has no counts for (a branch with
  no upstream, a base not read yet) instead of drawing an empty pair of brackets.

Session ops (`; n`, `; r`, `; p`, `; d`, `; x`) act immediately, without
confirmation (`; d` on an idle Claude Code session worth it closes it after
its [compaction](#compacting-before-a-close)).

The session palette is built from the board: the live tmux slots and the
harness each target uses. Opening it sends a background read, so sessions
that started meanwhile join the open palette without a loading row. A slot or
manager palette opened before its sessions are read lists its actions and one
`session` row that says so. Old conversations are no longer listed; `r`
returns to the one before the last fresh start. Every op sends what the
palette showed: the live session's tmux identity, or, when the harness's
session is not running, the live slots shown beside it, so a session that
started since is not duplicated and the palette reopens instead. `Tab`
shows the new harness at once and the host records it. Shift+F10 and Shift+F11 confirm from the board for local and remote
rows, including a terminal kept after its process exited (`Its process has
exited; closing it discards the output kept for inspection.`). The stop
names the terminal the board showed by its tmux id and creation time; a
terminal replaced since is not stopped, and the confirmation reopens.

The `d` delete menu opens from cached worktree data, including dirty and remote
rows. It shows current cached warnings: changed and untracked files, and
commits ahead of the upstream, or ahead of the base when the branch has no
upstream and has not landed (what removal counts as unpushed). After
confirmation, the host checks
identity and removal hazards. Any hazards require a fresh
confirmation before removal. That confirmation waits until any open menu,
overlay or prompt closes. A missing HEAD shows an information menu only.
