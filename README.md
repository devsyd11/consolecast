<div align="center">

<img src="assets/consolecast-256.png" alt="ConsoleCast logo" width="128">

# ConsoleCast

**Stream your PS5 or PS4 to every platform at once. No capture card needed.**

![Platform](https://img.shields.io/badge/Windows%20%7C%20macOS-0a0a0b?style=for-the-badge&label=Runs%20on&labelColor=27272a)
![Consoles](https://img.shields.io/badge/PS5%20%7C%20PS4-c5f04a?style=for-the-badge&label=Consoles&labelColor=27272a)
![Built with Rust](https://img.shields.io/badge/Rust-0a0a0b?style=for-the-badge&logo=rust&label=Built%20with&labelColor=27272a)
[![License](https://img.shields.io/badge/AGPL--3.0-c5f04a?style=for-the-badge&label=License&labelColor=27272a)](LICENSE)

Facebook Live · Twitch · YouTube · Kick · any RTMP server

[Features](#features) · [Quick start](#quick-start) · [Guide](#guide) · [Tips](#tips) · [Build it](#building-from-source) · [License](#license)

<br>

<img src="docs/demo.gif" alt="A tour of ConsoleCast: Get started leads from the first picture to a live stream, with a framed webcam and a scene change on the way" width="860">

<sub>A first stream, start to finish. It streams a computer screen to a test server; the game is a made-up one, and a test picture stands in for the webcam.</sub>

</div>

## Why ConsoleCast

ConsoleCast connects to your PlayStation over your home network with Remote
Play, adds your webcam, voice and overlays, and sends the result to every
platform you turned on. You keep playing on your TV with your controller as
usual.

- **No extra hardware.** Your console and your computer are enough.
- **All platforms at once.** Each one gets its own stream at its own bitrate.
  If one drops, the others stay live.
- **Made for beginners.** A *Get started* list leads you to your first stream,
  and one big button always shows the next step.

## Features

| Feature | What you get |
|---|---|
| 🎮 **Any console** | PS5 and PS4 over Remote Play, or any console or PC through a capture card. You can also stream a computer screen. |
| 📡 **Multistreaming** | Facebook, Twitch, YouTube, Kick and custom RTMP, together or one at a time. |
| 🎥 **Framed webcam** | Neon, Gamer HUD, Circle, Glitch, Arcade and Esports frames, your own PNG frames, green screen and colour looks. |
| 🎙️ **Clear voice** | Noise suppression, noise gate, compressor and limiter, and game sound that drops while you talk. |
| 🎬 **Scenes** | *Starting soon*, *Gameplay*, *Be right back* and *Ending* are ready to use, with fades, slides, wipes and stingers. |
| 💬 **Chat and alerts** | Twitch chat and alerts on stream, without logging in. Streamlabs and StreamElements work as web pages. |
| 🎵 **Sounds and music** | A soundboard with hotkeys, and background music that turns itself down while you talk. |
| ⏺️ **Recording and replays** | Save the whole session, or only the great moment that just happened. |
| 📱 **Phone remote** | Go live, switch scenes and play sounds from your phone. |
| ⚡ **Runs on your GPU** | NVENC, AMD AMF, Intel QSV and Apple VideoToolbox. |

## How it works

```mermaid
flowchart LR
    C["PS5 or PS4"] -- "Remote Play" --> A["ConsoleCast"]
    W["Webcam and microphone"] --> A
    S["Scenes, chat, sounds"] --> A
    A -- "GPU encoding" --> F["Facebook"]
    A --> T["Twitch"]
    A --> Y["YouTube"]
    A --> K["Kick"]
    A --> R["Custom RTMP"]
```

1. **Connect.** ConsoleCast finds your console on the network, wakes it from
   rest mode if needed, and starts a Remote Play session.
2. **Watch.** The preview shows exactly what will go out. The PS5's "Remote
   Play connected" message is kept off the stream.
3. **Add yourself.** Your webcam goes into the frame you picked, and your
   microphone is mixed into the game sound.
4. **Go live.** Each platform gets its own encoder and its own bitrate (Twitch
   is capped at its 6 Mbps limit). If the console drops, viewers see a
   "Reconnecting" card until it's back.

> [!NOTE]
> Picture quality depends on the console. A PS5 or PS4 Pro can send up to
> 1080p over Remote Play; a standard PS4 or PS4 Slim sends up to 720p.

## Quick start

### 1. Get ConsoleCast

Download the installer for your computer from
[Releases](https://github.com/devsyd11/consolecast/releases). FFmpeg is
included, so there's nothing else to install.

- **Windows 10 or 11:** run the file ending in `Setup.exe`. If you see "Windows
  protected your PC", click **More info**, then **Run anyway**.
- **Mac with an M-series chip, macOS 15 or later:** open the `.dmg` and drag
  ConsoleCast to Applications. The first time, macOS blocks it: go to **System
  Settings → Privacy & Security** and click **Open Anyway**. There's no download
  for Intel Macs yet.

You see these warnings because the installers aren't signed with a paid
certificate yet. You can also [build it from source](#building-from-source).

### 2. Link your console (once)

1. On the **Stream** screen, click **Set up your console**, then **Sign in to
   PlayStation**.
2. Sign in on Sony's page, which opens in a small window. When you're done, it
   closes by itself. ConsoleCast never reads or saves your password.

   If the page doesn't work there, click **Use my browser instead**: sign in
   with your browser, then copy the address of the page you land on (it starts
   with `remoteplay.dl.playstation.net`), paste it into the box and click
   **Finish sign-in**.
3. Turn on Remote Play on the console and get its 8-digit code:

   | Console | Where to find it |
   |---|---|
   | **PS5** | **Settings → System → Remote Play**: turn on **Enable Remote Play**, then select **Link Device** |
   | **PS4** | **Settings → Remote Play Connection Settings**: turn on **Enable Remote Play**, then select **Add Device** (system software 7.0 or later) |

4. Pick **PS5** or **PS4** in ConsoleCast, type the console's IP address and
   the code, and click **Pair**.

### 3. Add a platform

Open **Platforms** and paste the stream key for each one you use:

| Platform | Where to find the key |
|---|---|
| Facebook | Live Producer → Streaming software |
| Twitch | Creator Dashboard → Settings → Stream |
| YouTube | YouTube Studio → Create → Go live |
| Kick | Dashboard → Settings → Stream URL & Key (paste both) |
| Custom RTMP | Any `rtmp://` or `rtmps://` address |

### 4. Go live

Connect the console, wait for the **Ready check** to show 4 of 4, and click
**Go live**. On Facebook, press **Go live** in Live Producer too, to make the
video public.

## Guide

The sidebar has what you need to stream under **Set up** (Stream, Console,
Platforms, Camera & mic) and the extras under **Make it yours** (Scenes,
Sounds, Chat & alerts), with **Settings** at the bottom. Click a topic below
to open it.

<details>
<summary><b>More than one console, and rest mode</b></summary>

<br>

Open **Console** and use **Add a console** for each PS5 or PS4, then pick the
one to stream from. ConsoleCast shows whether each console is ready or in rest
mode, and follows one that gets a new IP address from your router.

To let ConsoleCast wake a console, turn on *Stay Connected to the Internet*
and the option to turn it on from the network:

- **PS5:** Settings → System → Power Saving → Features Available in Rest Mode
- **PS4:** Settings → Power Saving Settings → Set Features Available in Rest
  Mode

</details>

<details>
<summary><b>Capture cards and computer screens</b></summary>

<br>

Under **Video from** on the Stream screen, pick **Capture card** to stream any
console or PC through a capture card (choose the card, and its audio device as
the game sound), or **Screen** to stream one of this computer's screens (with
Stereo Mix or VB-Cable as the sound). Then press **Start**; everything else
works as with a console.

</details>

<details>
<summary><b>Camera and microphone</b></summary>

<br>

- **Camera.** Pick your webcam and a frame (Neon, Gamer HUD, Circle, Glitch,
  Arcade or Esports) in one of six colours, with your gamertag and an optional
  second line on a name plate. Put it in a corner at size S, M or L, or drag it
  anywhere on the preview and drag its corner to resize it.
- **Green screen and colour.** Remove a green, blue or any other coloured
  background behind you (with a frame of None you float over the game),
  correct brightness, contrast and saturation, and give the camera a colour
  look from a `.cube` LUT file.
- **My PNG** uses your own frame: add a PNG with a see-through middle (or drop
  one on the window) and ConsoleCast fits your camera into it. Frames are kept
  in the `frames` folder next to `config.json`.
- **Microphone.** Your voice is mixed with the game audio for every platform.
  Noise suppression, lowering the game while you talk and a voice delay (to
  line up with the console's picture) are on the same screen, with a noise
  gate, compressor, limiter, and bass and treble. **Ctrl + Alt + M**
  (**Control + Option + M** on a Mac) mutes and unmutes it from any app.
- **Other sounds** mixes more audio devices into the stream, each with its own
  volume and mute. For the computer's own sound, use Stereo Mix or VB-Cable
  (Windows) or BlackHole (Mac).
- **Headphones** plays the stream's sound on this computer: the game, your
  voice, and music, clips and other sounds, each switched on or off. Without a
  console connected it plays your clips and music, to try them out. It warns
  you when a captured device (Stereo Mix, say) would send it back into the
  stream.

While live, the frame, colour and gamertag change right away; the corner and
size apply the next time you go live. On a Mac, allow ConsoleCast to use the
camera and microphone when macOS asks.

</details>

<details>
<summary><b>Scenes, overlays and transitions</b></summary>

<br>

ConsoleCast starts with *Starting soon*, *Gameplay*, *Be right back* and
*Ending*; add, rename or delete your own. Each scene can have:

- **Text, a clock and pictures** (PNG, JPG…). Drag them on the preview to move
  them, and change size, colour and backing on the right.
- **Web pages:** a Streamlabs or StreamElements alert box or chat widget, a
  YouTube or Kick chat popout, or any page. It shows with a see-through
  background and moves about 10 times a second. Pages keep running when their
  scene isn't showing, so alerts stay connected. This needs Edge or Chrome
  installed, and pages' sounds aren't played.
- **Videos:** an intro clip, a looping background or a see-through animation
  (WebM or MOV with transparency), with its sound. Set its size and volume,
  whether it loops, disappears or stays at the end, and whether it starts over
  when its scene shows. Videos play at up to 30 pictures a second.
- **What's behind them:** the game, or a colour or picture that hides it.
- **Camera and game sound,** each on or off for the scene.
- **A hotkey** that switches to it from any app.
- **A transition:** a cut, fade, slide, wipe or stinger (a video that plays
  over the change), and how long it takes. Set one for all scenes, or give a
  scene its own. The camera and the game's sound fade along with it.

Switch scenes with the buttons under the Stream screen's preview, on the
Scenes screen, or with their hotkeys. In **Studio mode** you can pick a scene
and get it ready while the stream keeps the current one, then press
**Switch**. Scenes show on the stream, in recordings and in replays. While
live, changes show right away. If no scene had a cover or overlays when you
went live, they join the next time you go live.

</details>

<details>
<summary><b>Twitch chat and alerts</b></summary>

<br>

- **Chat:** type your channel under **Chat & alerts** to read your chat there
  (no login needed), and add a Chat overlay to show the latest messages on
  stream. Messages that moderators remove disappear from it too.
- **Alerts:** add an Alerts overlay and new subs, gifted subs, raids and bits
  pop up on stream, one after another. Pick which ones to show, give each kind
  its own sound, and try each with its test button.

</details>

<details>
<summary><b>Soundboard and music</b></summary>

<br>

- **Soundboard:** add sound files and play them with a click, a hotkey for
  each, or from your phone.
- **Music:** a list of songs that plays round and round, with shuffle. It can
  turn itself down while you talk. Only use music you're allowed to stream.

They go into the stream, recordings and replays while your console (or
capture) is connected.

</details>

<details>
<summary><b>Recording and replays</b></summary>

<br>

On the Stream screen, once the console is connected:

- **Record** saves what viewers see to an MP4 or MKV file (in
  `Videos\ConsoleCast` unless you pick another folder), with or without going
  live.
- **Replay** keeps the last 15 seconds to 2 minutes; **Save replay** writes
  them to a file. It can turn on by itself whenever a console connects.
- **Separate sound tracks** (under Settings → Recording) puts the game, your
  voice and other sounds on tracks of their own after the full mix, for
  editing. Recordings and saved replays get them; streams don't change.

</details>

<details>
<summary><b>Phone remote</b></summary>

<br>

Switch it on under **Settings** and open the address it shows on your phone
(same Wi-Fi) to connect the console, go live, switch scenes, record, save
replays, play sounds and music, and mute the mic. It needs the password it
shows. Other programs (a Stream Deck plugin, say) can use the same WebSocket:
see `src/remote.rs`.

</details>

<details>
<summary><b>Profiles, hotkeys, encoding and stats</b></summary>

<br>

- **Profiles** save the whole setup (scenes, camera, mic, sounds, quality,
  video source, recording, encoding, hotkeys and which platforms are on), one
  per game or per set of platforms. Switch between them with **Use**. Stream
  keys and consoles are shared by all profiles.
- **Hotkeys** work from any app, even while you play: mute the mic
  (**Ctrl + Alt + M** by default), save a replay (**Ctrl + Alt + S**), start or
  stop recording or the replay buffer, show or hide the camera or overlays,
  and switch scenes.
- **Encoding** trades picture quality against work (Best quality, Balanced,
  Fastest) and sets the keyframe interval, and H.264, HEVC or AV1 for
  recordings when your graphics card can make them. Streams always use H.264.
  Each platform can also take a bitrate you choose yourself.
- **Stats**, under **Settings → Help**, shows CPU use, the console's frame rate
  and losses, and for each platform and recording its frame rate, bitrate,
  dropped frames and speed. **Get started** can be brought back there too.

</details>

<details>
<summary><b>Where settings are kept, and macOS permissions</b></summary>

<br>

Settings are saved in `config.json` and the log of the last run in
`consolecast.log` (stream keys are hidden), in:

- **Windows:** `%APPDATA%\ConsoleCast\`
- **macOS:** `~/Library/Application Support/ConsoleCast/`

The first time you pair or connect on a Mac, macOS asks whether ConsoleCast may
find devices on your local network. Click **Allow**: without it the app can't
reach the console. If you clicked Don't Allow, turn it back on in **System
Settings → Privacy & Security → Local Network**.

</details>

## Tips

- **Use wired Ethernet** for both the console and the computer. Each platform
  adds its own upload (8 Mbps at 1080p60, 6 Mbps for Twitch); keep your upload
  about 1.5× the total shown on the Platforms screen.
- **The PSN account** you pair with must be a user on that console. It can be a
  second account, not the one you play on.
- **Copyrighted music** can get a stream muted or cut. Turn off in-game radio
  or soundtracks where you can.
- **"Remote Play is already in use"?** Wait 10–20 seconds (the console is still
  releasing the last session) or close the other Remote Play app.
- **Viewers see the stream late,** 10–30 seconds on Facebook. That is the
  platform's own processing; ConsoleCast itself adds well under a second.

> [!WARNING]
> **Use at your own risk.** ConsoleCast talks to your console with an
> unofficial Remote Play client
> ([chiaki-ng](https://github.com/streetpea/chiaki-ng)). People have used such
> clients for years and we know of no account bans for it, but Sony does not
> approve or support it. Games or scenes that the console blocks from Remote
> Play are blocked here too.

## Building from source

<details>
<summary><b>Windows</b></summary>

<br>

You need:

- Visual Studio 2019 or 2022 Build Tools with the C++ workload and CMake
- Rust (stable, MSVC toolchain)
- Python 3
- Git
- `ffmpeg.exe` with `h264_nvenc`, on your PATH or next to the app (for example
  the gyan.dev essentials build)

Run these once:

```powershell
git clone --depth 1 --recurse-submodules --shallow-submodules https://github.com/streetpea/chiaki-ng.git third_party/chiaki-ng
git clone --depth 1 https://github.com/microsoft/vcpkg.git third_party/vcpkg
powershell -ExecutionPolicy Bypass -File scripts\build-deps.ps1
```

Then build:

```powershell
cargo build --release
```

The build makes `target\release\consolecast.exe`. To make the installer, with
[NSIS](https://nsis.sourceforge.io) installed:

```powershell
powershell -ExecutionPolicy Bypass -File scripts\package-windows.ps1 -Ffmpeg C:\path\to\ffmpeg.exe
```

</details>

<details>
<summary><b>macOS</b></summary>

<br>

You need:

- macOS 12 or later (Apple silicon or Intel)
- The Xcode Command Line Tools (`xcode-select --install`)
- [Homebrew](https://brew.sh)
- Rust (stable, from [rustup.rs](https://rustup.rs))

Run this once. It installs the Homebrew packages, clones chiaki-ng into
`third_party/` and builds libchiaki:

```bash
scripts/build-deps.sh
```

Then build and make the app:

```bash
cargo build --release && scripts/bundle-macos.sh
```

This makes `target/release/ConsoleCast.app`. Its libraries are linked in, so
it runs on Macs without Homebrew, but it still needs ffmpeg
(`brew install ffmpeg`), which it finds in Homebrew's folder even when opened
from Finder.

To make a `.dmg` to share, with ffmpeg included:

```bash
scripts/build-ffmpeg-macos.sh && scripts/bundle-macos.sh --dmg
```

The app is signed only for the Mac that built it. Unless you sign it with a
Developer ID and notarize it, people have to allow it once in **System Settings
→ Privacy & Security**.

</details>

<details>
<summary><b>Source layout</b></summary>

<br>

| Path | What it is |
|---|---|
| `csrc/lb_shim.c` | Small C layer over libchiaki (pairing and session) |
| `src/chiaki.rs` | Safe Rust wrapper around the shim |
| `src/psn.rs` | One-time PSN account ID lookup (OAuth code exchange) |
| `src/signin.rs` | The PlayStation sign-in window: Sony's page in WebView2 or WebKit, run as a separate process |
| `src/discovery.rs` | Finds PS5s and PS4s on the network (ready / rest mode) and wakes them |
| `src/streamer.rs` | ffmpeg pipelines: the preview, and one hardware H.264 (NVENC/AMF/QSV or VideoToolbox) + AAC output per platform, recording or replay buffer, with the camera and overlay layers |
| `src/flv.rs` | macOS: wraps the console's video in FLV with arrival timestamps for ffmpeg |
| `src/h264.rs` | Reads the stream's resolution, to confirm the console really sends 1080p |
| `src/toast.rs` | Spots the PS5's "Remote Play connected" message so it stays off the stream |
| `src/capture.rs` | Webcam and microphone through ffmpeg (DirectShow or AVFoundation), and the mic mix |
| `src/frames.rs` | The built-in gamer frames, your own PNG frames, and the gamertag plate |
| `src/studio.rs` | Keeps the webcam, mic and frame in step with the settings |
| `src/source.rs` | Capture card and screen capture: H.264 frames and sound handed on like the console's |
| `src/browser.rs` | Web page overlays: a hidden headless Edge/Chrome, pictured through its DevTools protocol |
| `src/media.rs` | Video and sound files: decoding, playing in step, and mixing their sound in |
| `src/monitor.rs` | Playing the stream's sound in your headphones (cpal) |
| `src/transition.rs` | Scene changes: blending two scenes, and values that glide |
| `src/chat.rs` | Twitch chat, read anonymously over IRC: messages, removals, and subs, gifts, raids and bits |
| `src/camfx.rs` | Green screen, colour correction and .cube LUT looks for the webcam picture |
| `src/overlays.rs` | Draws a scene (its cover, then its text, clock and picture overlays) into one layer for the preview and every output |
| `src/remote.rs` | The phone remote: a password-protected page and WebSocket for controlling the app |
| `src/replay.rs` | Recording file names, and saving the replay buffer's pieces as one MP4 |
| `src/hotkeys.rs` | Global hotkeys (RegisterHotKey on Windows, Carbon on macOS) |
| `src/sysstats.rs` | CPU use for the stats window |
| `src/app.rs` | The egui window: pairing, ready and live screens |
| `scripts/build-deps.ps1` | Windows: builds libchiaki and its C dependencies |
| `scripts/build-deps.sh` | macOS: installs the dependencies and builds libchiaki |
| `scripts/bundle-macos.sh` | macOS: wraps the build in `ConsoleCast.app` |
| `installer/`, `.github/workflows/release.yml` | The installers, built on GitHub when a version tag like `v1.0.0` is pushed |

</details>

## Credits

- Remote Play connection powered by
  [chiaki-ng](https://github.com/streetpea/chiaki-ng) (AGPL-3.0), which
  continues the original [Chiaki](https://git.sr.ht/~thestr4ng3r/chiaki)
  project. ConsoleCast would not exist without their reverse-engineering work.
- Encoding and streaming by [FFmpeg](https://ffmpeg.org/).
- UI built with [egui](https://github.com/emilk/egui).

## License

ConsoleCast is free software, licensed under the
[GNU Affero General Public License v3.0](LICENSE) (AGPL-3.0), because it is
built on chiaki-ng's AGPL-3.0 library. You may use, study, change and share it,
including changed versions, as long as you share their source code under the
same licence.

<div align="center">
<br>
<sub>ConsoleCast is not affiliated with, made by or endorsed by Sony Interactive Entertainment, Meta or any streaming platform.<br>"PlayStation", "PS5" and "PS4" are trademarks of Sony Interactive Entertainment, used here only to say which consoles the app works with.</sub>
</div>
