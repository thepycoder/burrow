# Rune notes for the Burrow UI

A study of Rune written for whoever builds `crates/burrow-ui`. It was checked against source at **anomalyco/rune `7515dc3932a810ffd8f5621b499ec7f6f3ba247c`** (dev branch, 2026-12-01).

- Paths are relative to a Rune checkout (`rune/`) or an anomalyco/opencode-rune checkout (`ocr/`, at `bb2190a0…`).
- opencode-rune pins an older Rune rev, `1f3a9630…`.
- Clone both next to this repo before starting UI work. `path:line` references may drift after the pinned rev.

## 0. Summary

**Dependency.** Depend on `rune` and `rune-kit` (feature `markdown`, optionally `math`) as git dependencies pinned to one dev rev. Copy Rune's **9** `[patch.crates-io]` entries into Burrow's root `Cargo.toml`.

**Async.** Rune has no async runtime and no tokio, HTTP or WebSocket code. Run the network on your own thread or task, then push results with `AppHandle::update(|s, tx| …)` or with `Waker` plus `poll`.

**Markdown fits most of Burrow.** It gives:
- selection across blocks;
- per-highlight styles keyed by **source byte ranges**;
- a floating-button pattern via `Cx::selection_rects`;
- streaming;
- syntax colour, tables and math.

**Two gaps Burrow must build itself:**
1. **Selection → source offsets.** Rune reports a selection per rendered text element, as byte ranges of that element's content, not of the Markdown source. A recipe using only public APIs is in §3.5. This is the main technical risk of M0.
2. **Highlight click and pulse.** Highlights are paint-only: there is no click handler and no animated colour, so hit-test and pulse yourself (§3.6).

## 1. App skeleton

**Toolchain.** `rune/rust-toolchain.toml` pins `channel = "1.99.1"` with clippy, rustfmt and target `wasm32-unknown-unknown`. Use the same pin for `burrow-ui`. The workspace currently builds on 1.97, so rustup will fetch 1.99.1.

**Cargo.toml.** The pattern comes from `rune/README.md` "Add it" and `rune/crates/rune/README.md` §"Depending on Rune".

```toml
[dependencies]
rune     = { git = "https://github.com/anomalyco/rune", rev = "7515dc3932a810ffd8f5621b499ec7f6f3ba247c" }
rune-kit = { git = "https://github.com/anomalyco/rune", rev = "7515dc39…", features = ["markdown"] } # + "math"
# optional theme: rune-theme-opencode = { git = …, rev = … }   (crate at themes/opencode)

[patch.crates-io]   # same URL + rev on every line; Cargo doesn't inherit patches
wgpu-hal = { git = "https://github.com/anomalyco/rune", rev = "7515dc39…" }
naga = {…}  winit = {…}  sctk-adwaita = {…}  parley_engine = {…}
accesskit_windows = {…}  accesskit_macos = {…}  accesskit_atspi_common = {…}  accesskit_unix = {…}
```

- At this rev the root `rune/Cargo.toml` (lines 117–202) patches 9 crates, including `accesskit_unix`. The README snippet lists only 8.
- `winit` and `sctk-adwaita` must be patched together.
- To check pins, run `rune check` (`rune/crates/rune-cli`) or `scripts/check_rune_pins.py`.
- `rune new <name>` scaffolds a pinned app.

**Features.**
- `rune` defaults: accessibility, dbus, embedded-fonts, hunspell, metal-backend, ogg-audio, png, svg, wayland-csd-title.
- Debug builds always include the headless CLI tooling. Release builds need `features = ["tooling"]`.
- `rune-kit` defaults to `["syntax"]`. `markdown` adds pulldown-cmark 0.13. `mermaid` and `math` are optional.

**Linux system dependencies.**
- Build: `libxkbcommon-dev libwayland-dev`.
- Windowed runtime: `libxkbcommon-x11-0`.
- GPU-less machines: `mesa-vulkan-drivers` with `VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json` (lavapipe).
- Visible windows fall back to the built-in `CpuPainter` when no Vulkan driver exists.
- fontconfig is loaded at runtime.

**Entry point.**
- `AppSpec<S>` (`rune/crates/rune/src/tooling.rs:17`): `AppSpec::new(title, size, init: fn()->S, view: fn(&S,&mut Cx<S>)->El)`.
  - Optional fields: `setup: Option<fn(&mut S, Waker)>`, `poll: Option<fn(&mut S, f64, &mut Tx)->bool>`, `on_key`, `scenes`, `fonts`, `families`.
- `rune::run(spec)` opens one window.
- For a longer-lived app: `rune::App::new(spec)`, then `.init(closure)`, `.on_ready(|w| …)` and `.run()`.
- `App::handle()` returns an `AppHandle<S>`, which is Clone + Send + Sync.

**State model** (`rune/ARCHITECTURE.md`):
- There is one state struct `S` on one thread. `view` is a pure function of `&S` that returns an `El` tree.
- Handlers `.on_press(|s: &mut S| …)` and `.on_press_tx(|s, tx| …)` run between frames. The view then re-runs and is diffed by `.key(..)`.
- `Tx` is the effects channel: `scroll_to`, `wake_after`, `instant`, `live_only`, `copy`, …
- Fine-grained invalidation: `rune::memo(id, version, || el)` and `Tracked<T>` + `region`.
- House rule: any behaviour with modes or phases is an explicit `enum State` plus `fn step(..) -> Effects` (`rune::machine`).

**Pushing events from a background task.** There are two patterns.

```rust
// A) Waker + poll (opencode-rune: ocr/apps/desktop/src/tick.rs)
fn setup(s: &mut State, wake: rune::Waker) {          // Waker = Arc<dyn Fn()+Send+Sync>
    let (tx, rx) = std::sync::mpsc::channel(); s.inbox = Some(rx);
    spawn_ws_thread(tx, wake);                         // thread: tx.send(ev); wake();
}
fn poll(s: &mut State, _now: f64, tx: &mut rune::Tx) -> bool {
    let evs: Vec<_> = s.inbox.as_ref().map(|r| r.try_iter().collect()).unwrap_or_default();
    for e in &evs { s.apply(e, tx) }  !evs.is_empty()  // true ONLY if visible state changed
}
// B) AppHandle from any thread/task (works on web too)
let app = rune::App::new(spec); let h = app.handle();
std::thread::spawn(move || /* tokio rt here */ h.update(|s, tx| s.apply(ev, tx)));
app.run();
```

**Burrow mapping.** `burrow_client::Model::apply(ServerMsg)` is the reducer. Call it from pattern A's `poll` or pattern B's `update`. The view reads `Model` and `burrow_client::view::*`.

## 2. Async and networking

- **Rune's own primitives.** `rune::task::spawn(name, FnOnce + Send)` runs on a shared pool. `task::serve(name, rx, each)` drains a channel on a dedicated thread. `rune::Latest` handles latest-wins requests.
- **tokio is fine natively.** Run a tokio runtime on your own thread and call `AppHandle::update` from its tasks.
- **How opencode-rune talks to its server.**
  - Blocking `ureq` 3 for requests.
  - SSE on a dedicated thread for events, sent over an `mpsc` channel followed by `wake()`.
  - `tungstenite` 0.28 for its WebSockets (terminal and RPC).
  - Reconnects are a `stream_step` state machine (`ocr/crates/opencode-kit/src/client/worker.rs`).
- **WebSocket on wasm.** Use `web_sys::WebSocket` with `Closure` listeners plus `wasm_bindgen_futures::spawn_local`, then wake or `AppHandle::update`. Model it on `ocr/crates/terminal/src/persistent_pty_web.rs` (`PageSocket`) and `rune/examples/fetch`.
- **CORS.** The web build is served *by burrowd* (same origin), so CORS is moot.

## 3. Markdown (`rune_kit::Markdown`, `rune/crates/rune-kit/src/markdown.rs`)

### 3.1 Basics

```rust
Markdown::new(&src)
  .selectable(true)                   // one selection_group across paragraphs/lists/code/table cells
  .highlights(items)                  // persisted ranges, see 3.2
  .streaming(is_running)
  .reveal(0.18)                       // word fade-in
  .block_keys(pairs)                  // (source_offset, key) per top-level block
  .on_link_tx(|s,url,tx| …)
  .build(&kit)                        // or .render(&MarkdownStyle::neutral(dark))
  .key(format!("md-{msg_uuid}"))      // give each message's Markdown root its own key
```

- **Element keys:**
  - top-level blocks: `b{i}`;
  - list items: `i{k}`, each with `b{j}` inside;
  - tables: `th`, `r{i}`, `c{j}`;
  - code chunks: `c{n}`;
  - lines: `l{n}`.
- **Copy:** copies the text as drawn. `.copy_source(true)` copies the source of whole blocks instead.

### 3.2 Highlights

- `items` is any iterator of `HighlightItem`: `Range<usize>`, `Vec<Range<usize>>`, or either one paired with a `Highlight`.
- **Ranges are UTF-8 byte ranges of the Markdown source.** That is exactly what `burrow_protocol::Anchor.start/end` stores, so no conversion is needed for painting.
- **Per-highlight style** (`markdown/highlight.rs`): `.bg(Color)`, `.fg(Color)`, `.ring(color, width_pt)` (an inset border), `.pad`, `.radius`, `.vpad`, `.key(k)`. Each highlight can have its own colour and border.
- **No animation, dot or click.** Highlights are paint-only.
- **Using a highlight's key:**
  - `cx.layout(key)` returns the union box of its line boxes.
  - `tx.scroll_into_view(key)` and `tx.scroll_center(key)` scroll to it.
  - Without a key, `Markdown::highlight_key(i)` = `"md-mark-{i}"`.

### 3.3 Selection events

- `Markdown` has no `on_selection_change`. Put `El::on_selection_change(|s, &SelectionChange, tx| …)` on a wrapper around each message.
- `SelectionChange` has `selection() -> Option<&TextSelection>`, `started()`, `cleared()` and `dragging()`. During a drag it fires at most once per frame, then once more on release with `dragging() == false`. **Show the Branch button on release.**
- `TextSelection` has `texts()`, `text()`, `backward()` and `truncated()`.
- `SelectedText` has `path()`, `key()`, `range()`, `len()`, `is_whole()`, `text()` and `mark()`. **`range()` is a byte range of that element's content, not of the source** (see §3.5).
- Related calls:
  - `tx.text_selection()`, `tx.select_text(key, range)`, `tx.clear_text_selection()`;
  - `Cx::mark_texts(Vec<TextMark>)` keeps text painted as selected once the selection is gone. Useful while the "Branch" composer is open.

### 3.4 Floating Branch button

- `Cx::selection_rects() -> Vec<[x,y,w,h]>` returns the selection's line boxes in window layout points after scrolling.
- Copy opencode's Quote toolbar (`ocr/features/annotations/src/quote/mod.rs`):
  1. Store the selection on change and settle briefly.
  2. In the view, read `cx.selection_rects()`, the viewport rect `cx.window_layout("scroll-…")` and the button size `cx.layout_size("…")`.
  3. Place the button above or below the selection, clamped to the viewport (`place_toolbar`).
  4. Render it with `.absolute(x, y)` at the root.
  5. Add `El::keeps_text_selection()` so pressing the button doesn't clear the selection.
  6. Add `.transition(Transition::none()).motion(Spring::NONE)`.

### 3.5 Recipe: selection → source byte offsets (not built in)

Keep Markdown options at their defaults. Verify this with headless tests (§6).

1. Split `SelectedText::path()` below the message key into `b{i}` / `i{k}` / `th`/`r{i}`/`c{j}` segments.
2. Walk `rune_kit::markdown::parse_cached(src)` (`Vec<Block>`; `Block::Para` and `Block::Heading` hold an `Inline`) to the element.
3. `Inline.text` *is* the element content. It contains inline-code padding characters (U+202F, U+2066, U+2069, U+200B) that are not in the source, marked by `Style::CodePad` spans. Visible offset = content offset − the CodePad bytes before it.
4. `rune_kit::markdown::Rendered::new(src)` lists every leaf text in document order. `Rendered::source_ranges(src, leaf_idx, vis_range) -> Vec<Range<usize>>` maps a visible range back to source ranges. Use the first range's start and the last range's end.
5. **Code blocks** are split into `c{n}`/`l{n}` chunks and tabs are expanded. Snap selections inside code to whole lines, or test carefully.

Rune takes issues. Asking upstream for a "selection → source ranges" API on `Markdown` is reasonable.

**Burrow's side of the contract** is in `burrow_client::selection`:
- `validate_selection` (overlap with existing anchors, anchorable message);
- `build_fork` (exact quote from the source + prefix/suffix).

The daemon re-checks the quote against its own copy of the source.

### 3.6 Click, pulse and dot on highlights

**Click.**
1. Wrap the Markdown in an element with `.on_press_tx`. A click that doesn't move on selectable text presses the nearest ancestor that has a handler.
2. Read `tx.press_point()`.
3. Call `tx.element_at(x, y, …)` to get `Picked::path()`.
4. Call `tx.text_offset_at(path, x, y, …)` to get a content offset, then map it as in §3.5.
5. Call `burrow_client::view::highlight_at(message, offset)`.

For single-line highlights, hit-testing against `cx.layout(hl_key)` is enough.

**Pulse.** Either:
- vary `Highlight::bg` alpha on a low-rate `tx.wake_after`;
- or overlay an absolute element at `cx.layout(hl_key)` with `.looping(LoopSpec::opacity(..))`.

**Dot** (done & unread). Use an absolute element positioned from `cx.layout(hl_key)` at the end of the last line box.

### 3.7 Streaming and content features

- **Streaming.** Re-render with the longer source and `.streaming(true)`. Only the last top-level block is re-parsed, and earlier blocks stay mounted.
- **Transcript container.** Use `.growth(GrowthSpec)` / `.streaming(true)` inside `.scroll(ScrollSpec::stick_bottom())`. For long transcripts, use `.virtual_rows(count, est, key, build)`.
- **Code** gets syntax colour from `rune-highlights`. **Tables** are GFM. **Math** (feature `math`) needs a `rune_kit::math::Client`: call `set_waker` in `setup` and return `changed()` from `poll`.

## 4. Layout primitives

**Flex.**
- Building blocks: `row()`, `col()`, `el()`, `text()`.
- Sizing and style: `.w/.h/.w_full/.h_full/.grow(g)/.shrink()/.min_h(0.0)/.gap/.padding/.px/.fill/.radius/.border/.center/.center_y/.key`.

**Gotchas.**
- Elements default to `flex-shrink: 0`.
- `.grow()` means flex-basis 0, so a grown scroll viewport inside an auto-height column collapses to 0. Bound an ancestor's height.
- Put `.min_h(0.0)` on every nested column between that bounded ancestor and the scroll viewport.

**Scrolling.**
- `.scroll(ScrollSpec::default() | ScrollSpec::stick_bottom())`.
- `.on_scroll_offset(|p: ScrollPos| …)` can only set `Live` values, not state.
- `tx.scroll_to*`, `scroll_into_view`, `scroll_center`, `scroll_to_bottom`, `keep_on_screen`.
- `.scroll_anchor()` keeps the reading position.

**Right-bar sync (SPEC §6.6).** Rune has no API linking two scroll views. Two options:
- **(a)** Put the conversation and the cards column in one `.scroll()` row, and place each card at `cx.layout(hl_key)[1]`. Layout reads ignore scrolling, so this costs no view runs.
- **(b)** Put the cards in a clipped column moved by `.live_offset(live)`, with `live` set from the conversation's `on_scroll_offset`.
- `burrow_client::view::right_bar_offset` computes the offset that centres the cards nearest the viewport middle.

**Overlays.**
- `.absolute(x, y)` and `.pin(..)`.
- `.anchored(key, Side, Align, gap)` flips and clamps to the window.
- `.modal(..)`, `.raise()`, `rune_kit::root(base, overlays)`.

**Shell.** `rune_kit::shell::{SplitView, Sidebar, SidebarRow, PaneState, Toolbar, SidebarToggle}` provide a collapsible, resizable left sidebar and an optional right `.inspector(..)` pane. Demo: `cargo run -p rune-kit --example shell`.

**Composer.**
- Core `text_input(&TextEdit, TextStyle)` is multi-line. Return calls `.on_submit`; Shift+Return inserts a newline. Bind it with `.on_edit(|s| &mut s.draft)`.
- Or use the kit's `TextArea::new(&edit).auto_grow(min, max).on_submit(..)`.
- `TextEdit` lives in `rune-edit`; call `.clear()` after sending.

**Buttons and theme.**
- `rune_kit::Button::new("Branch").on_press(..).build(&k)`.
- Kits: `Kit::neutral(dark)`, `Kit::from_palette(PaletteSeed{bg,fg,accent})`, `rune_theme_opencode::kit(dark)`.
- Dark mode: `cx.system_dark()` and `App::color_scheme(..)`. The selection colour is `k.selection()`.

**Animation.**
- `.motion(Spring)`, `.transition(..)`.
- `.looping(LoopSpec::opacity|rotation|slide)` for pulses and spinners.
- `Tx::instant()` applies a change without animating it.

## 5. Web build (`rune/WEB.md`)

**Tools.**
- `rustup target add wasm32-unknown-unknown`.
- `cargo install wasm-bindgen-cli --version <exact version in Cargo.lock> --locked` (0.2.129 at this rev).
- Python ≥ 3.11.

**Crate setup.**
- `[lib] crate-type = ["cdylib","rlib"]` and a wasm-only `wasm-bindgen` dependency.
- Entry point: `#[cfg_attr(target_arch="wasm32", wasm_bindgen::prelude::wasm_bindgen(start))] pub fn start(){ rune::run(spec) }`.
- Use `rune::time::Instant`: `std::time::Instant` panics in browsers.

**Build.** `path/to/rune/scripts/web-build.sh burrow-ui --out target/web [--dev] [--watch] [--opt]` produces `index.html`, `app.js`, `app_bg.wasm` and fonts.

**Serve.** `burrowd serve --web-root target/web` (same origin as the WebSocket).

**WebGPU.**
- Works over plain HTTP on localhost. Other hosts need HTTPS. Over Tailscale, use `tailscale serve`/`cert` for HTTPS.
- Add feature `webgl` for a WebGL2 fallback.
- Pages paint first on a CPU canvas and hand over to the GPU.
- Software adapters are rejected, so the page stays on the CPU canvas.

**Flags.**
- `-C link-arg=-zstack-size=2097152` for deep Markdown nesting.
- `--cfg getrandom_backend="wasm_js"` if getrandom 0.3 is in the tree.

**Not on web:** overlays (OS-level), extra windows, native menus.

## 6. Testing and headless rendering

**Logic/UI tests without a GPU.**
- Create a runtime with `App::new(spec).headless_runtime(size, Env::new(dark, scale))` or `Runtime::new(state, view, size, env)`.
- Drive it with `rt.frame(dt)`, `rt.find(key)`, `rt.pointer_down/up`, `rt.key(..)`, `rt.paste`, `rt.elements()`, `rt.accessibility_json()`, `rt.text_offset_at`.
- Example: `rune/examples/hello/src/main.rs` tests.
- **Use these to pin down the §3.5 selection mapping:** drag-select inside a message, then assert that the computed source offsets match the expected quote.

**Screenshots from the app binary** (debug builds):
- `burrow-ui --snap out.png [--scene name] [--size WxH] [--scale 2] [--theme dark] [--at t] [--settle]`.
- `--tree out.json`, `--script s.json --video/--strip`.
- Headless needs a wgpu adapter. On GPU-less Linux, install `mesa-vulkan-drivers` and set `VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json`.

**GPU-free pixels** (unofficial). `rune::render::cpu_boot::{CpuPainter, Scene, Target, attach_text}`; see `render/cpu_boot/tests.rs` for usage. The output is BGRA.

**Web in headless Chromium.** `node rune/scripts/web-smoke.mjs target/web target/web-proof` (Playwright, SwiftShader flags; the CPU canvas is used by default).

**GPU-less unit tests.** `RUNE_ALLOW_NO_GPU=1`.

## 7. Gotchas

**Pre-1.0 churn is heavy.**
- Pin one dev rev. `dev` is fast-forward-only.
- When bumping the rev, re-read Rune's `[patch.crates-io]` and keep every line on the same URL and rev.

**Struct literals.** `AppSpec`, `Env`, `ScrollSpec`, `Span`, `TextStyle` and others gain fields. Always write `..AppSpec::new(..)` and use builders.

**Banned methods** (`rune/clippy.toml`):
- `std::env::var` → `rune::env::var`;
- `Instant::now` → `rune::time::now`;
- `SystemTime::now` → `rune::time::system_now`.

**Frame-loop performance.**
- `poll` returns true only when something visible changed.
- No file I/O in the frame loop.
- Prefer `layout_size`/`layout_with` over `window_layout`.
- Handlers that only move live values call `tx.live_only()`.
- Use `virtual_rows` and `memo` for transcripts.

**Plain `fn` pointers.** `AppSpec` takes plain `fn` pointers. Use `App::init(closure)` to capture handles.

**On wasm.** No threads, no tokio, no blocking sockets.
