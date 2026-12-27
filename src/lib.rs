mod video;

use deshcmd_viewer_sdk::{Control, Failure, Output, Request, Session, Viewer, abi, export_viewer};
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
};
use symphonia::{
    core::{
        audio::SampleBuffer,
        codecs::{CODEC_TYPE_NULL, Decoder, DecoderOptions},
        errors::Error,
        formats::{FormatOptions, FormatReader, SeekMode, SeekTo},
        io::{MediaSource, MediaSourceStream},
        meta::{Limit, Metadata, MetadataOptions, StandardTagKey},
        probe::Hint,
        units::TimeBase,
    },
    default::{get_codecs, get_probe},
};

type Result<T> = std::result::Result<T, Failure>;

const MONO: u64 = 10;

struct Media;

export_viewer!(Media);

impl Viewer for Media {
    const ID: &'static str = "dev.deshhub.deshcmd.media";
    const VIEWS: u64 = abi::AUDIO | abi::INTERACTION | abi::VIDEO;
    const CONCURRENT: bool = true;
    const PREFETCH: bool = true;
    const INTERACTIVE: bool = true;

    fn prepare(request: &Request<'_>, output: &mut Output<'_>) -> Result<()> {
        if video::supports(request)? {
            return video::prepare(request, output, false);
        }
        metadata(request, output, 8 * 1024 * 1024)
    }

    fn prefetch(request: &Request<'_>, output: &mut Output<'_>) -> Result<()> {
        let result = if video::supports(request)? {
            video::prepare(request, output, true)
        } else {
            metadata(request, output, 256 * 1024)
        };
        match result {
            Err(Failure::Cancelled) => Err(Failure::Cancelled),
            Err(_) => Err(Failure::Skip),
            result => result,
        }
    }

    fn open(request: &Request<'_>) -> Result<Box<dyn Session>> {
        if video::supports(request)? {
            return video::open(request);
        }
        let (format, info) = probe(request, u64::MAX)?;
        Ok(Box::new(Playback {
            format,
            info,
            decoder: None,
            packet: None,
            offset: 0,
            channels: 0,
            target: None,
            at_end: false,
            fresh: true,
        }))
    }
}

struct Info {
    track: u32,
    rate: u32,
    frames: u64,
    base: TimeBase,
    start: u64,
    title: String,
}

fn metadata(request: &Request<'_>, output: &mut Output<'_>, budget: u64) -> Result<()> {
    let (_, info) = probe(request, budget)?;
    controls(&info, false, request, output)
}

fn controls(info: &Info, mono: bool, request: &Request<'_>, output: &mut Output<'_>) -> Result<()> {
    if request.views() & abi::INTERACTION != 0 {
        output.interaction(0, 0, 1000)?;
        output.control(Control::new(abi::TRANSPORT, 0, "Play"))?;
        output.control(Control::new(abi::CLOCK, 0, ""))?;
        if info.frames != 0 {
            output.control(Control::new(abi::ROW, 0, ""))?;
            output.control(Control::new(abi::TIMELINE, 0, "Seek"))?;
        }
        output.control(Control::new(abi::ROW, 0, ""))?;
        output.control(Control::new(abi::GAIN, 0, "Volume"))?;
        output.control(Control::toggle(MONO, "Mix to mono", mono))?;
    }
    output.audio_info(info.rate, info.frames, &info.title)
}

fn probe(request: &Request<'_>, budget: u64) -> Result<(Box<dyn FormatReader>, Info)> {
    if request.views() & abi::AUDIO == 0 {
        return Err(Failure::Unsupported);
    }
    let path = request.path()?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(&path).map_err(|_| Failure::Error)?;
    let meta = file.metadata().map_err(|_| Failure::Error)?;
    if !meta.is_file() {
        return Err(Failure::Unsupported);
    }
    let source = MediaSourceStream::new(
        Box::new(Source {
            file,
            len: meta.len(),
            budget,
        }),
        Default::default(),
    );
    let mut hint = Hint::new();
    if let Some(extension) = path.extension().and_then(|ext| ext.to_str()) {
        hint.with_extension(extension);
    }
    let mut probed = get_probe()
        .format(
            &hint,
            source,
            &FormatOptions {
                enable_gapless: true,
                ..Default::default()
            },
            &MetadataOptions {
                limit_metadata_bytes: Limit::Maximum(64 * 1024),
                limit_visual_bytes: Limit::Maximum(0),
            },
        )
        .map_err(|_| Failure::Unsupported)?;
    check_cancelled(request)?;

    let track = probed
        .format
        .tracks()
        .iter()
        .find(|track| {
            let params = &track.codec_params;
            params.codec != CODEC_TYPE_NULL
                && get_codecs().get_codec(params.codec).is_some()
                && params
                    .sample_rate
                    .is_some_and(|rate| (8000..=192000).contains(&rate))
                && params
                    .channels
                    .is_none_or(|channels| (1..=2).contains(&channels.count()))
        })
        .ok_or(Failure::Unsupported)?;
    let params = &track.codec_params;
    let rate = params.sample_rate.ok_or(Failure::Unsupported)?;
    let base = params.time_base.unwrap_or(TimeBase::new(1, rate));
    if base.numer == 0 || base.denom == 0 {
        return Err(Failure::Unsupported);
    }
    let frames = to_frames(params.n_frames.unwrap_or(0), base, rate);
    let mut info = Info {
        track: track.id,
        frames,
        rate,
        base,
        start: params.start_ts,
        title: String::new(),
    };
    info.title = title(probed.format.metadata())
        .or_else(|| probed.metadata.get().and_then(title))
        .unwrap_or_default();
    Ok((probed.format, info))
}

fn title(mut metadata: Metadata<'_>) -> Option<String> {
    let tag = metadata
        .skip_to_latest()?
        .tags()
        .iter()
        .find(|tag| tag.std_key == Some(StandardTagKey::TrackTitle))?;
    let title = tag.value.to_string();
    let title =
        title.trim_matches(|character: char| character.is_control() || character.is_whitespace());
    Some(title[..title.floor_char_boundary(4096)].to_owned())
}

fn to_frames(ticks: u64, base: TimeBase, rate: u32) -> u64 {
    (u128::from(ticks) * u128::from(base.numer) * u128::from(rate) / u128::from(base.denom))
        .min(i64::MAX as u128) as u64
}

fn check_cancelled(request: &Request<'_>) -> Result<()> {
    if request.cancelled() {
        Err(Failure::Cancelled)
    } else {
        Ok(())
    }
}

// Probe reads are capped independently of metadata and file size. Seeks can
// still inspect a container index without reading the intervening data.
struct Source {
    file: File,
    len: u64,
    budget: u64,
}

impl Read for Source {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        if self.budget == 0 && !data.is_empty() {
            return Err(io::Error::other("audio read budget exhausted"));
        }
        let limit = data.len().min(self.budget.min(usize::MAX as u64) as usize);
        let read = self.file.read(&mut data[..limit])?;
        self.budget -= read as u64;
        Ok(read)
    }
}

impl Seek for Source {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.file.seek(pos)
    }
}

impl MediaSource for Source {
    fn is_seekable(&self) -> bool {
        true
    }
    fn byte_len(&self) -> Option<u64> {
        Some(self.len)
    }
}

struct Playback {
    format: Box<dyn FormatReader>,
    decoder: Option<Box<dyn Decoder>>,
    info: Info,
    packet: Option<SampleBuffer<f32>>,
    offset: usize,
    channels: usize,
    target: Option<u64>,
    at_end: bool,
    fresh: bool,
}

impl Playback {
    fn seek(&mut self, frame: u64) -> Result<()> {
        self.packet = None;
        self.offset = 0;
        self.at_end = self.info.frames != 0 && frame >= self.info.frames;
        if !(self.at_end || self.fresh && frame == 0) {
            // Give packet codecs history to rebuild decoder state before the target.
            let preroll = frame.saturating_sub(u64::from(self.info.rate) / 10);
            let base = self.info.base;
            let ticks = u128::from(preroll) * u128::from(base.denom)
                / (u128::from(base.numer) * u128::from(self.info.rate));
            let ts = u64::try_from(ticks)
                .ok()
                .and_then(|ticks| ticks.checked_add(self.info.start))
                .ok_or(Failure::Limit)?;
            self.format
                .seek(
                    SeekMode::Accurate,
                    SeekTo::TimeStamp {
                        ts,
                        track_id: self.info.track,
                    },
                )
                .map_err(|_| Failure::Error)?;
            if let Some(decoder) = &mut self.decoder {
                decoder.reset();
            }
        }
        self.target = Some(frame);
        Ok(())
    }

    fn decode(&mut self, request: &Request<'_>) -> Result<()> {
        self.fresh = false;
        while !self.at_end {
            check_cancelled(request)?;
            let packet = match self.format.next_packet() {
                Ok(packet) => packet,
                Err(Error::IoError(error)) if error.kind() == io::ErrorKind::UnexpectedEof => {
                    self.at_end = true;
                    return Ok(());
                }
                Err(_) => return Err(Failure::Error),
            };
            if packet.track_id() != self.info.track {
                continue;
            }
            let decoder = match &mut self.decoder {
                Some(decoder) => decoder,
                empty => {
                    let track = self
                        .format
                        .tracks()
                        .iter()
                        .find(|track| track.id == self.info.track)
                        .ok_or(Failure::Error)?;
                    let decoder = get_codecs()
                        .make(&track.codec_params, &DecoderOptions::default())
                        .map_err(|_| Failure::Unsupported)?;
                    empty.insert(decoder)
                }
            };
            let decoded = decoder.decode(&packet).map_err(|_| Failure::Error)?;
            let channels = decoded.spec().channels.count();
            if decoded.spec().rate != self.info.rate || !(1..=2).contains(&channels) {
                return Err(Failure::Unsupported);
            }
            // A decoded packet can span several ABI batches (e.g. FLAC).
            if decoded.capacity() > 65536 {
                return Err(Failure::Limit);
            }
            let start = to_frames(
                packet.ts().saturating_sub(self.info.start),
                self.info.base,
                self.info.rate,
            );
            let skip = self.target.map_or(0, |frame| frame.saturating_sub(start));
            if skip >= decoded.frames() as u64 {
                continue;
            }
            self.target = None;
            let mut buffer = self
                .packet
                .take()
                .filter(|buffer| buffer.capacity() >= decoded.capacity() * channels)
                .unwrap_or_else(|| SampleBuffer::new(decoded.capacity() as u64, *decoded.spec()));
            buffer.copy_interleaved_ref(decoded);
            self.packet = Some(buffer);
            self.offset = skip as usize * channels;
            self.channels = channels;
            return Ok(());
        }
        Ok(())
    }
}

impl Session for Playback {
    fn step(
        &mut self,
        request: &Request<'_>,
        event: &abi::Event,
        output: &mut Output<'_>,
    ) -> Result<()> {
        match (event.kind, event.action) {
            (abi::ACTION, MONO) => return controls(&self.info, event.value != 0, request, output),
            (abi::ACTION, abi::SEEK_AUDIO) => {
                self.seek(u64::try_from(event.value).map_err(|_| Failure::Unsupported)?)?
            }
            (abi::TICK, _) => {}
            _ => return Err(Failure::Unsupported),
        }
        if self
            .packet
            .as_ref()
            .is_none_or(|packet| self.offset == packet.samples().len())
        {
            self.decode(request)?;
        }
        check_cancelled(request)?;
        if self.at_end {
            return output.pcm(&[], true);
        }
        let packet = self.packet.as_ref().ok_or(Failure::Error)?;
        let channels = self.channels;
        let end =
            (self.offset + abi::MAX_PCM_FRAMES as usize * channels).min(packet.samples().len());
        let normalize = |sample: f32| {
            if sample.is_finite() {
                sample.clamp(-1., 1.)
            } else {
                0.
            }
        };
        let mono = request.control_value(MONO) == Some(1);
        let frames: Vec<_> = packet.samples()[self.offset..end]
            .chunks_exact(channels)
            .map(|frame| {
                let left = normalize(frame[0]);
                let right = normalize(frame[channels - 1]);
                if mono {
                    [(left + right) / 2.; 2]
                } else {
                    [left, right]
                }
            })
            .collect();
        self.offset = end;
        output.pcm(&frames, false)
    }
}
