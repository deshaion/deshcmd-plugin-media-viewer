# DeshCmd media viewer

This standalone Quick View plugin adds playback for local mono and stereo WAV,
AIFF, FLAC, MP3, M4A (AAC-LC or ALAC), and Ogg Vorbis or FLAC files. It uses
Symphonia 0.5 (MPL-2.0), which links the Rust decoders into the plugin.
Redistributed builds must include the applicable license notices and source
availability information. [Symphonia](https://github.com/pdeljanov/Symphonia)

## Video

ABI v1.6 hosts can preview MP4, M4V, MOV, MKV, WebM and AVI files with installed
`ffmpeg` and `ffprobe` on the application's PATH. Codec coverage depends on the
installed FFmpeg build. The plugin invokes the tools as worker-owned processes
with local container and protocol allowlists. Video uses a 25 fps timeline
derived from source timestamps. The audio path outputs stereo at 48 kHz and
aligns PCM with the same timeline. DeshCmd schedules the pictures against
audible PCM or a monotonic clock for silent clips. [FFmpeg documentation](https://ffmpeg.org/ffmpeg.html) · [Frame-rate conversion](https://ffmpeg.org/ffmpeg-filters.html#fps)

F3 shows a poster. **Play** starts playback, **Pause** stops it, and **Seek**
moves both audio and video. A paused seek previews one frame. The volume
control is available for clips with audio. This implementation uses bounded
RGBA buffers and targets the Quick View pane's resolution.

## Build and install

From this directory, run `cargo build --release --locked`. Copy `plugin.json`
and the matching library into `plugins/dev.deshhub.deshcmd.media/` under your
DeshCmd executable directory. The library is `target/release/libdeshcmd_media.so`
on Linux, `target/release/libdeshcmd_media.dylib` on macOS, or
`target/release/deshcmd_media.dll` on Windows. DeshCmd needs a host build with
`audio.v1`. Rescan under **Settings → Quick View → Plugins**, enable the
package, and save. Press F3 on a supported file.

Play opens the default audio device. On v1.5 hosts the plugin declares the toolbar through `interaction.v1`. Its **Mix to mono** toggle averages left and right channels inside the decoder session. The seek slider appears when the container
reports a duration. Use the volume slider to adjust playback. Closing Quick
View, switching tabs, or navigating to another file stops playback. On Linux
the host uses ALSA and requires its runtime library (`libasound.so.2`).

## Test

Run `cargo test --locked` here. The native integration test builds an approved
package, checks metadata-only prediction, and exercises absolute seeking,
cancellation and end of stream with a generated PCM fixture. The host's tests
exercise the output callback with an in-memory buffer.


## Video verification and measurements

Run the opt-in native test with `cargo test --locked -- --include-ignored` in
this directory. It checks a generated clip with sound delayed by a quarter
second, a silent clip, poster pixels, absolute and sequential frames, matching
audio seek, corrupt input and cancellation. With the release plugin built,
run `cargo test -p deshcmd-ui video_quick_view_stays_idle -- --ignored` from
the host checkout to exercise the F3 flow.

A separate 0.5 s headless Quick View run with a decoded 160×90 silent clip
observed zero dropped frames and 115,200 peak queued RGBA bytes.

The scheduler test simulated a stall during a 720×405, 25-frame stream.
It presented 19 frames, dropped 6 late frames, and observed 2,332,800 bytes
of peak queued RGBA data. That count covers the scheduler's decoded frame
buffers and excludes the poster cache, the display texture, PCM and the
decoder process. Run
`cargo test -p deshcmd-ui keeps_the_newest_due_frame -- --nocapture` to
reproduce it. The FFmpeg child also holds its own codec buffers.
