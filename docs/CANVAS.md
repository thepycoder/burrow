# The map

**Off by default since 2026-12-24:** the navigator (docs/NAVIGATOR.md) took its place. Build it with `--features canvas`.

A second window beside a Burrow window that shows every topic, session and branch on one zoomable canvas. It is meant for a second screen; with one screen, use the left bar. The map is read-only: you look and click there, and work in the Burrow window.

Agreed in a grilling session on 2026-12-23. The earlier canvas idea of 2026-12-17 became topics and the overview instead.

## Where the code lives

- `crates/burrow-canvas`: the window, the layout and the view. It builds in burrow-ui's workspace (Rune pins the toolchain there).
- burrow-ui pulls it in through the feature `canvas`, which is on by default. `cargo build --no-default-features` leaves it out. The glue is `src/map.rs`, one line in `poll`, one in `main.rs` and the Map button in the left bar.
- The gists live in the daemon (`crates/burrowd/src/gist.rs`), so the left bar can use them later.
- The phone and the web client don't show the map; they ignore `gists` events.

## The window

- The Map button in the left bar opens it, tied to that Burrow window and its profile. It closes with that window. Closing the map only hides it.
- Clicking a card opens that thread in the Burrow window and gives that window the focus, so you can type straight away.
- Wayland doesn't let apps place their windows. To keep the map on the second screen, add a KDE window rule for the title "Burrow map".

## What it shows

- One card per thread: the root sessions and their branches, also "continued with another agent". Subagents and background tasks get no card.
- A thread appears after its first answer, by which time it is filed. Imported and archived sessions are left out.
- A root card shows its title and gist. A branch card shows the passage it was forked from (or its name, if you named it) and its gist.
- Colours, badges and brightness are the left bar's: hot topics full, earlier dimmed, quiet ones grey, loose sessions faded.
- A waiting card shows Allow and Deny. Everything else is done in the thread.

## Gists

At most 8 words: a few keywords and where the thread stands ("done: …", "waiting: …", "open: …", "failed: …"). The thread's own agent writes them with its small model, the same way as topic statuses, and under the same reading rule (docs/PROFILES.md).

- Only while a map is open (`WatchGists`), and only for threads active in the last 14 days.
- A thread gets a new gist when it changed since the last one, at most 12 per 5 seconds. The first time the map opens there are many to write.
- Kept in the table `thread_gist`.

## Layout

Zones (the default; the Zones button switches back to clouds):

- Every tree on one plane. Running or waiting trees sit in the middle, then the rest outward by when they were made, newest nearest. New trees push older ones out.
- Each topic owns a wedge of directions, as wide as its share of the threads, so a topic is a thin tip near the middle (its recent work) widening outward into its older bulk: a star.
- A drawn line in the topic's colour goes round its cards; far-apart trees of a topic are joined by thin links so it stays one shape. The name sits past the topic's outer end.
- Running and waiting cards glow and are drawn at full strength whatever their topic's shade.
- Nothing is kept for zones in `canvas.json` but the choice itself.

Clouds:

- Topics are clouds without frames. Each topic has a fixed direction from the middle, chosen once (the golden angle times its number).
- New topics appear in the middle and push older ones outward along their own direction, so a topic never changes direction. Trees inside a cloud follow the same rule; a branch sits below its parent.
- Positions are not dragged and there are no physics. The numbers that fix them live in `canvas.json` in Burrow's data folder, not in the database. The zoom and view are kept there too.
- A tree filed under another topic moves to that cloud once.

## Zoom

- Far out: topic names, badges, ages and a dot per tree.
- Nearer: under each topic's name, up to three bullets: the gists of its liveliest threads (waiting or open before done, newest first), one line each; the cards as blocks. The name and bullets sit above the cards and never cover them.
- Close: the cards' text, and only the topic's name (the cards carry their own gists).
- Clicking a topic name zooms in on it. The wheel (or two-finger scroll) zooms about the pointer, as do the − / + buttons; All shows everything. Dragging pans, also with the middle button (which works over cards too). Pinch zoom only works on macOS in Rune.

## Controls

- Ctrl+F opens a search bar that matches what the left bar's search finds, live. Enter moves to the first match and opens it.
- Follow (on by default) moves the map to the thread you open in Burrow, but only when it is off screen.
- Right-clicking a card files its whole tree: the topics (hot first), "No topic" or "New topic…".

## Later, maybe

- Placing similar topics near each other.
- Gists in the left bar.
- A filter field in the right-click menu.
