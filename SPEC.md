# FluidOS — design decisions record

## Experience lifecycle (decided 2026-12-23)

Implemented: closing an experience's last visible window ends its runtime
process unless it opts into headless stay-alive via the contract below.

Decisions:

1. **Ask the experience.** When an experience's last window closes, the
   engine asks the experience whether to stay alive (callback). Silence
   (no callback registered) means stop. A callback that throws means stop.
2. **Declaration is an actual API call in the JS:** `Engine.setAlive(true)`
   (name/shape finalized in the implementation proposal). The host scans
   the JS for used gated APIs and shows only the requested permission
   chips in the launcher panel (plus always-visible general chips, e.g.
   Sandbox), with a "show all" fallback so dynamically-dispatched APIs
   remain grantable. Static scan is a display filter only; runtime gating
   stays the enforcement.
3. **Headless toggle defaults ON when declared** (`setAlive` detected):
   declared = granted unless the user turns the chip off. Persisted per
   experience in `data/<experience>/permissions.json` like other toggles.
   User-off always overrides declaration.
4. **"Last window" means zero existing windows.** Headless state begins
   at that moment; a hidden-but-existing window means the experience is
   still windowed, not headless. (Headless-ness is decided *by* the
   last-window-close, not counted into it.)
5. **Callback contract (final, implemented):** `Engine.onLastWindowClosed(fn)`
   registers the callback (re-registering replaces it). When the window count
   reaches zero, the engine asks once: return exactly `true` = stay alive
   headless; no callback, a non-`true` return, or a throw = stop. The
   decision may be re-asked if windows reopen and close again.
6. **Launcher state (Build 4 renders it; state model decided now):** a
   running headless experience is shown as running with a headless
   marker; Stop remains available for every running experience. The
   supervisor tracks a per-experience "headless-alive" flag reported by
   the runtime when the callback votes to stay.
7. **No idle limits for now.** A headless-alive runtime still heartbeats
   over the pipe (liveness proof). Idle caps revisited only if abuse
   appears.

Inter-experience messaging is implemented (`Engine.send/broadcast/request`,
`onMessage/onRequest`); wake-up of headless experiences from incoming
messages is not implemented.

## Roadmap order (from friend's review discussion, 2026-12-23)

The friend's review (`note_4_.txt`) recommended: modularise → verify →
lifecycle → expand window/rendering → network + inter-experience →
security → extension architecture. Our agreed reordering (network §C was
already outdated — the full network extension shipped and is proven):

1. **Lifecycle** — done (implemented; awaiting build/test verdict).
2. **Shapes / window-system expansion** (review §B: arbitrary custom paths,
   SVG shapes, clipping/masking, custom hit-testing, independent window
   visibility, multi-monitor positioning, blur/backdrop, popup/anchored
   positioning, flexible interaction modes) — done (runtime-proven:
   shaped acrylic via mask route, setShape/setBackdrop + style knobs,
   1px region dilation for smooth edges; rect-acrylic engine treatment
   included).
3. **Inter-experience communication** — done (runtime-proven 2026-12-25:
   Engine.send/broadcast/request/onMessage/onRequest/listExperiences/
   selfName; supervisor-brokered, Messaging permission chip, mailbox
   for stopped experiences; code in engine-host/src/ix.rs +
   engine-script/src/ix.rs).
4. Security strengthening + formal extension architecture — later,
   dedicated passes. (2026-12-25 partial: pipe hardening — token in
   pipe name, all reader branches auth-gated; sandbox fail-closed
   setting; per-experience CPU/disk quotas as preset cycles clamped
   by Settings ceilings, no free numeric entry; AUDIT log lines for
   sensitive APIs. Still open: AppContainer tokens — needs
   `CreateAppContainerToken`, undocumented/absent in windows 0.58.)

**Launcher UI (implemented 2026-12-29):** native Slint launcher
(`ui/launcher.slint`) with SystemTrayIcon, panel scan-filtering,
permission chip stability, and zero-experience empty state replaced the
legacy canvas launcher. The theme live-switch repaint lag remains a polish
item.

**Build 4 launcher technology (decided by user, 2026-12-25): Slint.**
The launcher UI moves from hand-drawn Win32 canvas (engine-win) to
Slint declarative UI compiled into the `fluidos` binary (single exe,
no browser runtime, fast initial launch — WebView2 was rejected by
the user mainly on initial-launch time despite easier preview
iteration). Rust owns all launcher state (Supervisor, permissions,
settings, launch/stop); Slint owns presentation, following the
properties + callbacks pattern (Rust → Slint properties/models,
Slint → Rust callbacks). Modularisation during Build 4 splits
Supervisor state/handlers/persistence into modules; the canvas
drawing code (`draw_launcher`/`draw_settings`/`chip`) is retired,
not extracted. Experience windows stay on engine-win canvas (their
rendering is experience-defined, not launcher UI). The WebView2
code editor (`webedit.rs`) is unaffected.

## Modularisation stance (decided 2026-12-23)

No standalone modularise-first/refactor phase (disagreed with the review's
step 1 ordering). Extract modules **incrementally, in parts, area by area
as the upcoming work touches them** — e.g. engine-win window code splits
while doing shapes work; launcher code splits during the launcher UI
work. Same destination as the review's module tree, no big-bang split of
the two large files (`engine-host/src/main.rs`, `engine-script/src/lib.rs`)
with zero behaviour change. Already-split areas (engine-core modules,
engine-win UIA/test runner, engine-host sandbox/webedit/diagnostics) stay
as-is.

## Implementation status (updated 2026-12-29)

Lifecycle implemented, built, and **runtime-proven** (supervisor-81:
last window closed, `onLastWindowClosed` voted stay, JS ticks continued
headless indefinitely; shapes expansion — custom polygon + SVG path masks
+ `w.setShape()` — also runtime-proven same build). **Panel scan-filter
implemented** (entry scan → requested chips only + Sandbox + show-all
fallback, including `Engine.system` aliases, with constant chip widths).

Update 2026-12-25: shapes + inter-experience communication both
runtime-proven (see roadmap items 2–3).

Update 2026-12-29: Slint launcher replaced the canvas launcher, tray and
empty state shipped, and three current-head fixes landed (empty openUrl/
openPath crash guard, permission chip scan-filter for `Engine.system`
aliases, constant permission chip font weight). Latest green Actions
build: `#157` on `08d5e5a`; runtime verification of the new head is
pending.
