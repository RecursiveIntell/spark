<p align="center">
  <img src="public/icon-192.png" alt="Spark icon" width="96" height="96">
</p>

<h1 align="center">Spark</h1>

<p align="center">
  <strong>Catch a thought the moment you have it. Distill it with a model you run yourself.</strong>
</p>

<p align="center">
  <img alt="Platform: Linux" src="https://img.shields.io/badge/platform-Linux-2b3137">
  <img alt="Tauri 2" src="https://img.shields.io/badge/Tauri-2-24c8db">
  <img alt="Rust 1.89+" src="https://img.shields.io/badge/Rust-1.89%2B-de6145">
  <img alt="TypeScript" src="https://img.shields.io/badge/TypeScript-5-3178c6">
  <img alt="Status: early, source only" src="https://img.shields.io/badge/status-early%2C%20source%20only-798186">
</p>

Spark is a local-first Linux desktop app for idea fragments. You type or dictate a
note, Spark saves it as you go, and one key turns a pile of half-formed thoughts into
a clean summary, an outline, a critique or a list of next actions. Notes live in a
SQLite file on your machine. The default model is a local [Ollama](https://ollama.com)
server, and hosted models are used only if you add one and pick it.

It is built with Tauri v2 and Rust, with a plain TypeScript frontend and no UI framework.

> [!NOTE]
> Spark is early software, published as source. There is no packaged release yet,
> and it has been developed and used on one desktop (Omarchy, which is Arch Linux
> with Hyprland). See [Status](#status) for what has and has not been tried.

## Contents

- [What it does](#what-it-does)
- [Status](#status)
- [Requirements](#requirements)
- [Build and run](#build-and-run)
- [Using Spark](#using-spark)
- [Models and providers](#models-and-providers)
- [Dictation](#dictation)
- [Global shortcuts](#global-shortcuts)
- [Phone and iPad](#phone-and-ipad)
- [Your data](#your-data)
- [Development](#development)
- [Project layout](#project-layout)
- [License](#license)

## What it does

| | |
|---|---|
| **Capture** | A keyboard-first editor with autosave, plus a small Quick Capture window you can open from a global shortcut, the tray, or `spark --capture`. |
| **Capture from anywhere** | `scripts/spark-cli "idea text"` (or piped stdin) sends a note to the running app from a terminal, a script or an agent, and waits for a receipt. |
| **Organize** | Clusters for related notes, tags, pins, and full-text search (SQLite FTS5) with **Ctrl+K**. |
| **Summarize** | Six modes: Distill, Structure, Cluster, Thread, Critique and Next actions. Output streams in live and can be stopped. Each summary records the model, the prompt version and a hash of the exact input. |
| **Follow-up questions** | Ask questions about a single idea in a conversation under its summary. Only that idea and the last few turns are sent to the model. |
| **Notebook AI** | Distill or ask a question across many notes at once, scoped to a cluster. Spark shows which notes were read and which were left out. |
| **Dictate** | Record with your microphone and transcribe on your own machine with voxtype. |
| **Phone and iPad** | The desktop app can serve its interface to your own devices over your Tailscale network. You pair each device yourself. |
| **Export** | Save any idea as Markdown. |
| **Fit in** | A system tray icon with close-to-tray, and an optional match to the Omarchy theme palette. |

## Status

Spark is a working app on its main branch. Treat it as a personal tool that is being
opened up, not as a finished product.

**Checked by automated tests, and by running the app on a virtual display with a stand-in model:**

- Notes, clusters, search, autosave and save-conflict handling.
- Summaries, including stopping a run and running it again.
- Quick Capture and `spark-cli`.
- The web app's pairing, sync and summaries, using a stand-in for Tailscale.
- Keyboard and screen-reader paths through the main window.

**Not yet tried end to end, so expect rough edges:**

- The phone web app over a real Tailscale network with real HTTPS certificates.
- iPhone and iPad Safari, including the Home Screen install.
- Dictation accuracy. Recording and transcribing works on the development desktop, but accuracy has not been measured.
- Summary quality with any particular model.
- Desktops other than Hyprland. Shortcut assignment is written for Hyprland, and other desktops go through the XDG portal, which is less tested.
- Other Linux distributions. The build is defined for Ubuntu 24.04 in CI, and day-to-day use has been on Arch.

**Not done:**

- No packaged release. The Tauri bundle targets (AppImage, deb, rpm) are configured, but nothing is published and there is no version tag.
- No first-run setup. You configure a provider and shortcuts in Settings yourself.
- No system keyring. Provider API keys are stored in the local database file (see [Your data](#your-data)).
- No native mobile app. The phone route is the web app, which needs the computer on and running Spark.
- No Windows or macOS support.

Earlier versions had a "Hey Spark" wake word. It was removed in December 2026 and is
not part of the app.

## Requirements

- Linux with a desktop session.
- Rust stable, 1.89 or newer.
- Node.js 22 and npm.
- The system libraries Tauri v2 needs. On Ubuntu 24.04:

  ```bash
  sudo apt-get install -y build-essential curl wget file libssl-dev patchelf \
    libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev librsvg2-bin \
    libxdo-dev libasound2-dev
  ```

  On other distributions, install the equivalents listed in the
  [Tauri prerequisites](https://tauri.app/start/prerequisites/).

Optional, depending on what you use:

- [Ollama](https://ollama.com) for local summaries.
- PipeWire's `pw-record` and voxtype for dictation.
- [Tailscale](https://tailscale.com) for the phone and iPad web app.

## Build and run

```bash
git clone https://github.com/RecursiveIntell/spark.git
cd spark
./run.sh
```

`run.sh` installs the npm packages on first use, builds the frontend and a release
binary, and launches it. Later runs rebuild only when a source file has changed.

| Command | What it does |
|---|---|
| `./run.sh` | Build if needed, then launch. |
| `./run.sh --rebuild` | Force a release rebuild, then launch. |
| `./run.sh --no-build` | Launch the existing binary without building. |
| `./run.sh --dev` | Development mode with Vite hot reload. |

The binary lands at `src-tauri/target/release/spark`. Nothing is installed system-wide.
Other arguments are passed on to Spark, for example `./run.sh --capture`.

## Using Spark

Write in the editor and Spark saves as you type. Pick a summary mode and press
**Ctrl+Enter**. The summary streams into the pane beside your note, and earlier
summaries stay in its history.

| Keys | Action |
|---|---|
| **Ctrl+N** | New idea |
| **Ctrl+Enter** | Summarize the open idea (in Quick Capture: save and summarize) |
| **Ctrl+1** to **Ctrl+6** | Choose a summary mode |
| **Ctrl+K** | Search |
| **Ctrl+S** | Save now |
| **Ctrl+Shift+C** | Copy the summary |

The summary modes:

| Mode | What you get |
|---|---|
| **Distill** | What it is, the core claim, the key parts and the main open question, in under 180 words. |
| **Structure** | The same content under four headings: Goal, Components, Open questions, Next step. |
| **Cluster** | Related fragments combined into a named initiative, with a pitch and a first experiment. |
| **Thread** | A draft social thread, with any claim that lacks evidence marked. |
| **Critique** | The weakest assumption, the missing proof and what would falsify the idea, quoted from your own text. |
| **Next actions** | Up to seven ordered steps, each with a way to know it is done. |

**From a terminal:**

```bash
./scripts/spark-cli "an idea to capture"
echo "idea text" | ./scripts/spark-cli
./scripts/spark-cli --summarize "capture this and distill it"
./scripts/spark-cli --no-show "capture without raising the window"
```

Spark must be running. The command exits non-zero if Spark does not confirm the save.

**Suggest kind** is an optional tool, off by default, under **Settings → Optional
tools**. It asks a small local model whether a capture looks like an idea, a todo, a
question or a claim. It only suggests and never moves or changes a note. It needs the
`tev1:0.8b` and `tev1:4b` models in a local Ollama that provides the `/v1/systemone`
endpoint.

## Models and providers

Open **Settings → LLM providers** to choose where summaries run.

- **Ollama (local)** is the default, at `http://127.0.0.1:11434`. Pull a model with `ollama pull <model>` and pick it in Spark.
- **NVIDIA NIM** is included as a preset. It needs your own API key.
- **Any OpenAI-compatible endpoint** can be added with its base URL and key.

A hosted provider is contacted only when you select it and run a summary. Plain `http`
is allowed only for loopback addresses, other addresses must be `https`, and
cross-origin redirects are refused.

## Dictation

Click the microphone button to record, and click again to stop and transcribe. Spark
records with `pw-record` and runs `voxtype transcribe` on the file, so speech stays on
your machine. The temporary recording is deleted on stop, on error and on quit.

Dictation needs a working voxtype setup. Set `SPARK_VOXTYPE_BIN` if Spark should use a
voxtype binary other than the one on `PATH`.

## Global shortcuts

Assign global shortcuts in **Settings → Global shortcuts** for Quick Capture and for
dictation (hold to talk, or toggle).

- **On Hyprland,** Spark writes only its own marked lines in `~/.config/hypr/bindings.lua`, checks the result against the running compositor, and restores the file byte for byte if the reload fails. Numpad keys are bound by physical position, so they behave the same with NumLock on or off.
- **On other desktops,** Spark uses the XDG GlobalShortcuts portal where the desktop supports it.
- `scripts/install-hotkey.sh` is an optional alternative that adds a single **Super+Alt+I** binding for Quick Capture on Hyprland, and `--remove` takes it out. Use one or the other for Quick Capture, not both.

## Phone and iPad

Spark can serve its own interface to your phone or iPad over your Tailscale network.
Nothing is reachable from the public internet: the page is published only inside your
tailnet, over HTTPS, and you pair every device yourself on the computer.

> [!IMPORTANT]
> In testing this has run against a stand-in for Tailscale. It has not yet been
> confirmed on a real tailnet or on a real iPhone or iPad.

<details>
<summary><strong>One-time setup</strong></summary>

1. Install Tailscale on the computer and on the phone or iPad, signed in to the same tailnet. `tailscale status` on the computer should list both.
2. In the Tailscale admin console, under **DNS**, turn on **MagicDNS** and **HTTPS Certificates**. Spark's address is your machine's MagicDNS name, for example `https://<machine>.<tailnet>.ts.net:8444/`.
3. Let your user run `tailscale serve` without sudo (Spark calls it for you):

   ```bash
   sudo tailscale set --operator=$USER
   ```

4. In Spark on the computer, open **Settings → Phone & iPad** and choose **Turn on**. Settings then shows the address. Spark publishes it with `tailscale serve --bg --https=8444` and listens only on the computer's tailnet address (port 8445). **Turn off** removes the published address and stops the listener.

If **Turn on** stops with a message about HTTPS certificates or Serve not being
enabled, open the admin link in that message, turn the feature on, and try again. If
Tailscale isn't connected yet when Spark starts (common right after login), Spark
keeps trying in the background for about ten minutes.

</details>

<details>
<summary><strong>Pairing a device</strong></summary>

Each device gets its own key, made on the device and never sent anywhere, so a copied
link or token doesn't work on another device. Pair in either of two ways:

- **QR code:** type a name for the device in Settings, choose **Show QR code**, and scan it with the phone's camera within 5 minutes.
- **On the device:** open the Spark address in a browser. The page shows a six-digit code. In Settings on the computer, check that the same code is listed under **Devices asking to pair**, name the device, and choose **Approve**.

To put Spark on the Home Screen, open the address in Safari, tap **Share → Add to
Home Screen**, then open the new icon. iOS gives an installed app its own storage, so
the Home Screen app pairs once more with the six-digit code.

Devices stay paired until you choose **Revoke** in Settings.

</details>

**What works on the phone**

- Writing, editing, pinning, tagging, searching and deleting ideas, and switching clusters. Changes made on one device show on the other when you return to it.
- Summaries, follow-up questions and Notebook AI. They run on the computer with its providers, and API keys never leave the computer.
- Dictation with the phone's microphone. The recording is sent to the computer and transcribed there, so it needs dictation working on the computer.
- Exporting an idea as Markdown through the share sheet.

Adding or removing a provider, or changing a provider's address, is only possible on
the computer. The computer must be on, awake and running Spark for the phone to reach it.

## Your data

- Notes, summaries and settings are in one SQLite file, `~/.local/share/spark/spark.db`. The folder (`0700`) and the file (`0600`) are readable only by you.
- **Provider API keys are stored in that same file, not in a system keyring.** They are sent only to the provider address you configured.
- The capture and shortcut sockets in that folder are owner-only.
- Markdown exports go to `~/Markdown/spark/`.
- Spark has no telemetry and no account. It contacts only the model provider you select and, if you turn the web app on, Tailscale on your own machine.

## Development

```bash
npm ci
npm test
npm run build

cd src-tauri
cargo test --lib
cargo clippy --all-targets -- -D warnings
```

`cargo test --lib` skips the tests that need a live microphone, voxtype or a running
Ollama. Those are marked ignored and are run by hand on a machine that has them. The
same checks are defined for GitHub Actions in `.github/workflows/ci.yml` and for
CircleCI in `.circleci/config.yml`.

Hardware-accelerated compositing in WebKit is turned off at startup, because the
WebKit GPU process crashed on the development machine. Set
`SPARK_WEBKIT_COMPOSITING=1` before launching to leave it on.

`DESIGN.md`, `UX-DESIGN.md` and the files under `docs/` are design notes, plans and
audits from different points in the project. Each describes the code as of its own
date, and several describe plans that changed or were dropped. Where one of them
disagrees with this README, the README describes the current code.

Issues and pull requests are welcome. Small, focused changes that say how they were
checked are the easiest to review.

## Project layout

```
src/                 frontend: TypeScript, one stylesheet, no UI framework
src-tauri/src/       Rust backend
  db.rs              SQLite storage, search, settings
  llm.rs, prompts.rs providers, streaming, summary prompts
  followup.rs        follow-up questions about one idea
  realize.rs         Notebook AI (reads across many notes)
  stt.rs             dictation (pw-record and voxtype)
  hypr_keys.rs       Hyprland shortcut bindings
  bridge*.rs         phone and iPad web app over Tailscale
  decisions.rs       optional "Suggest kind"
scripts/             spark-cli and the optional hotkey installer
tests/               frontend tests (node --test)
docs/                dated design notes, plans and audits
```

## License

No license file has been added yet. `src-tauri/Cargo.toml` names MIT in its package
metadata, but until a `LICENSE` file is in the repository, please ask before reusing
the code.
