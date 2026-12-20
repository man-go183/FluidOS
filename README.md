# FluidOS (Programmable Desktop Experience Engine)

Rust + Win32 native engine. **Build 1 (native layer) is proven**; this tree
now adds **Build 2**: QuickJS + the public `Engine.*` API + experiences/storage
(single-process). Supervisor/IPC/launcher/editor/permissions land in Build 3.
The full architecture is fixed up front, so later builds fill in inside the
same crates instead of forcing recodes.

**Compiling happens on GitHub Actions (manual runs only).** Your PC never
compiles — it only runs the downloaded `.exe` for visual checks.

## Workspace layout

- `crates/engine-core` — config, errors, logging. No Windows deps.
- `crates/engine-win` — Win32 windows (all HWNDs on the UI thread),
  Direct2D/DirectWrite rendering, WIC images, and the external test-file
  runner (`src/platform/test_runner.rs`) fed by drag-and-drop.
- `crates/engine-script` — Build 2 JS bridge: QuickJS (`rquickjs`), the
  `Engine.*` API, storage, timers, input events, experience-folder loading.
- `crates/engine-host` — the `fluidos` binary.
- `config/engine.json` — example config; missing `engine.json` also works.
- `assets/test.jpg` — image asset usable by JS experiences.
- `github-workflows/build.yml` — manual GitHub Actions workflow template.
  On GitHub it must live at **`.github/workflows/build.yml`**.

## How to build & test (GitHub Actions — manual)

1. Push this folder's contents to your GitHub repo root, with the workflow
   file placed at `.github/workflows/build.yml`.
2. In the repo's **Actions** tab, select **Build FluidOS (manual)**
   → **Run workflow**. Nothing runs automatically on push.
3. The Windows runner installs Rust/MSVC, runs `cargo test --workspace`,
   builds the release exe, and uploads artifact **`fluidos-build2`**
   (exe + `assets/test.jpg` + this README). Test/experience scripts are
   **not** shipped in the artifact — they are supplied separately.
4. If the run fails, paste me the Actions log. If it passes, download the
   artifact zip and unzip it on your PC.

## How to run the Build 1 test (on your PC, execution only)

> Build 1 is proven. The test script itself is supplied separately (not
> shipped in the repo/artifact); this section is the record of the format.

1. Double-click `fluidos.exe`. A window appears saying
   *"Drag a test file onto this window"*.
2. Drag **`tests\build1-test.txt`** (from the unzipped artifact) onto that
   window. The app reads it line by line, executes each operation across
   the native bridge, and writes every result to **`test-log.txt` next to
   the exe** — plain selectable/copyable text — while echoing to the console.
   **Backup if drag-and-drop fails:** focus the window and press **F2** —
   a native file-picker dialog opens; choose the test file the same way.
3. **Edit the test file any time and drop it again** — no rebuild, no new
   GitHub run needed. Only engine-code changes go back through Actions.

Test file format (one operation per line, `#` = comment):

```text
create <name> titled|borderless <W>x<H> <X>,<Y> [shape=rect|ellipse|rounded:R] [alpha=N] [ontop] [clickthrough]
clear|fill_rect|fill_rounded|fill_ellipse <name> ... #RRGGBB
text <name> X Y W H SIZE #RRGGBB words here
image <name> PATH X Y W H [opacity]
set_alpha|set_clickthrough|move|resize|close|wait ...
expect_exists|expect_missing|expect_alpha|expect_clickthrough|expect_client_size|expect_position ...
log free text
```

Unknown/malformed lines are logged `FAIL` with the line number and the run
continues; the log ends with `SUMMARY passed=N failed=M`.

## Build 1 checklist

Backend (in the Actions run):

- [ ] `cargo test` green (4 engine-core config tests + 3 engine-win tests).

In-exe test-log expectations (Build 1 script was supplied separately and is not shipped; Build 1 is proven — a full PASS run is on record):

- [ ] Every line `PASS`, `SUMMARY failed=0` (any `FAIL` line names its line).

Visual (your eyes, after dropping the test file):

- [ ] Titled window: dark bg, orange rounded block, teal ellipse, text.
- [ ] Circular window: perfectly round, orange/dark, on top, alpha 235
      then visibly more transparent after `set_alpha 150`.
- [ ] Rounded window: rounded corners, alpha 215, test image at left,
      teal block + text at right; click-through toggles on then off
      (try clicking it while the script has it on — do this by editing
      the file to drop a `wait 8000` after `set_clickthrough ... on`,
      no rebuild needed).
- [ ] Titled window moved to 140,120; rounded window resized to 620x320
      with corners still rounded.
- [ ] Close windows with Esc (focused) or the titled X; closing the last
      window exits cleanly, no zombie process.

Send back: Actions log (if compile failed) **or** the full `test-log.txt`
contents (copy/paste — it's plain text) + which visual items looked wrong
and what you saw instead.

## Build 2: JavaScript experiences (current)

Run the exe, then **drag a `.js` file or an experience folder** onto the host
window (or launch `fluidos.exe <path>` / `--experience <path>`). A folder is
an experience: `experience.json` (`name`, `main`/`entry`/`script`, defaults
`main.js`) + entry script + assets; relative asset paths resolve inside the
folder (single `.js`: next to the file). Re-dropping replaces the running
script. Legacy `.txt` test files still work via the Build 1 runner (F2
picker included).

JS API (`await` is supported at top level; calls are synchronous underneath
in this single-process build):

```js
const w = await Engine.createWindow({
  title: "Notes", x: 80, y: 80, width: 720, height: 440,
  style: "titled",          // or "borderless"
  shape: "rounded", radius: 18,   // or "rect" | "ellipse"
  alpha: 255, alwaysOnTop: false, clickThrough: false,
});
w.clear("#18242E");
w.fillRect(x, y, w, h, "#FF7A1A");
w.fillRoundedRect(x, y, w, h, radius, "#14B8A6");
w.fillEllipse(cx, cy, rx, ry, "#FFFFFF");
w.text("Hello", x, y, 24, "#FFFFFF");        // size, color; width optional 6th arg
w.image("assets/test.jpg", x, y, w, h, 1.0); // opacity optional
w.setAlpha(150); w.setClickThrough(true); w.setAlwaysOnTop(true);
w.setPosition(x, y); w.setSize(w, h); w.close();
w.getState();            // {id,x,y,width,height,alpha,clickThrough,alwaysOnTop} | null
Engine.closeWindow(w); Engine.getWindowState(w);
Engine.log("...");       // also console.log/warn/error -> app console
Engine.onEvent((ev) => {});                 // ev: {type,windowId,x,y,button,keyCode,char}
w.onMouseDown((ev) => {});                  // also onMouseUp/onMouseMove/onMouseDoubleClick/onKeyDown/onKeyUp/onEvent
Engine.storage.set("k", "v"); Engine.storage.get("k"); // string store, persists in data/<experience>/storage.json next to the exe
setTimeout(fn, ms); setInterval(fn, ms); clearTimeout(id); clearInterval(id);
```

Notes/limitations of Build 2: single-process (a script error is logged, the
host stays alive); Esc still closes the focused window (the key event is
dispatched to JS first); F2 still opens the legacy `.txt` picker. System
capabilities (battery, volume, media control, …) are planned as `Engine.system.*`
selected integrations after the core API.

## Planned builds

1. **Native layer (done, proven)** — windows + rendering + external test runner.
2. **Scripting layer (this build)** — QuickJS, public `Engine.*` API, experiences +
   storage (single-process). The JS input port replaces the text test-file
   parser; native APIs underneath stay.
3. **Product shell** — supervisor/process-per-experience + IPC, launcher,
   editor (save != reload until explicit reload), permissions, releases.
