<div align="center">

<img src="docs/icon.svg" width="128" height="128" alt="VolumeWizard icon">

# VolumeWizard

**A per-app volume mixer for the macOS menu bar.**

Turn WhatsApp down, push Chrome up, mute Music —<br>
every app on its own slider, changing as you drag.

![macOS 14.2+](https://img.shields.io/badge/macOS-14.2%2B-000000?logo=apple&logoColor=white)
![Rust](https://img.shields.io/badge/Rust-2021-B7410E?logo=rust&logoColor=white)
![Dependencies](https://img.shields.io/badge/dependencies-0-2EA043)
![Tests](https://img.shields.io/badge/tests-78%20passing-2EA043)

[Quick start](#quick-start) · [Using it](#using-it) · [How it works](#how-it-works) · [Good to know](#good-to-know) · [Tests](#tests)

<br>

<img src="docs/panel-dark.png" width="320" alt="VolumeWizard panel in dark mode">
&nbsp;&nbsp;&nbsp;
<img src="docs/panel-light.png" width="320" alt="VolumeWizard panel in light mode">

</div>

<br>

macOS has one volume for everything. VolumeWizard gives every app its own.

## Why you'll like it

| | |
| --- | --- |
| 🎚️ **One slider per app, 0–200%** | Lower it, mute it, or boost it past normal. |
| ⚡ **Changes as you drag** | Volume is applied at the last step before the speakers, with a short glide so fast drags never click. |
| 🧩 **One row per app, not per process** | Browser helpers and WebKit services are folded into the app you actually see, with its real icon and name. |
| 🍃 **Leaves untouched apps alone** | An app at 100% plays through its normal path. VolumeWizard steps in only for apps you adjust, and steps back out when you return them to 100%. |
| 🪶 **Native and tiny** | Pure Rust talking straight to Core Audio and AppKit. Zero dependencies, one small binary, no kernel extension, no virtual audio driver. |
| 🚪 **Quit and it's gone** | Quit, Ctrl-C or **Reset All** destroys every tap, and audio is back to normal instantly. |

## Quick start

You need **macOS 14.2 or newer** and a [Rust toolchain](https://rustup.rs).

```bash
git clone https://github.com/YakinRubaiat/volume-wizard.git && cd volume-wizard
./bundle.sh
open target/VolumeWizard.app
```

A mixer icon appears in the menu bar. Click it and drag a slider.

> [!IMPORTANT]
> The first time you move a slider, macOS asks to allow **audio recording** —
> that is how an app's sound can be routed through VolumeWizard. Allow it.
> Until you do, the app you adjusted is silent and the panel tells you so; it
> recovers by itself a few seconds after you allow.
>
> Never got asked? System Settings → Privacy & Security → Screen & System
> Audio Recording → **System Audio Recording Only**.

## Using it

| Do this | What happens |
| --- | --- |
| Drag a slider | That app's volume follows, 0–200%. There is a detent at 100%. |
| Click the speaker icon | Mute or unmute, remembering the level. |
| Drag a muted slider | Unmutes. |
| **Reset All** | Every app back to normal, all taps released. |
| **Quit** | Restores audio and exits. |

Above 100% the percentage turns orange: you are amplifying, and loud material
can clip.

<details>
<summary><b>Prefer the terminal?</b></summary>

<br>

```bash
./target/release/volumewizard list             # apps playing audio right now
./target/release/volumewizard set chrome 30    # hold Chrome at 30% until Ctrl-C
./target/release/volumewizard wizard           # interactive text mixer
```

Names match by case-insensitive substring, so `chrome` finds "Google Chrome".
The terminal modes need the same audio-recording permission, granted to your
terminal app.

</details>

## How it works

macOS 14.2 added the Core Audio **process tap** API. VolumeWizard uses it to
take over one app's audio, scale it, and play it back:

```mermaid
flowchart LR
    A["App audio"] -->|"muted process tap"| B["Private<br>aggregate device"]
    B -->|"IOProc<br>(real-time thread)"| C["Ring buffer"]
    C -->|"AudioQueue<br>callback"| D["× your volume"]
    D --> E["Speakers"]
```

- **Muted tap** — the app's own output is silenced; its audio flows only into
  the tap.
- **Ring buffer** — hands audio from the capture thread to the playback
  thread, and is trimmed if it backs up so latency can't creep.
- **Volume last** — the gain is applied at the *end* of the chain and glided
  over one buffer. That is what makes the slider feel immediate: a change
  does not wait behind audio that is already queued.

<details>
<summary><b>Project layout</b></summary>

<br>

| File | Role |
| --- | --- |
| `src/ffi.rs` | Core Audio / AudioQueue bindings and a minimal Objective-C runtime bridge |
| `src/procs.rs` | Finds audio-playing processes and groups them into apps |
| `src/node.rs` | The per-app engine: tap → ring buffer → gain → playback |
| `src/ring.rs` | Ring buffer between the capture and playback threads |
| `src/ui.rs` | Menu-bar item and popover, built in AppKit through raw FFI |
| `src/main.rs` | Entry point and terminal modes |
| `bundle.sh` | Wraps the binary in `VolumeWizard.app` |

Why a `.app` at all? macOS only shows the audio-recording prompt for a bundle
that declares `NSAudioCaptureUsageDescription`. A bare binary gets no prompt
and its taps receive silence.

</details>

## Good to know

- **Apps in a call can be lowered, not boosted.** During a voice or video
  call macOS turns down all *other* audio. Once VolumeWizard re-plays a call
  app's sound, macOS counts it as "other" and ducks it — by more than 200%
  can win back. Lowering and muting work as usual.
- **A tapped app has a small delay** (a few buffers of audio), so video
  lip-sync can be very slightly off while an app is adjusted. At 100% there
  is no delay, because there is no tap.
- **The first move on an app has a brief pause** while macOS creates the tap.
- **Apps appear only while they are playing audio**, or while you have them
  adjusted.
- **Rebuilding re-asks for permission.** The bundle is ad-hoc signed, so
  macOS treats each build as a new app.
- **Changed output device?** Hit **Reset All** and set your levels again.

## Tests

```bash
cargo test --release
```

78 tests, none of which touch your audio:

| Area | What is checked |
| --- | --- |
| **Engine** | Hand-built Core Audio buffers pushed through capture → ring buffer → playback: stereo, mono, surround and planar layouts, gain at every slider position, measured loudness rising at every step from 100% to 200%, click-free glides, mute, long gapless streams, catch-up after a stall, capture and playback on separate threads. |
| **Ring buffer** | Ordering, overflow, underrun, wrap-around, randomized read/write sizes, concurrent access. |
| **App detection** | Helpers resolving to their app, name clean-up, one row per app, never listing itself. |
| **End to end** | The real binary: command-line behaviour, and the panel rendered to PNG and checked for size at 0–20 rows, in light and dark. |

<details>
<summary><b>Debugging tools</b></summary>

<br>

- `volumewizard snapshot out.png [dark] [demo | rows=N]` renders the panel to
  an image without showing it — handy for checking layout changes.
- Failures to start a tap are written to `~/Library/Logs/VolumeWizard.log`.
- Run with `VW_DEBUG=1` for per-second engine stats in that log.

</details>

---

<div align="center">
<sub>Built in Rust on the Core Audio process tap API.</sub>
</div>
