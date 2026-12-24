# ConsoleCast

Stream your PS5 in 1080p to **Facebook Live, Twitch, YouTube, Kick** or any
RTMP server (one or several at once), without a capture card.

ConsoleCast connects to your PS5 with Remote Play, the same way the official
PS Remote Play app does. It re-encodes the picture on your GPU and sends it to
every platform you turned on, each at that platform's own bitrate (Twitch is
capped at its 6 Mbps limit). If one platform drops, the others stay live.
It runs on **Windows** and **macOS**. You keep playing on your TV
with your controller as usual.

![A tour of ConsoleCast: Get started leads from the first picture to a live stream, with a framed webcam and a scene change on the way](docs/demo.gif)

*A first stream with **Get started**: pick what to stream, add a platform, put a
framed webcam with a gamertag on it, go live, then switch to the Starting soon
scene and back. It streams one of the computer's screens to a test server; the
game is a made-up one, and the test picture stands in for a webcam.*

## How it works

1. **Connect.** ConsoleCast finds your PS5 on the network (and can wake it
   from rest mode) and starts a Remote Play session with it. The PS5 sends its
   picture as H.264 at 1080p60 and its sound as Opus.
2. **Watch.** The picture is decoded for the preview, so you can see exactly
   what will go out. The PS5's "Remote Play connected" message is spotted
   there and kept off the stream while it's on screen.
3. **Add yourself.** If the camera is on, your webcam is fitted into the
   frame you picked (with your gamertag) and laid over the game. Your
   microphone is mixed into the game sound, with noise suppression and the
   game turned down while you talk.
4. **Go live.** Each platform you turned on gets its own ffmpeg. That ffmpeg
   encodes on your GPU (NVENC, AMD AMF, Intel QSV or VideoToolbox) at the
   platform's bitrate and sends the stream over RTMP(S). If one platform
   drops, the others keep going. If the PS5 drops, viewers see a
   "Reconnecting" card until it's back.

```
PS5 ──Remote Play (H.264 1080p60 + Opus)──▶ ConsoleCast ──ffmpeg (NVENC / VideoToolbox, AAC)──▶ Facebook / Twitch / YouTube / Kick / RTMP
                                   ▲                                              (one ffmpeg per platform)
                  webcam + frame, microphone
```

> **Unofficial.** ConsoleCast is not affiliated with, made by or endorsed by
> Sony Interactive Entertainment or Meta. "PlayStation" and "PS5" are
> trademarks of Sony Interactive Entertainment; they are used here only to say
> which console the app works with.

## Download

Ready-made downloads will be published under
[Releases](https://github.com/devsyd11/consolecast/releases). Until then, build
it yourself (see [Building on Windows](#building-windows) or
[Building on macOS](#building-macos)).

You also need **ffmpeg**:

- **Windows:** any recent build with `h264_nvenc` (or AMD AMF / Intel QSV),
  such as the "essentials" build from
  [gyan.dev](https://www.gyan.dev/ffmpeg/builds/). Put `ffmpeg.exe` next to
  `consolecast.exe` or on your PATH.
- **macOS:** `brew install ffmpeg`. ConsoleCast finds it in Homebrew's folder
  even when opened from Finder, and encodes with Apple's VideoToolbox hardware
  encoder.

## Using it

ConsoleCast opens on the **Stream** screen. The first time, a **Get started**
list there takes you through each step, and the big button on the right always
shows what to do next: set up your console, connect it, add a platform, go
live. The list goes away after your first stream; bring it back under
**Settings → Help**.

The sidebar has what you need to stream under **Set up** (Stream, Console,
Platforms, Camera & mic) and the extras under **Make it yours** (Scenes,
Sounds, Chat & alerts), with **Settings** at the bottom.

1. **Pair once.** Click **Set up your console**:
   - Click **Open PlayStation sign-in** and sign in on Sony's page.
   - Copy the address of the page you land on (it starts with
     `remoteplay.dl.playstation.net`) and paste it into the box, then click
     **Get account ID**. ConsoleCast never sees your password.
   - On the PS5, go to **Settings → System → Remote Play** and turn on
     **Enable Remote Play**. Then select **Link Device**.
   - Type the PS5's IP address and the 8-digit code into ConsoleCast and click
     **Pair PS5**.
2. **Go live.**
   - Open **Platforms** and paste the stream
     key for each platform you use:
     - Facebook: **Live Producer → Streaming software**
     - Twitch: **Creator Dashboard → Settings → Stream**
     - YouTube: **YouTube Studio → Create → Go live**
     - Kick: **Dashboard → Settings → Stream URL & Key** (paste both)
     - Custom RTMP: any `rtmp://` or `rtmps://` address
   - Turn on the platforms you want, pick **1080p60**, then click **Connect PS5**.
   - Wait for the **Ready check** to show 4 of 4, then click **Go live**.
   - On Facebook, press **Go live** in Live Producer too to make the video
     public.

**More than one PS5?** Open **Console** in the sidebar and use
**Add a console** for each one. Pick the one to stream from there. ConsoleCast
shows whether each PS5 is ready or in rest mode, can wake one from rest mode
(turn on *Enable Turning On PS5 from Network* in the PS5's Power Saving
settings), and follows a PS5 that gets a new IP address from your router.

Settings are saved in `config.json` and the log of the last run in
`consolecast.log` (stream keys are hidden), in:

- Windows: `%APPDATA%\ConsoleCast\`
- macOS: `~/Library/Application Support/ConsoleCast/`

On macOS, the first time you pair or connect, macOS asks whether ConsoleCast
may find devices on your local network. Click **Allow**: without it the app
can't reach the PS5. If you clicked Don't Allow, turn it back on in **System
Settings → Privacy & Security → Local Network**.

**Camera & mic.** Open **Camera & mic** in the sidebar:

- Turn on **Camera**, pick your webcam and a frame: Neon, Gamer HUD,
  Circle, Glitch, Arcade or Esports, in one of six colours, with your
  gamertag (and an optional second line) on a name plate. Put the camera in a
  corner at size S/M/L, or drag it anywhere on the preview and drag its corner
  to resize it.
- **Green screen and colour.** Remove a green, blue or any other coloured
  background behind you (with a frame of None you float over the game),
  correct brightness, contrast and saturation, and give the camera a colour
  look from a .cube LUT file.
- **My PNG** uses your own frame: add a PNG with a see-through middle (or drop
  one on the window) and ConsoleCast fits your camera into the see-through
  part. Frames are kept in the `frames` folder next to `config.json`. On a
  Mac, allow ConsoleCast to use the camera and microphone when macOS asks.
- Turn on **Microphone** and pick it. Your voice is mixed with the game audio
  for every platform. Noise suppression, lowering the game while you talk and
  a voice delay (to line up with the console's picture) are on the same
  screen. **Ctrl + Alt + M** (**Control + Option + M** on a Mac) mutes and
  unmutes the mic, even from another app.
- While live, the frame, colour and gamertag change right away; the corner
  and size apply the next time you go live.
- Voice filters: noise gate, compressor, limiter, and bass / treble.
- **Other sounds** mixes more audio devices into the stream, each with its own
  volume and mute. For the computer's own sound, use Stereo Mix or VB-Cable
  (Windows) or BlackHole (Mac).

- **Headphones** plays the stream's sound on this computer: the game, your
  voice, and music, clips and other sounds, each switched on or off. Without a
  console connected it plays your clips and music, to try them out. It warns
  you when a captured device (Stereo Mix, say) would send it back into the
  stream.

**Other video sources.** Under **Video from** on the Stream screen, pick
**Capture card** to stream any console or PC through a capture card (choose
the card, and its audio device as the game sound), or **Screen** to stream
one of this computer's screens (with Stereo Mix or VB-Cable as the sound).
Then press **Start**; everything else works as with a console.

**Scenes.** Open **Scenes** in the sidebar. ConsoleCast starts
with *Starting soon*, *Gameplay*, *Be right back* and *Ending*; add, rename or
delete your own. Each scene has:

- Overlays: text, a clock or pictures (PNG, JPG…) over the game. Drag them on
  the preview to move them, and change size, colour and backing on the right.
- Web pages: paste the link of a Streamlabs or StreamElements alert box or
  chat widget, a YouTube or Kick chat popout, or any page. It shows with a
  see-through background and moves about 10 times a second. Pages keep
  running when their scene isn't showing, so alerts stay connected. This needs
  Edge or Chrome installed, and pages' sounds aren't played.
- Videos: an intro clip, a looping background or a see-through animation
  (WebM or MOV with transparency), with its sound. Set its size and volume,
  whether it loops, disappears or stays at the end, and whether it starts over
  when its scene shows. Videos play at up to 30 pictures a second.
- Twitch chat: type your channel under Chat & alerts to read your chat
  there (no login needed), and add a Chat overlay to show the latest messages
  on stream. Messages that moderators remove disappear from it too.
- Alerts: add an Alerts overlay and new subs, gifted subs, raids and bits from
  your Twitch chat pop up on stream, one after another. Pick which ones under
  Chat & alerts, and try each with its test button.
  Each kind can have its own sound.
- Phone remote: switch it on under Settings and open the address it shows on
  your phone (same Wi-Fi) to connect the console, switch scenes, record, save
  replays, play sounds and music, mute the mic
  and go live. It needs the password it shows. Other programs (a Stream Deck
  plugin, say) can use the same WebSocket: see `src/remote.rs`.
- What's behind them: the game, or a colour or picture that hides it.
- Whether the camera shows and whether viewers hear the game.
- An optional hotkey that switches to it from any app.
- How it comes in: a cut, fade, slide, wipe or stinger (a video that plays over
  the change), and how long that takes. Set one
  for all scenes, or give a scene its own. The camera and the game's sound fade
  along with it.

Switch scenes with the buttons under the Stream screen's preview, on the
Scenes screen, or with their hotkeys. In **Studio mode** you can pick a
scene and get it ready while the stream keeps the current one, then press
**Switch**. Scenes show on the stream, in recordings and in replays. While
live, changes show right away. If no scene had a cover or overlays when you
went live, they join the next time you go live.

**Sounds and music.** Open **Sounds** in the sidebar:

- **Soundboard**: add sound files and play them with a click, a hotkey for
  each, or from your phone.
- **Music**: a list of songs that plays round and round, with shuffle. It can
  turn itself down while you talk. Only use music you're allowed to stream.

They go into the stream, recordings and replays while your console (or
capture) is connected.

**Recording and replays.** On the Stream screen, once the console is
connected:

- **Record** saves what viewers see to an MP4 or MKV file (in
  `Videos\ConsoleCast` unless you pick another folder), with or without going
  live.
- **Replay** keeps the last 15 s to 2 min; **Save replay** writes them to a
  file. It can turn on by itself whenever a console connects.

- **Separate sound tracks** (under Settings → Recording) puts the game, your
  voice and other sounds on tracks of their own after the full mix, for
  editing. Recordings and saved replays get them; streams don't change.

**Profiles.** Under **Settings**, save the whole setup (scenes, camera, mic,
sounds, quality, video source, recording, encoding, hotkeys and which
platforms are on) as a profile, one per game or per set of platforms, and
switch between them with **Use**. Stream keys and consoles are shared by all
profiles.

**Hotkeys** work from any app, even while you play. Set them under
**Settings** (the gear): mute the mic (**Ctrl + Alt + M** by
default), save a replay (**Ctrl + Alt + S**), start / stop recording or the
replay buffer, show / hide the camera or overlays, and switch scenes.

**Encoding**, also under Settings: trade picture quality against work
(Best quality, Balanced, Fastest), the keyframe interval, and H.264, HEVC or
AV1 for recordings when your graphics card can make them. Streams always use
H.264. Each destination can also take a bitrate you choose yourself.

**Stats**, under **Settings → Help**, shows CPU use, the console's frame rate
and losses, and for each platform and recording its frame rate, bitrate,
dropped frames and speed.

### Tips

- Use wired Ethernet for both the PS5 and the computer. Each platform adds its
  own upload (8 Mbps at 1080p60, 6 Mbps for Twitch); keep your upload about
  1.5× the total shown on the Platforms screen.
- The PSN account you pair with must be a user on that PS5. It can be a second
  account, not the one you play on.
- Facebook may mute or cut streams that play copyrighted music. Turn off
  in-game radio or soundtracks where you can.
- If the PS5 says Remote Play is **already in use**, wait 10–20 seconds (it is
  still releasing the last session) or close the other Remote Play app.
- Viewers see the stream 10–30 seconds late. That delay is Facebook's own
  processing; ConsoleCast itself adds well under a second.

### Use at your own risk

ConsoleCast talks to the PS5 with an unofficial Remote Play client
([chiaki-ng](https://github.com/streetpea/chiaki-ng)). People have used such
clients for years and we know of no account bans for it, but Sony does not
approve or support it. Games or scenes that the PS5 blocks from Remote Play
are blocked here too.

## Building (Windows)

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

The build makes `target\release\consolecast.exe`. Put `ffmpeg.exe` next to it
when you share the app.

## Building (macOS)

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
(`brew install ffmpeg`). The app is signed only for the Mac that built it. To
share it, sign it with a Developer ID and notarize it, or have people
right-click it and choose **Open** the first time.

## Layout

| Path | What it is |
|---|---|
| `csrc/lb_shim.c` | Small C layer over libchiaki (pairing and session) |
| `src/chiaki.rs` | Safe Rust wrapper around the shim |
| `src/psn.rs` | One-time PSN account ID lookup (OAuth code exchange) |
| `src/discovery.rs` | Finds PS5s on the network (ready / rest mode) and wakes them |
| `src/streamer.rs` | ffmpeg pipelines: the preview, and one hardware H.264 (NVENC/AMF/QSV or VideoToolbox) + AAC output per platform, recording or replay buffer, with the camera and overlay layers |
| `src/flv.rs` | macOS: wraps the PS5's video in FLV with arrival timestamps for ffmpeg |
| `src/h264.rs` | Reads the stream's resolution, to confirm the PS5 really sends 1080p |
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

## Credits

- PS5 Remote Play connection powered by
  [chiaki-ng](https://github.com/streetpea/chiaki-ng) (AGPL-3.0), which
  continues the original [Chiaki](https://git.sr.ht/~thestr4ng3r/chiaki)
  project. ConsoleCast would not exist without their reverse-engineering work.
- Encoding and streaming by [FFmpeg](https://ffmpeg.org/).
- UI built with [egui](https://github.com/emilk/egui).

## License

ConsoleCast is free software, licensed under the
[GNU Affero General Public License v3.0](LICENSE) (AGPL-3.0), because it is
built on chiaki-ng's AGPL-3.0 library.

In short: you may use, study, change and share ConsoleCast, including
changed versions, as long as you share their source code under the same
licence. See [LICENSE](LICENSE) for the full terms.
