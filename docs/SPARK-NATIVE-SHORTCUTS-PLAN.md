# Spark native Hyprland shortcuts — implementation plan

Date: 2026-12-13
Repository: `/home/sikmindz/projects/spark`
Branch at planning time: `fix/spoken-quick-capture` @ `f676e72` (matches `origin/main`; working tree already dirty from the interrupted 2026-12-12 session)
Host: Hyprland `0.57.2-12.1`, Omarchy Lua config, `xdg-desktop-portal` `1.22.1-2`, `xdg-desktop-portal-hyprland` `1.5.0-2`

## 1. Outcome

Spark's Settings → Global shortcuts must let the operator assign a real, persistent
Hyprland chord for Quick Capture, Dictation (hold), and Dictation (toggle), verify it
against the live compositor, and dispatch dictation reliably — on this Hyprland host,
without relying on an XDG portal key-grabber that does not exist here.

Operator's chosen dictation key: **the numpad period / slash / Delete key
(`KP_Decimal` / `KP_Delete`, DOM `NumpadDecimal`) as a TOGGLE**.

### Verified keycode facts (live, 2026-12-13)

| Fact | Value | Source |
|---|---|---|
| Numpad `.` physical key, xkb name | `KPDL` | `/usr/share/xkeyboard-config-2/keycodes/evdev` `<KPDL> = 91;` |
| Hyprland `code:` prefix value for that key | `code:91` | xkb keycode 91 (Hyprland `code:` is the xkb keycode, not evdev) |
| Same key, evdev code | `83` (`KEY_KPDOT`) | `/usr/include/linux/input-event-codes.h` |
| Live XKB symbols on that key | `[KP_Delete, KP_Decimal]` — NumLock off = Delete, NumLock on = Decimal | live `xkbcli dump-keymap-wayland` |
| Keyboard layout | `us`, `resolve_binds_by_sym=false` | `hyprctl getoption input:kb_layout` / `input:resolve_binds_by_sym` |

Because `resolve_binds_by_sym=false` and `code:` binds store the raw xkb keycode, a
`code:91` bind fires on the physical numpad period key **regardless of NumLock state**
and regardless of layout — which is exactly the "period slash delete key" the operator
named.

## 2. Why the current path cannot work (verified)

1. `org.freedesktop.portal.GlobalShortcuts` on this host reports `version = 1`.
   `ConfigureShortcuts` (version 2) returns
   `GDBus.Error:org.freedesktop.DBus.Error.UnknownMethod`.
2. `xdg-desktop-portal-hyprland` logs
   `[globalshortcuts] unknown shortcut data type preferred_trigger` and returns
   `trigger_description: ""`. It has no key-grabber UI; keys are assigned by the user
   in Hyprland config and referenced with `hl.dsp.global("<appid>:<shortcut-id>")`.
   This is a known upstream gap (hyprwm/xdg-desktop-portal-hyprland#312).
3. `src-tauri/src/global_shortcuts.rs:100-101` refuses any second "Change…" click when
   `portal_version < 2`, so the second click errors with
   *"This desktop portal cannot reconfigure an active shortcut. Restart Spark, then choose a new key."*
4. `src/main.ts:1395-1396` renders `map["dictation-hold"] || "not bound"`, and the
   trigger is the empty string, so the UI keeps saying **"not bound"** even though the
   session was created.
5. Outside a desktop-unit launch (`./run.sh` from a terminal), `CreateSession` fails
   immediately with `org.freedesktop.portal.Error.NotAllowed: An app id is required`
   (Tauri `enableGtkAppId` defaults to `false`; Spark never calls
   `ashpd::register_host_app`).
6. Nothing in `~/.config/hypr/bindings.lua` or Omarchy defaults binds a key to
   `global, spark:dictation-hold` / `global, spark:dictation-toggle`, so even a
   successful portal session never fires.

Conclusion: on Hyprland the portal can only *receive* events for shortcuts the user
already bound in Hyprland. It cannot let Spark capture a key. Spark therefore needs a
**native Hyprland binding owner** for assignment, while the portal may remain as an
optional receiver on desktops whose portal supports it.

## 3. Owner map (one durable truth per surface)

| Surface | Canonical owner after this change | Notes |
|---|---|---|
| Spark shortcut identity / allowed actions | `src-tauri/src/hypr_keys.rs` (`ShortcutAction`) | Single enum; portal path reuses it |
| Persistent chord assignment | `~/.config/hypr/bindings.lua`, edited only by `hypr_keys::assign` | Spark-owned lines carry `-- spark-<action-id>` markers |
| Live chord truth | Hyprland itself (`hyprctl binds -j`) | Read back after every write; never trusted from Spark's cache |
| Dictation mode per action | Fixed by action (`hold` vs `toggle`), not a global setting | Removes the orphan `dictation_hotkey_mode` selector |
| Shortcut dispatch into Spark | `src-tauri/src/shortcuts.rs` (new) — one owner for hold/toggle semantics | Single reducer; single recording-owner flag |
| Shortcut → app event bridge | `src-tauri/src/shortcuts.rs` → Tauri events → `src/main.ts` | Reuses existing `spark://dictation-hotkey-*` events |
| CLI entry for shortcut commands | `src-tauri/src/main.rs` + `src-tauri/src/capture.rs` socket | Must never reach single-instance text forwarding |

## 4. Non-goals

- No change to wake-word enrollment, voice filtering, provider config, model choice, or notes DB.
- No change to Omarchy's own dictation binds (`ALT + Alt_R`, `ALT + SPACE`, `code:90`).
- No portalled key-grabber emulation; we do not implement a fake portal UI.
- No commit, push, PR, or public release claim without separate authority.
- No automated test may bind a *live* chord that the operator has not chosen; assignment
  happens only through the operator-facing Settings action.

## 5. Design

### 5.1 Chord model

A chord is either:

* **keysym form** — `SUPER+ALT+I` (modifier tokens `SUPER`, `CTRL`, `ALT`, `SHIFT` plus one
  keysym token), or
* **keycode form** — `code:91` (optionally with modifiers), which is layout- and
  NumLock-independent.

Canonical display form is `SUPER+ALT+I` / `code:91` / `SUPER+code:91`.
Modifiers are optional for keycode chords (the operator's numpad key has none) and
required for keysym chords only when the keysym is not a dedicated function key.
A small allowlist maps friendly names to keycodes for the numpad block so the UI can
offer "Numpad . (Decimal/Delete)".

### 5.2 `hypr_keys.rs` (native Hyprland owner)

* `available() -> bool` — live Hyprland + safe config path + Spark executable present.
* `status() -> Result<Vec<(String, String)>, String>` — read **live** from
  `hyprctl binds -j`; match Spark-owned descriptions; report the canonical chord.
* `assign(action_id, chord) -> Result<String, String>` — validate, collision-check
  against every live bind (including the operator's own), rewrite only Spark-owned
  marker lines in `~/.config/hypr/bindings.lua`, atomic-replace, `hyprctl reload
  config-only`, re-read live binds to verify, and roll back the exact original bytes
  if verification fails.
* `remove(action_id) -> Result<String, String>` — drop the Spark-owned line and verify.
* Owned lines use `o.bind(...)` / `o.bind_hold(...)` with the marker suffix
  `-- spark-<action-id>`; the helper refuses to touch any line it does not recognise.
* `dictation-hold` uses `o.bind_hold` (Omarchy's helper already sets
  `release`/`transparent`/`ignore_mods`/`non_consuming` on the release half, which is
  what makes press+release reliable); `dictation-toggle` uses `o.bind`.

### 5.3 `shortcuts.rs` (dispatch owner)

* `ShortcutAction { QuickCapture, DictationHold, DictationToggle }` with fixed
  behaviour per action.
* One `Reducer` and one `owns_recording` flag for the whole app — fixes the current
  cross-task reducer split.
* Commands: `shortcut_press(action)`, `shortcut_release(action)`,
  `shortcut_toggle(action)`.
* `shortcut_press(DictationHold)` → start recording; `shortcut_release(DictationHold)`
  → stop + transcribe, but only if this action owns the recording.
* `shortcut_toggle(DictationToggle)` → start if idle, stop if recording (regardless of
  who started it, matching the current behaviour).
* Emits the existing `spark://dictation-hotkey-started` / `-transcribing` / `-stopped` /
  `-error` events to the right window, plus `spark://global-capture-opened` for capture.

### 5.4 CLI + socket bridge

`spark --shortcut <action> <edge>` where edge ∈ `press | release | toggle`, e.g.:

```
spark --shortcut dictation-hold press
spark --shortcut dictation-hold release
spark --shortcut dictation-toggle toggle
spark --shortcut quick-capture press
```

`main.rs` must intercept these **before** `tauri_plugin_single_instance` and before the
positional-text forwarder in `lib.rs`, so `toggle` can never be captured as a note.
The running app is addressed over a dedicated Unix socket
(`~/.local/share/spark/shortcut.sock`, owner-only `0600`); the CLI sends one JSON line
and reads one JSON receipt (`{"ok":true,...}` / `{"ok":false,"error":"..."}`), mirroring
the existing capture-socket contract.

If Spark is not running, the CLI exits non-zero with a clear message (it must never
start a second GTK instance).

### 5.5 Settings UI

* Global shortcuts section gains a **native owner** row per action:
  `Change…` opens an in-app chord picker (a `prompt`-free modal: click "Record key",
  capture the next keydown in the WebView, show the canonical chord, `Apply` / `Cancel`).
  This avoids the dead portal "Change…" behaviour entirely on Hyprland.
* Status column shows the **live** chord from `hyprctl binds -j`, plus a
  `Remove` control.
* When the portal path *is* usable (portal version ≥ 2), keep it as an alternative
  owner; otherwise the native owner is the only one offered, with an explanatory note.
* The orphaned `Dictation behavior` select is removed: hold vs toggle is now chosen by
  which row you assign (Dictation (hold) vs Dictation (toggle)).
* The keyboard help table is corrected: `Super+Shift+D` is **not** offered (it is
  Omarchy's Docker bind); the operator's numpad key is shown as the chosen toggle.

## 6. Phases, acceptance gates, rollback

### Phase A — native chord model + `hypr_keys` hardening

* Add keycode chords (`code:91`) to the parser, allow modifier-less keycode chords,
  extend collision detection to keycode binds (Hyprland reports `keycode` and empty
  `key` for them), and make live-status matching work for `code:` binds.
* Unit tests: canonicalisation, rejection of unsafe input, collision on a live-shaped
  JSON row, owned-marker handling, keycode round-trip.
* **Gate:** `cargo test --lib` green; no live file mutation.
* **Rollback:** none needed (source only).

### Phase B — `shortcuts.rs` dispatch owner

* New module with the single reducer, per-action fixed mode, and event emission.
* Unit tests for hold press/release, toggle press/press, failure paths, and the
  "release after another action stopped the recording" case.
* **Gate:** `cargo test --lib` green.
* **Rollback:** none needed (source only).

### Phase C — CLI + socket bridge

* `main.rs` intercepts `--shortcut`; `capture.rs` gains a shortcut socket with the same
  bounded-line / receipt discipline; the shortcut socket is created next to the capture
  socket with `0600` perms.
* Negative tests: unknown action, bad edge, malformed socket payload, oversized line.
* **Gate:** `cargo test --lib` green; `spark --shortcut dictation-toggle toggle` against
  a **stopped** Spark exits non-zero and creates **no** Inbox note.
* **Rollback:** none needed (source only).

### Phase D — Settings UI

* Native chord picker + live status + remove control; remove the orphan mode select;
  correct the keyboard help table; keep portal as a labelled alternative when the
  portal supports reconfiguration.
* Node tests for the chord-canonicalisation helper and the status rendering.
* **Gate:** `npm test` and `npm run build` green.
* **Rollback:** none needed (source only).

### Phase E — live install + end-to-end proof

1. Snapshot `~/.config/hypr/bindings.lua` bytes and hashes.
2. Build release; install to `~/.local/bin/spark` only after checks pass.
3. Assign the operator's chord (`code:91`) to **Dictation (toggle)** through the new
   Settings path (or the equivalent backend call, with the operator's chosen key).
4. Verify in `hyprctl binds -j` that a Spark-owned toggle bind exists on `code:91`.
5. Prove dispatch end-to-end without recording the operator's voice:
   `spark --shortcut dictation-toggle toggle` starts a recording, the second call stops
   and transcribes (synthetic/fixture audio only), and no plaintext WAV remains.
6. Prove the negative path: `spark --shortcut bogus toggle` is rejected and creates no
   note; a colliding chord is refused before any file write.
7. Confirm `hyprctl configerrors` is clean and the compositor still works.
8. **Rollback:** restore the exact `bindings.lua` bytes, restore the previous
   `~/.local/bin/spark` from `~/.local/state/spark/input-20261212-2124/before-spark`,
   and `hyprctl reload config-only`.

## 7. Proof debt and residual risk

* Synthetic/fixture audio proves the *pipeline*, not the operator's voice.
* Headless key injection is unavailable here (`/dev/uinput` is root-only, no passwordless
  sudo), so the physical-key path is proven by (a) the live compositor showing the bind
  on `code:91`, and (b) the CLI path exercising the identical dispatch code. The final
  "press the physical numpad key" check remains an operator action.
* `xdg-desktop-portal-hyprland` leaks a registered shortcut into
  `hyprctl globalshortcuts` until its session ends; Spark's native path does not use it.

## 8. Evidence trail

* Live portal D-Bus introspection and exact `CreateSession`/`BindShortcuts`/
  `ConfigureShortcuts` probes (this session).
* Live `hyprctl binds -j` before/after snapshots.
* Live `xkbcli dump-keymap-wayland` numpad symbols.
* `cargo test --lib`, `npm test`, `npm run build`, `cargo clippy --all-targets -- -D warnings`.
* Installed binary SHA-256 vs tested release SHA-256.

## 9. Outcome — implemented and verified (2026-12-13)

All phases landed. The operator's chosen key — the numpad period / slash / Delete
key (`KP_Decimal` / `KP_Delete`, DOM `NumpadDecimal`) — is bound as **Dictation
(toggle)** and confirmed live by Hyprland.

### What changed

| File | Change |
|---|---|
| `src-tauri/src/hypr_keys.rs` | Native Hyprland owner: typed `Chord` (keysym + `code:<n>`), DOM-code mapping, live-status read, collision detection, atomic assign/remove with reload verification and byte-exact rollback, `o.shell_quote` quoting |
| `src-tauri/src/shortcuts.rs` | **New.** Single owner of dispatch semantics (one reducer, one recording-owner flag, per-action pressed state) |
| `src-tauri/src/shortcut_socket.rs` | **New.** Owner-only Unix socket (`~/.local/share/spark/shortcut.sock`) with bounded requests and receipts |
| `src-tauri/src/global_shortcuts.rs` | Reduced to the secondary portal path; now delegates to `shortcuts.rs` instead of keeping a duplicate reducer and action enum |
| `src-tauri/src/hotkey.rs` | **Deleted.** The legacy duplicate reducer and the only consumer of the orphan `dictation_hotkey_mode` setting |
| `src-tauri/src/main.rs` | `--shortcut <action> <edge>` intercepted before single-instance and before the positional-text forwarder |
| `src-tauri/src/commands.rs`, `lib.rs` | New commands: `native_shortcuts_available`, `native_shortcuts_status`, `native_shortcut_assign`, `native_shortcut_remove`, `shortcut_chord_from_key`, `shortcut_keycode_name`, `shortcut_state` |
| `src-tauri/src/models.rs`, `db.rs` | Orphan `dictation_hotkey_mode` setting removed |
| `src/shortcut-chord.ts` | **New.** Frontend chord capture + display helpers |
| `src/main.ts` | Settings uses the native owner when available; in-app chord picker; live chord display; Remove buttons; orphan mode selector removed; corrected keyboard table |
| `src/api.ts` | Native shortcut command wrappers |
| `tests/shortcut-chord.test.ts` | **New.** Frontend chord tests |

### Verified on the live desktop

| Gate | Result |
|---|---|
| `cargo test --lib` | **114 passed**, 0 failed, 9 ignored (host-hardware) |
| `cargo clippy --all-targets -- -D warnings` | clean |
| `npm test` | **33 passed**, 0 failed |
| `npm run build` (`tsc --noEmit` + Vite) | clean |
| `bash -n` on `run.sh`, `scripts/install-hotkey.sh`, `scripts/spark-cli` | clean |
| `git diff --check` | clean |
| Installed vs tested release SHA-256 | identical: `79d234215b5bef400558d93f52c0d0375b213c2ab3e0205f79a18f6b027d6870` |
| Running process vs installed binary | identical (`/proc/508226/exe`) |
| Generated Lua parses under `lua5.5` | yes; `o.shell_quote` produces valid shell quoting |
| `hyprctl binds -j` after assignment | `{"modmask":0,"key":"","keycode":91,"description":"Spark dictation toggle"}` |
| `hyprctl configerrors` | empty |
| Physical-key command → start recording | `recording started`; `pw-record` running |
| Physical-key command → stop | `transcribing`; recorder exited; **no WAV left behind** |
| Hold path (press → release) | starts then stops; live bind shows a press **and** a release half with distinct descriptions |
| Collision guard (`SUPER+SHIFT+D`, owned by Omarchy's Docker) | refused with `chord is already bound in Hyprland: Docker`; **file byte-identical** |
| Self-collision (one Spark chord onto another Spark action) | refused; the existing bind was not overwritten |
| `remove` for both dictation actions | worked; `bindings.lua` returned byte-identical to the pre-change snapshot |
| CLI with Spark stopped | exits non-zero; **no Inbox note created**; no stray socket |
| Unknown action / bad edge | rejected before touching the socket |
| Notes DB | `PRAGMA integrity_check = ok`; 23 ideas before and after; 62 summaries |
| Wake-word listener / credentials / provider / model | untouched |

### Bugs found and fixed during verification

1. **The second toggle press was swallowed.** The reducer's pressed-set treated a
   repeated press as key auto-repeat, so a toggle could never stop its own
   recording. Fixed: a toggle edge is a discrete event, so every press toggles.
   Covered by `a_toggle_press_toggles_even_without_a_release`.
2. **A held hold-key blocked the toggle.** The pressed flag was global rather
   than per-action. Fixed with a per-action `BTreeSet<ShortcutAction>`.
3. **The chord parser accepted a trailing newline** (`trim()` stripped it).
   Fixed: only surrounding spaces are tolerated.
4. **The generated Lua did not quote the Spark path safely.** Fixed by routing
   through Omarchy's own `o.shell_quote`, the single owner of shell quoting in
   that config.
5. **A missing `--shortcut` implementation would have captured the edge name as
   a note** (the single-instance forwarder keeps any argument not starting with
   `--`). Fixed by intercepting `--shortcut` first and validating the action and
   edge before touching the socket.

### Remaining proof debt

* Headless key injection is unavailable here (`/dev/uinput` is root-only, no
  passwordless sudo), so the *physical* numpad press was proven by (a) Hyprland
  reporting the live bind on `code:91`, and (b) executing the exact command
  Hyprland dispatches for that bind. Pressing the physical key is the one
  operator-side check left.
* Synthetic/fixture audio proves the *pipeline*, not the operator's voice.
* The portal path remains available as a secondary owner but is untested on this
  desktop, because the Hyprland portal cannot capture keys (version 1).

### Rollback

```bash
D=~/.local/state/spark/native-shortcuts-20261213
cp -a "$D/bindings.lua.before" ~/.config/hypr/bindings.lua
hyprctl reload config-only
cp -a "$D/spark.before" ~/.local/bin/spark
```

The pre-change `bindings.lua` and the previous `~/.local/bin/spark` are saved in
`~/.local/state/spark/native-shortcuts-20261213/`.

