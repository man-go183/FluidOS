# FluidOS (Programmable Desktop Experience Engine)

Rust + Win32 native engine. This is **Build 1 of 3**: the native layer only
(foundation + window engine + Direct2D rendering + external test runner).
JavaScript arrives in Build 2; supervisor/IPC/launcher/editor/permissions
in Build 3. The full architecture is fixed up front, so later builds fill
in inside the same crates instead of forcing recodes.

**Compiling happens on GitHub Actions (manual runs only).** Your PC never
compiles — it only runs the downloaded `.exe` for visual checks.

## Workspace layout

- `crates/engine-core` — config, errors, logging. No Windows deps.
- `crates/engine-win` — Win32 windows (all HWNDs on the UI thread),
  Direct2D/DirectWrite rendering, WIC images, and the external test-file
  runner (`src/platform/test_runner.rs`) fed by drag-and-drop.
- `crates/engine-script` — JavaScript runtime bindings (Build 2).
- `crates/engine-host` — the `fluidos` binary.
- `config/engine.json` — example config; missing `engine.json` also works.
- `assets/test.jpg` — image drawn by the example test file.
- `tests/build1-test.txt` — example external test script (plain text).
- `github-workflows/build.yml` — manual GitHub Actions workflow template.
  On GitHub it must live at **`.github/workflows/build.yml`**.

## How to build & test (GitHub Actions — manual)

1. Push this folder's contents to your GitHub repo root, with the workflow
   file placed at `.github/workflows/build.yml`.
2. In the repo's **Actions** tab, select **Build FluidOS (manual)**
   → **Run workflow**. Nothing runs automatically on push.
3. The Windows runner installs Rust/MSVC, runs `cargo test --workspace`,
   builds the release exe, and uploads artifact **`fluidos-build1`**
   (exe + `tests/build1-test.txt` + `assets/test.jpg` + this README).
4. If the run fails, paste me the Actions log. If it passes, download the
   artifact zip and unzip it on your PC.

## How to run the Build 1 test (on your PC, execution only)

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

In-exe test-log expectations (from `tests\build1-test.txt`):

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

## Planned builds

1. **Native layer (this build)** — windows + rendering + external test runner.
2. **Scripting layer** — QuickJS, public `Engine.*` API, experiences +
   storage (single-process). The JS input port replaces the text test-file
   parser; native APIs underneath stay.
3. **Product shell** — supervisor/process-per-experience + IPC, launcher,
   editor (save != reload until explicit reload), permissions, releases.
