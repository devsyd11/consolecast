# ConsoleCast

Stream your PS5 to **Facebook Live in 1080p**, without a capture card.

ConsoleCast connects to your PS5 with Remote Play, the same way the official
PS Remote Play app does. It re-encodes the picture to Facebook's recommended
settings on your GPU and sends it to Facebook Live. You keep playing on your TV
with your controller as usual.

```
PS5 ──Remote Play (H.264 1080p60 + Opus)──▶ ConsoleCast ──ffmpeg (NVENC, AAC)──▶ rtmps://live-api-s.facebook.com
```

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
   - Paste your Facebook stream key from **Live Producer → Streaming software**.
   - Pick **1080p60**, then click **Connect to PS5**.
   - Wait for the pre-stream check to show green, then click **Go live**.

Settings are saved in `%APPDATA%\ConsoleCast\config.json`.

### Tips

- Use wired Ethernet for both the PS5 and the PC, and have at least 10 Mbps of
  upload for 1080p60 (the stream uses 8 Mbps).
- The PSN account you pair with must be a user on that PS5. It can be a second
  account, not the one you play on.
- Facebook may mute or cut streams that play copyrighted music. Turn off
  in-game radio or soundtracks where you can.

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
| `src/streamer.rs` | ffmpeg pipeline: preview, then NVENC/AAC to Facebook RTMPS |
| `src/h264.rs` | Reads the stream's resolution, to confirm the PS5 really sends 1080p |
| `src/app.rs` | The egui window: pairing, ready and live screens |
| `scripts/build-deps.ps1` | Builds libchiaki and its C dependencies |

## License

ConsoleCast links chiaki-ng's libchiaki, which is AGPL-3.0. If you share
ConsoleCast with anyone, you must also share its source code under the AGPL.
For personal use, there's nothing to do.
