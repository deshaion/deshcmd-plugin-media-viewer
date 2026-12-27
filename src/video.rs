use super::{Control, Failure, Output, Request, Result, Session, abi};
use serde_json::Value;
use std::{
    io::Read,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, RecvTimeoutError},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const FRAMES_PER_SECOND: u64 = 25;
const FRAME_TICKS: u64 = abi::VIDEO_RATE as u64 / FRAMES_PER_SECOND;
const DECODE_TIMEOUT: Duration = Duration::from_secs(10);
const PREDICT_TIMEOUT: Duration = Duration::from_millis(400);

pub fn supports(request: &Request<'_>) -> Result<bool> {
    Ok(request
        .path()?
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "mp4" | "m4v" | "mov" | "mkv" | "webm" | "avi"
            )
        }))
}

pub fn prepare(request: &Request<'_>, output: &mut Output<'_>, predictive: bool) -> Result<()> {
    let deadline = Instant::now()
        + if predictive {
            PREDICT_TIMEOUT
        } else {
            DECODE_TIMEOUT
        };
    let info = Info::read(request, deadline)?;
    let (width, height) = info.fit(request);
    let mut pipe = info.frames(0, width, height, true)?;
    let pixels = pipe.read(request, deadline)?.ok_or(Failure::Unsupported)?;
    if pixels.len() != pixel_bytes(width, height) || pipe.read(request, deadline)?.is_some() {
        return Err(Failure::Error);
    }
    output.interaction(0, 0, 1000)?;
    output.control(Control::new(abi::TRANSPORT, 0, "Play"))?;
    output.control(Control::new(abi::CLOCK, 0, ""))?;
    output.control(Control::new(abi::TIMELINE, 0, "Seek"))?;
    if info.audio.is_some() {
        output.control(Control::new(abi::GAIN, 0, "Volume"))?;
    }
    output.video_poster(info.duration, info.audio.is_some(), width, height, &pixels)
}

pub fn open(request: &Request<'_>) -> Result<Box<dyn Session>> {
    Ok(Box::new(Video {
        info: Info::read(request, Instant::now() + DECODE_TIMEOUT)?,
        frames: None,
        pcm: None,
        pcm_remaining: 0,
        next: 0,
        size: (0, 0),
    }))
}

struct Info {
    path: PathBuf,
    width: u32,
    height: u32,
    video: u32,
    audio: Option<u32>,
    duration: u64,
}

impl Info {
    fn read(request: &Request<'_>, deadline: Instant) -> Result<Self> {
        if request.views() & abi::VIDEO == 0 || request.cancelled() {
            return Err(if request.cancelled() {
                Failure::Cancelled
            } else {
                Failure::Unsupported
            });
        }
        let path = request.path()?.canonicalize().map_err(|_| Failure::Error)?;
        if !path.is_file() {
            return Err(Failure::Unsupported);
        }
        let mut command = command("ffprobe");
        command.args([
            "-v", "error", "-show_entries",
            "format=duration:stream=index,codec_type,width,height,duration:stream_disposition=attached_pic:stream_side_data=rotation",
            "-of", "json",
        ]);
        input_options(&mut command);
        command.arg("-i").arg(&path);
        let mut pipe = Pipe::start(command, 128 * 1024)?;
        let bytes = pipe.read(request, deadline)?.ok_or(Failure::Unsupported)?;
        if bytes.len() == 128 * 1024 || pipe.read(request, deadline)?.is_some() {
            return Err(Failure::Limit);
        }
        let data: Value = serde_json::from_slice(&bytes).map_err(|_| Failure::Unsupported)?;
        let streams = data["streams"].as_array().ok_or(Failure::Unsupported)?;
        let video = streams
            .iter()
            .find(|stream| {
                stream["codec_type"] == "video"
                    && stream["disposition"]["attached_pic"].as_u64() != Some(1)
            })
            .ok_or(Failure::Unsupported)?;
        let index = |stream: &Value| {
            stream["index"]
                .as_u64()
                .and_then(|index| u32::try_from(index).ok())
        };
        let dimension = |name| {
            video[name]
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .filter(|v| (1..=16384).contains(v))
                .ok_or(Failure::Unsupported)
        };
        let (mut width, mut height) = (dimension("width")?, dimension("height")?);
        if video["side_data_list"].as_array().is_some_and(|list| {
            list.iter().any(|entry| {
                entry["rotation"]
                    .as_i64()
                    .is_some_and(|angle| angle.rem_euclid(180) == 90)
            })
        }) {
            std::mem::swap(&mut width, &mut height);
        }
        let duration = [&data["format"]["duration"], &video["duration"]]
            .into_iter()
            .find_map(|value| {
                value
                    .as_str()?
                    .parse::<f64>()
                    .ok()
                    .filter(|s| s.is_finite() && *s > 0. && *s <= 604800.)
            })
            .ok_or(Failure::Unsupported)?;
        Ok(Self {
            path,
            width,
            height,
            video: index(video).ok_or(Failure::Unsupported)?,
            audio: streams
                .iter()
                .find(|stream| stream["codec_type"] == "audio")
                .and_then(index),
            duration: (duration * f64::from(abi::VIDEO_RATE)).round().max(1.) as u64,
        })
    }

    fn fit(&self, request: &Request<'_>) -> (u32, u32) {
        let (w, h) = request.dimensions();
        let w = w.clamp(1, 960);
        let h = h.clamp(1, 960);
        let cap = (request.surface_max_bytes().saturating_sub(1024) / 4).max(1);
        let area = f64::from(self.width) * f64::from(self.height);
        let scale = (f64::from(w) / f64::from(self.width))
            .min(f64::from(h) / f64::from(self.height))
            .min((cap as f64 / area).sqrt())
            .min(1.);
        (
            (f64::from(self.width) * scale).floor().max(1.) as u32,
            (f64::from(self.height) * scale).floor().max(1.) as u32,
        )
    }

    fn decode(&self, at: u64) -> Command {
        let mut command = command("ffmpeg");
        command
            .args([
                "-v",
                "error",
                "-nostdin",
                "-xerror",
                "-filter_threads",
                "1",
                "-threads",
                "2",
                "-ss",
            ])
            .arg(seconds(at));
        input_options(&mut command);
        command.arg("-i").arg(&self.path);
        command
    }

    fn frames(&self, at: u64, width: u32, height: u32, poster: bool) -> Result<Pipe> {
        let mut command = self.decode(at);
        command
            .arg("-map")
            .arg(format!("0:{}", self.video))
            .args(["-an", "-sn", "-dn", "-vf"]);
        let scale = format!("scale={width}:{height}:flags=bilinear");
        if poster {
            command.arg(scale).args(["-frames:v", "1"]);
        } else {
            command.arg(format!("fps={FRAMES_PER_SECOND}:start_time=0,{scale}"));
        }
        command.args([
            "-threads", "1", "-pix_fmt", "rgba", "-f", "rawvideo", "pipe:1",
        ]);
        Pipe::start(command, pixel_bytes(width, height))
    }

    fn samples(&self, at: u64) -> Result<Pipe> {
        let mut command = self.decode(at);
        command
            .arg("-map")
            .arg(format!("0:{}", self.audio.ok_or(Failure::Unsupported)?))
            .args([
                "-vn",
                "-sn",
                "-dn",
                "-af",
                "aresample=48000:async=1:first_pts=0,apad",
                "-t",
            ])
            .arg(seconds(self.duration.saturating_sub(at)))
            .args(["-ac", "2", "-ar", "48000", "-f", "f32le", "pipe:1"]);
        Pipe::start(command, abi::MAX_PCM_FRAMES as usize * 8)
    }
}

fn seconds(ticks: u64) -> String {
    format!("{:.6}", ticks as f64 / f64::from(abi::VIDEO_RATE))
}

fn pixel_bytes(width: u32, height: u32) -> usize {
    width as usize * height as usize * 4
}

struct Video {
    info: Info,
    frames: Option<Pipe>,
    pcm: Option<Pipe>,
    pcm_remaining: u64,
    next: u64,
    size: (u32, u32),
}

impl Session for Video {
    fn step(
        &mut self,
        request: &Request<'_>,
        event: &abi::Event,
        output: &mut Output<'_>,
    ) -> Result<()> {
        let deadline = Instant::now() + DECODE_TIMEOUT;
        match (event.kind, event.action) {
            (abi::VIDEO_SEEK, _) => {
                let at = u64::try_from(event.value).map_err(|_| Failure::Unsupported)?;
                self.frames = None;
                self.next = at;
                self.size = self.info.fit(request);
                if at < self.info.duration {
                    self.frames = Some(self.info.frames(
                        at.min(self.info.duration.saturating_sub(FRAME_TICKS)),
                        self.size.0,
                        self.size.1,
                        false,
                    )?);
                }
            }
            (abi::VIDEO_NEXT, _) => {}
            (abi::ACTION, abi::SEEK_AUDIO) => {
                let at = u64::try_from(event.value).map_err(|_| Failure::Unsupported)?;
                self.pcm = None;
                self.pcm_remaining = self.info.duration.saturating_sub(at);
                if self.pcm_remaining != 0 {
                    self.pcm = Some(self.info.samples(at)?);
                }
                return samples(
                    &mut self.pcm,
                    &mut self.pcm_remaining,
                    request,
                    output,
                    deadline,
                );
            }
            (abi::TICK, _) => {
                return samples(
                    &mut self.pcm,
                    &mut self.pcm_remaining,
                    request,
                    output,
                    deadline,
                );
            }
            _ => return Err(Failure::Unsupported),
        }
        if self.next >= self.info.duration {
            self.frames = None;
        }
        let result = match &mut self.frames {
            Some(pipe) => pipe.read(request, deadline),
            None => Ok(None),
        };
        match result {
            Ok(Some(bytes)) if bytes.len() == pixel_bytes(self.size.0, self.size.1) => {
                let timestamp = self.next;
                self.next += FRAME_TICKS;
                output.video_frame(timestamp, self.size.0, self.size.1, &bytes)
            }
            Ok(None) => {
                self.frames = None;
                output.video_frame(0, 0, 0, &[])
            }
            other => {
                self.frames = None;
                Err(other.err().unwrap_or(Failure::Error))
            }
        }
    }
}

fn samples(
    pipe: &mut Option<Pipe>,
    remaining: &mut u64,
    request: &Request<'_>,
    output: &mut Output<'_>,
    deadline: Instant,
) -> Result<()> {
    if *remaining == 0 {
        *pipe = None;
        return output.pcm(&[], true);
    }
    let limit = (*remaining).min(u64::from(abi::MAX_PCM_FRAMES)) as usize;
    let result = match pipe {
        Some(stream) => stream.read(request, deadline),
        None => Ok(None),
    };
    match result {
        Ok(Some(bytes)) if bytes.len().is_multiple_of(8) => {
            let pcm: Vec<_> = bytes
                .chunks_exact(8)
                .take(limit)
                .map(|bytes| {
                    let sample = |start| {
                        let value = f32::from_le_bytes([
                            bytes[start],
                            bytes[start + 1],
                            bytes[start + 2],
                            bytes[start + 3],
                        ]);
                        if value.is_finite() {
                            value.clamp(-1., 1.)
                        } else {
                            0.
                        }
                    };
                    [sample(0), sample(4)]
                })
                .collect();
            *remaining -= pcm.len() as u64;
            output.pcm(&pcm, *remaining == 0)
        }
        Ok(None) => {
            // A seek can land beyond the end of the audio track while video
            // is still active. Keep the shared clock advancing with silence.
            *pipe = None;
            *remaining -= limit as u64;
            output.pcm(&vec![[0.; 2]; limit], *remaining == 0)
        }
        other => {
            *pipe = None;
            Err(other.err().unwrap_or(Failure::Error))
        }
    }
}

fn command(program: &str) -> Command {
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    command
}

fn input_options(command: &mut Command) {
    // Limit decoding to local media containers without playlist or network inputs.
    command.args([
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        "mov,matroska,webm,avi",
        "-probesize",
        "4194304",
        "-analyzeduration",
        "2000000",
        "-max_alloc",
        "67108864",
    ]);
}

// A bounded pipe reader keeps slow decoder I/O off the plugin worker so it
// can observe cancellation. Dropping the receiver releases a blocked sender.
struct Pipe {
    child: Child,
    data: Option<Receiver<std::io::Result<Vec<u8>>>>,
    reader: Option<JoinHandle<()>>,
}

impl Pipe {
    fn start(mut command: Command, chunk: usize) -> Result<Self> {
        let mut child = command.spawn().map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                Failure::Unsupported
            } else {
                Failure::Error
            }
        })?;
        let Some(mut stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Failure::Error);
        };
        let (send, data) = mpsc::sync_channel(0);
        let mut pipe = Self {
            child,
            data: Some(data),
            reader: None,
        };
        pipe.reader = Some(
            thread::Builder::new()
                .name("media-pipe".into())
                .spawn(move || {
                    loop {
                        let mut bytes = Vec::with_capacity(chunk);
                        let result = stdout
                            .by_ref()
                            .take(chunk as u64)
                            .read_to_end(&mut bytes)
                            .map(|_| bytes);
                        let done = result.as_ref().map_or(true, |bytes| bytes.len() < chunk);
                        if send.send(result).is_err() || done {
                            break;
                        }
                    }
                })
                .map_err(|_| Failure::Error)?,
        );
        Ok(pipe)
    }

    fn read(&mut self, request: &Request<'_>, deadline: Instant) -> Result<Option<Vec<u8>>> {
        let receiver = self.data.as_ref().ok_or(Failure::Error)?;
        loop {
            if request.cancelled() {
                return Err(Failure::Cancelled);
            }
            if Instant::now() >= deadline {
                return Err(Failure::Limit);
            }
            match receiver.recv_timeout(Duration::from_millis(10)) {
                Ok(Ok(bytes)) if !bytes.is_empty() => return Ok(Some(bytes)),
                Ok(Err(_)) => return Err(Failure::Error),
                Err(RecvTimeoutError::Timeout) => continue,
                _ => {
                    if let Some(status) = self.child.try_wait().map_err(|_| Failure::Error)? {
                        return if status.success() {
                            Ok(None)
                        } else {
                            Err(Failure::Error)
                        };
                    }
                    thread::sleep(Duration::from_millis(2));
                }
            }
        }
    }
}

impl Drop for Pipe {
    fn drop(&mut self) {
        self.data.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}
