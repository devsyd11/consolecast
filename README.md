# ConsoleCast

Stream your PS5 in 1080p to **Facebook Live, Twitch, YouTube, Kick** or any
RTMP server (one or several at once), without a capture card.

ConsoleCast connects to your PS5 with Remote Play, the same way the official
PS Remote Play app does. It re-encodes the picture on your GPU and sends it to
every platform you turned on, each at that platform's own bitrate (Twitch is
capped at its 6 Mbps limit). If one platform drops, the others stay live.
You keep playing on your TV
with your controller as usual.

![ConsoleCast's Stream screen](docs-screenshot-main.png)

```
PS5 ──Remote Play (H.264 1080p60 + Opus)──▶ ConsoleCast ──ffmpeg (NVENC, AAC)──▶ Facebook / Twitch / YouTube / Kick / RTMP
                                                                   (one ffmpeg per platform)
```

> **Unofficial.** ConsoleCast is not affiliated with, made by or endorsed by
> Sony Interactive Entertainment or Meta. "PlayStation" and "PS5" are
> trademarks of Sony Interactive Entertainment; they are used here only to say
> which console the app works with.

## Download

Ready-made downloads will be published under
[Releases](https://github.com/devsyd11/consolecast/releases). Until then, build
it yourself (see [Building](#building-windows)).

You also need **ffmpeg** (any recent Windows build with `h264_nvenc`, such as
the "essentials" build from [gyan.dev](https://www.gyan.dev/ffmpeg/builds/)).
Put `ffmpeg.exe` next to `consolecast.exe` or on your PATH.

## Using it

1. **Pair once.** Do this on the pairing screen:
   - Click **Open PlayStation sign-in** and sign in on Sony's page.
   - Copy the address of the page you land on (it starts with
     `remoteplay.dl.playstation.net`) and paste it into the box, then click
     **Get account ID**. ConsoleCast never sees your password.
   - On the PS5, go to **Settings → System → Remote Play** and turn on
     **Enable Remote Play**. Then select **Link Device**.
   - Type the PS5's IP address and the 8-digit code into ConsoleCast and click
     **Pair PS5**.
2. **Go live.**
   - Open **Destinations** (the globe in the sidebar) and paste the stream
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

**More than one PS5?** Open **Consoles** (the gamepad in the sidebar) and use
**Add a PS5** for each one. Pick the one to stream from there. ConsoleCast
shows whether each PS5 is ready or in rest mode, can wake one from rest mode
(turn on *Enable Turning On PS5 from Network* in the PS5's Power Saving
settings), and follows a PS5 that gets a new IP address from your router.

Settings are saved in `%APPDATA%\ConsoleCast\config.json` and the log of the
last run in `%APPDATA%\ConsoleCast\consolecast.log` (stream keys are hidden).

**Camera & mic.** Open **Camera & mic** (the camera in the sidebar):

- Turn on **Camera**, pick your webcam and a frame: Neon, Gamer HUD,
  Circle, Glitch, Arcade or Esports, in one of six colours, with your
  gamertag (and an optional second line) on a name plate. Choose the corner
  and size (S/M/L) of the camera.
- **My PNG** uses your own frame: add a PNG with a see-through middle (or drop
  one on the window) and ConsoleCast fits your camera into the see-through
  part. Frames are kept in `%APPDATA%\ConsoleCast\frames`.
- Turn on **Microphone** and pick it. Your voice is mixed with the game audio
  for every platform. Noise suppression, lowering the game while you talk and
  a voice delay (to line up with the console's picture) are on the same
  screen. **Ctrl + Alt + M** mutes and unmutes the mic, even from another app.
- While live, the frame, colour and gamertag change right away; the corner
  and size apply the next time you go live.

### Tips

- Use wired Ethernet for both the PS5 and the PC. Each platform adds its own
  upload (8 Mbps at 1080p60, 6 Mbps for Twitch); keep your upload about 1.5×
  the total shown on the Destinations screen.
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

## Layout

| Path | What it is |
|---|---|
| `csrc/lb_shim.c` | Small C layer over libchiaki (pairing and session) |
| `src/chiaki.rs` | Safe Rust wrapper around the shim |
| `src/psn.rs` | One-time PSN account ID lookup (OAuth code exchange) |
| `src/discovery.rs` | Finds PS5s on the network (ready / rest mode) and wakes them |
| `src/streamer.rs` | ffmpeg pipelines: the preview, and one NVENC/AAC RTMP(S) output per platform |
| `src/h264.rs` | Reads the stream's resolution, to confirm the PS5 really sends 1080p |
| `src/app.rs` | The egui window: pairing, ready and live screens |
| `scripts/build-deps.ps1` | Builds libchiaki and its C dependencies |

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
