# Spark UX Redesign — Capture-First, Keyboard-Native, Progressive Depth

**Status**: Implementation-ready spec
**Based on**: Deep audit of current Spark + research on Raycast, Linear, Obsidian, Notion, Zero-Friction Tasks, Superhuman
**Goal**: Make the capture moment invisible; every action one keystroke away; depth lives behind progressive disclosure

---

## 1. Core UX Philosophy

| Principle | Application |
|-----------|-------------|
| **Capture in ≤2 steps** | Global hotkey → type → Enter = done. No navigation, no modal chains. |
| **Progressive disclosure** | Show only what's needed now. Structure/edit/tag *after* capture is safe. |
| **Keyboard-first, mouse-optional** | Every mouse action has a keystroke. Shortcuts visible at point of use (tooltips, palette, menu rows). |
| **Single mental model for hotkeys** | One unified hotkey system (not portal + Hyprland). Configurable, discoverable, conflict-free. |
| **State is addressable** | Every view is a URL/deep-link. Capture window returns focus to origin. |
| **Speed is a feature** | <100ms cold start, <50ms capture open, instant autosave feedback. |

---

## 2. Unified Hotkey System

### Current Problem
- Dictation: XDG GlobalShortcuts portal (session-scoped, re-pick key on restart)
- Quick-capture: Hyprland bind `Super+I` (persistent, requires script run)
- Two different mental models, two config surfaces, user confusion

### New Design: Single Hotkey Manager (Rust + Portal)

```
┌─────────────────────────────────────────────────────────────────┐
│ Settings → Hotkeys (single section)                             │
├─────────────────────────────────────────────────────────────────┤
│  Quick Capture (global)     [ Super+I        ]  [Change]        │
│  Dictation (hold-to-talk)   [ Super+Shift+D  ]  [Change]        │
│  Dictation (toggle)         [ Super+Alt+D    ]  [Change]        │
│                                                                  │
│  ℹ All shortcuts use the desktop portal. Work everywhere       │
│     (browser, terminal, games). Survive restart.               │
└─────────────────────────────────────────────────────────────────┘
```

**Implementation**:
- Single `HotkeyManager` in Rust managing **all** global shortcuts via `ashpd` portal
- Each action = one `NewShortcut` with stable ID (`quick-capture`, `dictation-hold`, `dictation-toggle`)
- Portal handles key recording UI, conflict detection, persistence across sessions
- Settings shows current bindings + "Change" button → opens portal config for that action
- No more Hyprland script; portal works on GNOME, KDE, Hyprland, Sway, etc.

**Defaults** (chosen for Omarchy/Hyprland ergonomics, no conflicts):
- Quick Capture: `Super+I` (mnemonic: **I**dea / **I**nbox)
- Dictation Hold: `Super+Shift+D` (mnemonic: **D**ictation, Shift = hold)
- Dictation Toggle: `Super+Alt+D` (mnemonic: **D**ictation, Alt = toggle)

---

## 3. Capture Flow Redesign

### Entry Points (all converge to same capture window)

| Trigger | Behavior |
|---------|----------|
| `Super+I` (global) | Opens centered capture window, focuses textarea, pastes clipboard if `Shift` held |
| `spark --capture` (CLI) | Same window, loads pending CLI text if any |
| "New Idea" button (`Ctrl+N`) | In main window: creates new draft in editor (not capture window) |
| Right-click tray → "Capture" | Same global capture window |

### Capture Window States

```
┌─────────────────────────────────────────────────────────────┐
│  ✦ quick capture                    [Esc] closes           │
├─────────────────────────────────────────────────────────────┤
│                                                             │
│  ┌─────────────────────────────────────────────────────┐   │
│  │ Say it or type it — Ctrl+Enter saves & distills…    │   │
│  │                                                     │   │
│  │ [user types here, autosaves to Inbox every 250ms]  │   │
│  │                                                     │   │
│  └─────────────────────────────────────────────────────┘   │
│                                                             │
│  🎙  00:12  ● recording — release to transcribe      ▼      │
│                                                             │
│  [Save]  [Save & Summarize ⌃↵]                            │
└─────────────────────────────────────────────────────────────┘
```

**State machine**:
- **Idle** → textarea focused, mic button available
- **Recording (hold)** → mic shows ◼, timer runs, release → transcribe → append text
- **Recording (toggle)** → mic shows ◼, timer runs, press again → transcribe → append text
- **Transcribing** → mic disabled, "transcribing on GPU…" status, result appends to textarea
- **Saving** → brief spinner on button, toast "captured to Inbox", window closes, focus returns to origin
- **Save & Summarize** → same + fires summarize in background, main window adopts the run

**Key improvements**:
- **Clipboard paste on `Shift+Super+I`**: "I want to capture what I just copied"
- **Draft persistence**: If capture window closes with unsaved text, it's auto-saved as Inbox draft (not lost)
- **Visual recording feedback**: Pulsing mic, timer, status text — all consistent with main window
- **Keyboard-only**: `Tab` cycles mic → Save → Save&Summarize; `Enter` on Save&Summarize = default

---

## 4. Main Window — Three-Pane Refinement

### Current Issues
- Search box is `readonly` — confusing affordance
- Model picker in header takes space; could be in distillation panel
- Empty states are minimal but not guiding
- Triage chip appears but no clear "dismiss forever for this idea" affordance

### Refined Layout

```
┌────────────────────────────────────────────────────────────────────────────┐
│  ✦ spark          [Search ideas… ⌘K]                    [Model ▾] [⚙]     │  ← Search is real input
├───────────────────┬─────────────────────────────────────┬──────────────────┤
│  CLUSTERS         │  EDITOR                             │  DISTILLATION    │
│  + new            │  ┌───────────────────────────────┐  │  [Distill ▾]     │
│  ▸ edge-ai    6   │  │ title (optional)              │  │  ┌────────────┐  │
│  ▸ threads    3   │  │                               │  │  │  streamed  │  │
│  ▸ kv-codec   2   │  │ body… (autosaves ●)           │  │  │  markdown  │  │
│  ▸ inbox     12   │  │                               │  │  │  summary   │  │
│                   │  └───────────────────────────────┘  │  └────────────┘  │
│  IDEAS            │  tags: [esp32] [lstm] [+]  ● saved │  [Copy] [Save]   │
│  • idea a    ⬤    │  ────────────────────────────────  │  [Export .md]    │
│  • idea b         │  [✨ Summarize ⌃↵] [mode ▾]  [⚙]   │  history: 3 ▾    │
│                   │  💡 Suggestion: "task" (Dismiss)   │                  │
└───────────────────┴─────────────────────────────────────┴──────────────────┘
  status: saved · ollama/qwen3.5:0.8b · 1,204 ideas · FTS ready
```

**Changes**:
- Search box: real `<input>`, focused by `Ctrl+K`, shows recent on empty query
- Model picker: moved to distillation header (contextual)
- Save indicator: dot pulses while saving, solid when saved
- Triage chip: inline with save-state, "Dismiss" = hide for this session; "Don't suggest again" = per-idea preference
- Empty distillation: shows actionable hint ("Press ⌃↵ to distill this idea")

---

## 5. Settings — Progressive Disclosure

### Current: Flat list of all sections
### New: Tiered with live preview

```
┌────────────────────────────────────────────────────────────┐
│  Settings                                          [Done]  │
├────────────────────────────────────────────────────────────┤
│  ▸ Hotkeys              Quick Capture: Super+I   [Change]  │  ← Tier 1: Essentials
│  ▸ Dictation            Hold: Super+Shift+D      [Change]  │
│  ▸ Model & Provider     ollama · qwen3.5:0.8b    [Test]    │
│  ▸ Appearance           Follow Omarchy: ON       [Reload]  │
│                                                             │
│  ────────────────────────────────────────────────────────  │
│  ▸ Advanced             (click to expand)                 │  ← Tier 2: Power
│     Export path, autosave delay, FTS rebuild, logs        │
└────────────────────────────────────────────────────────────┘
```

**Tier 1 (always visible)**: Hotkeys, Dictation, Model, Appearance — 80% of users only need these
**Tier 2 (collapsible)**: Export, performance, debugging, data management

**Live preview**: Changing "Follow Omarchy" or model applies immediately; toast confirms.

---

## 6. Onboarding — First-Run Experience

```
┌────────────────────────────────────────────────────────────┐
│  ✦ Welcome to Spark                                        │
│                                                             │
│  Capture → Distill → Ship                                   │
│  A native Linux idea-capture + one-click LLM summarizer.   │
│                                                             │
│  [Continue]                                                 │
└────────────────────────────────────────────────────────────┘
         │
         ▼
┌────────────────────────────────────────────────────────────┐
│  Your shortcuts                                            │
│                                                             │
│  Quick Capture    Super+I     [Press to record…]           │
│  Dictation        Super+Shift+D  [Press to record…]        │
│                                                             │
│  [Skip]                    [Continue]                       │
└────────────────────────────────────────────────────────────┘
         │
         ▼
┌────────────────────────────────────────────────────────────┐
│  Try it now                                                │
│                                                             │
│  Press Super+I anywhere. Type something. Press Ctrl+Enter. │
│  [I'll try it]              [Open main window]             │
└────────────────────────────────────────────────────────────┘
```

- Runs once per profile (stored in settings `onboarding_completed: true`)
- Each step has a tiny animated desktop illustration (like Zero-Friction Tasks)
- Shortcut recording uses the portal inline — user presses keys, sees them registered
- "I'll try it" closes onboarding, triggers global capture immediately

---

## 7. Micro-Interactions & Polish

| Interaction | Current | New |
|-------------|---------|-----|
| **Autosave indicator** | Text "saved/saving" | Pulsing dot (● → ● animated) + tooltip timestamp |
| **Summarize button** | Pulse animation | Pulse + "◼ Stop" label while streaming |
| **Dictation mic** | Color change | Pulsing ◼ + timer + status text |
| **Capture open** | Instant | 120ms slide-in from center, focus textarea |
| **Capture close** | Instant | 100ms fade, focus returns to origin app |
| **Empty distillation** | "No summary yet" | "Press ⌃↵ to distill this idea" + mode hint |
| **Empty idea list** | Blank | "New idea? Press Ctrl+N or Super+I" |
| **Search empty** | Blank | Recent 5 ideas + "Type to search…" |
| **Toast** | Bottom center | Top-right stack, swipe to dismiss, action buttons |
| **Keyboard hints** | Only in Settings table | Inline in palette, tooltips, menu rows |

---

## 8. Accessibility & Reduced Motion

- `prefers-reduced-motion`: All animations disabled, instant transitions
- `prefers-contrast`: Border widths doubled, focus rings 3px
- Full keyboard navigation: Tab order logical, arrow keys in lists, Escape everywhere
- Screen reader labels on all icon buttons, live regions for streaming/saving status

---

## 9. Implementation Phases

### Phase 1: Unified Hotkey Manager (Rust)
- Replace dual system with single `HotkeyManager` managing 3 shortcuts via portal
- Settings UI: show current bindings, "Change" opens portal config per action
- Remove `install-hotkey.sh` (no longer needed)

### Phase 2: Capture Window Overhaul
- Clipboard paste on `Shift+Super+I`
- Draft persistence on close
- Consistent recording UI with main window
- Keyboard navigation (Tab cycle, Enter defaults)

### Phase 3: Main Window Refinements
- Real search input with empty-state recent items
- Model picker moved to distillation header
- Improved triage chip with per-idea dismiss
- Save indicator as pulsing dot

### Phase 4: Settings Progressive Disclosure
- Tiered sections with collapsible Advanced
- Live preview on changes
- Onboarding modal (first run only)

### Phase 5: Polish & Accessibility
- Reduced motion support
- Toast stack redesign
- Focus management on capture open/close
- ARIA labels, live regions

---

## 10. Acceptance Criteria

- [ ] `Super+I` opens capture from anywhere (browser, terminal, game) in <50ms
- [ ] Capture window: type → `Ctrl+Enter` saves to Inbox + summarizes in background
- [ ] `Shift+Super+I` pastes clipboard into capture textarea
- [ ] Dictation: `Super+Shift+D` hold-to-talk works, releases transcribe
- [ ] Dictation: `Super+Alt+D` toggle works, press again transcribes
- [ ] All shortcuts configurable in Settings → Hotkeys via portal UI
- [ ] Shortcuts persist across Spark restarts, OS reboots
- [ ] First-run onboarding teaches shortcuts, lets user record them
- [ ] Search (`Ctrl+K`) shows recent ideas on empty query
- [ ] Autosave indicator is a pulsing dot with timestamp tooltip
- [ ] Triage suggestion dismissible per-idea, per-session
- [ ] All animations respect `prefers-reduced-motion`
- [ ] No Hyprland config modified; pure portal-based