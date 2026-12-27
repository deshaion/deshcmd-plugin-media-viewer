use deshcmd_viewer_host::{
    Catalog, Package,
    native::{
        AudioInfo, MAX_PCM_FRAMES, NativeViewer, PreviewError, PreviewRequest, SEEK_AUDIO,
        Snapshot, ViewerEvent,
    },
};
use std::{env, fs, path::Path, process::Command};

#[test]
fn loads_audio_package_and_decodes_absolute_seeks() {
    let temp = tempfile::tempdir().unwrap();
    let package = install(temp.path(), "Café.WAV");
    let path = temp.path().join("Café.WAV");
    write_wave(&path);
    // SAFETY: The test loads the library just built from the local source.
    let viewer = unsafe { NativeViewer::load(&package, &package.fingerprint) }.unwrap();
    let mut request = PreviewRequest {
        path: &path,
        revision: 1,
        width: 0,
        height: 0,
        scale_milli: 1000,
        max_bytes: u64::from(MAX_PCM_FRAMES) * 8,
        cancelled: &|| false,
    };
    let metadata = Snapshot::Audio(AudioInfo {
        rate: 8000,
        frames: 16000,
        title: String::new(),
    });
    let prepared = viewer.prepare(&request).unwrap();
    assert_eq!(viewer.prefetch(&request).unwrap(), prepared);
    let Snapshot::Interactive {
        interaction,
        content,
    } = prepared
    else {
        panic!("expected media controls");
    };
    assert_eq!(*content, metadata);
    assert_eq!(interaction.controls[0].label, "Play");
    assert!(
        interaction
            .controls
            .iter()
            .any(|item| item.label == "Volume")
    );
    let mono = interaction.controls.last().unwrap();
    assert_eq!(mono.label, "Mix to mono");
    let mut session = viewer.open(&request).unwrap();
    let seek = |value| ViewerEvent::Action {
        id: SEEK_AUDIO,
        value,
    };
    for target in [0, 11013, 403, 15997] {
        let Snapshot::Pcm { frames, end } = session.step(&request, seek(target)).unwrap() else {
            panic!("expected stereo PCM");
        };
        assert!(!end);
        assert!(!frames.is_empty() && frames.len() <= MAX_PCM_FRAMES as usize);
        for (offset, frame) in frames.iter().enumerate() {
            let sample = (target + offset as i64 - 8000) as f32 / 32768.;
            assert_eq!(*frame, [sample; 2]);
        }
    }
    assert_eq!(
        session.step(&request, ViewerEvent::Tick).unwrap(),
        Snapshot::Pcm {
            frames: vec![],
            end: true
        }
    );
    let mut ui = viewer.open(&request).unwrap();
    let toggle = ViewerEvent::Action {
        id: mono.action,
        value: 1,
    };
    let Snapshot::Interactive { interaction, .. } = ui.step(&request, toggle).unwrap() else {
        panic!("expected updated controls");
    };
    assert_eq!(interaction.controls.last().unwrap().value, 1);
    drop(ui);
    request.cancelled = &|| true;
    assert_eq!(
        session.step(&request, seek(0)),
        Err(PreviewError::Cancelled)
    );
    drop(session);

    request.cancelled = &|| false;
    let mut stereo = fs::read(&path).unwrap();
    stereo[22..24].copy_from_slice(&2u16.to_le_bytes());
    stereo[28..32].copy_from_slice(&32000u32.to_le_bytes());
    stereo[32..34].copy_from_slice(&4u16.to_le_bytes());
    fs::write(&path, stereo).unwrap();
    let mut decoder = viewer.open(&request).unwrap();
    let values = [deshcmd_viewer_host::native::abi::ControlValue {
        action: mono.action,
        value: 1,
    }];
    let Snapshot::Pcm { frames, .. } = decoder
        .step_with_controls(&request, seek(0), &values)
        .unwrap()
    else {
        panic!("expected mixed audio");
    };
    assert_eq!(frames[0], [-7999.5 / 32768.; 2]);
    drop(decoder);
    fs::write(&path, "bad wave").unwrap();
    assert_eq!(viewer.prepare(&request), Err(PreviewError::Unsupported));
    assert_eq!(viewer.prefetch(&request), Err(PreviewError::Skip));
}

fn write_wave(path: &Path) {
    let mut bytes = b"RIFF".to_vec();
    bytes.extend(32036u32.to_le_bytes());
    bytes.extend(b"WAVEfmt ");
    bytes.extend(16u32.to_le_bytes());
    bytes.extend(1u16.to_le_bytes()); // PCM
    bytes.extend(1u16.to_le_bytes()); // mono
    bytes.extend(8000u32.to_le_bytes());
    bytes.extend(16000u32.to_le_bytes());
    bytes.extend(2u16.to_le_bytes());
    bytes.extend(16u16.to_le_bytes());
    bytes.extend(b"data");
    bytes.extend(32000u32.to_le_bytes());
    for sample in -8000i16..8000 {
        bytes.extend(sample.to_le_bytes());
    }
    fs::write(path, bytes).unwrap();
}

fn install(root: &Path, name: &str) -> Package {
    let output = Command::new(env!("CARGO"))
        .args([
            "build",
            "--release",
            "--lib",
            "--locked",
            "--offline",
            "--target",
            deshcmd_viewer_host::TARGET,
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let package_dir = root.join("dev.deshhub.deshcmd.media");
    fs::create_dir(&package_dir).unwrap();
    let library = format!(
        "{}deshcmd_media{}",
        env::consts::DLL_PREFIX,
        env::consts::DLL_SUFFIX
    );
    let target =
        env::var_os("CARGO_TARGET_DIR").map_or_else(|| "target".into(), std::path::PathBuf::from);
    fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(target)
            .join(deshcmd_viewer_host::TARGET)
            .join("release")
            .join(&library),
        package_dir.join(&library),
    )
    .unwrap();
    fs::write(
        package_dir.join("plugin.json"),
        include_bytes!("../plugin.json"),
    )
    .unwrap();

    let catalog = Catalog::scan(&[root.into()]);
    catalog
        .registry(|_| true)
        .resolve(Path::new(name), None)
        .unwrap()
        .clone()
}

#[test]
#[ignore = "requires ffmpeg and ffprobe with MPEG-4 and PCM support"]
fn video_posters_seeks_and_pcm_share_the_same_time_origin() {
    let root = tempfile::tempdir().unwrap();
    let package = install(root.path(), "Café.MKV");
    // SAFETY: This test installs the media plugin from the local source.
    let viewer = unsafe { NativeViewer::load(&package, &package.fingerprint) }.unwrap();
    let sound = root.path().join("signal.wav");
    write_wave(&sound);
    for has_audio in [true, false] {
        let path = root
            .path()
            .join(if has_audio { "Café.MKV" } else { "silent.mkv" });
        let mut command = Command::new("ffmpeg");
        command.args([
            "-v",
            "error",
            "-nostdin",
            "-f",
            "lavfi",
            "-i",
            "color=red:s=160x90:d=1:r=25",
            "-f",
            "lavfi",
            "-i",
            "color=blue:s=160x90:d=1:r=25",
        ]);
        if has_audio {
            command
                .args(["-itsoffset", "0.25", "-t", "1", "-i"])
                .arg(&sound);
        }
        command.args([
            "-filter_complex",
            "[0:v][1:v]concat=n=2:v=1:a=0[v]",
            "-map",
            "[v]",
            "-c:v",
            "mpeg4",
            "-g",
            "12",
            "-threads",
            "1",
        ]);
        if has_audio {
            command.args(["-map", "2:a", "-c:a", "pcm_s16le", "-t", "2"]);
        }
        assert!(command.arg(&path).status().unwrap().success());
        let request = |cancelled| PreviewRequest {
            path: &path,
            revision: 1,
            width: 160,
            height: 90,
            scale_milli: 1000,
            max_bytes: 2 * 1024 * 1024,
            cancelled,
        };
        let snapshot = viewer.prepare(&request(&|| false)).unwrap();
        let Snapshot::Interactive {
            content,
            interaction,
        } = snapshot
        else {
            panic!("no controls")
        };
        let Snapshot::Video(poster) = *content else {
            panic!("no poster")
        };
        assert_eq!(poster.has_audio, has_audio);
        assert!((96000..=102144).contains(&poster.duration));
        assert_eq!(poster.image.rgba.len(), 160 * 90 * 4);
        assert!(poster.image.rgba[0] > 200);
        assert_eq!(
            interaction
                .controls
                .iter()
                .any(|item| item.kind == deshcmd_viewer_host::native::abi::GAIN),
            has_audio
        );

        let mut video = viewer.open(&request(&|| false)).unwrap();
        let Snapshot::TimedVideo(Some(first)) = video
            .step(&request(&|| false), ViewerEvent::VideoSeek(57600))
            .unwrap()
        else {
            panic!("no frame after seek")
        };
        assert_eq!(first.timestamp, 57600);
        assert!(first.rgba[2] > 200 && first.rgba[0] < 30);
        let Snapshot::TimedVideo(Some(second)) = video
            .step(&request(&|| false), ViewerEvent::VideoNext)
            .unwrap()
        else {
            panic!("no next frame")
        };
        assert_eq!(second.timestamp, 59520);
        let cancelled = || true;
        assert_eq!(
            video.step(&request(&cancelled), ViewerEvent::VideoNext),
            Err(PreviewError::Cancelled)
        );
        drop(video);

        if has_audio {
            let mut audio = viewer.open(&request(&|| false)).unwrap();
            let seek = ViewerEvent::Action {
                id: SEEK_AUDIO,
                value: 0,
            };
            let Snapshot::Pcm { frames, end: false } =
                audio.step(&request(&|| false), seek).unwrap()
            else {
                panic!("no PCM")
            };
            assert_eq!(frames.len(), MAX_PCM_FRAMES as usize);
            assert!(frames.iter().all(|frame| *frame == [0.; 2]));
            let mut heard = false;
            for _ in 0..4 {
                let Snapshot::Pcm { frames, .. } =
                    audio.step(&request(&|| false), ViewerEvent::Tick).unwrap()
                else {
                    panic!("no PCM batch")
                };
                heard |= frames.iter().any(|frame| frame[0].abs() > 0.05);
            }
            assert!(heard, "shifted audio never arrived");
            let seek = ViewerEvent::Action {
                id: SEEK_AUDIO,
                value: 57600,
            };
            let Snapshot::Pcm { frames, end: false } =
                audio.step(&request(&|| false), seek).unwrap()
            else {
                panic!("no audio after the matching seek")
            };
            // The 8 kHz ramp began a quarter-second after the video.
            let expected = (0.95 * 8000. - 8000.) / 32768.;
            assert!((frames[0][0] - expected).abs() < 0.01, "{:?}", frames[0]);
            let seek = ViewerEvent::Action {
                id: SEEK_AUDIO,
                value: 76800,
            };
            let Snapshot::Pcm { frames, .. } = audio.step(&request(&|| false), seek).unwrap()
            else {
                panic!("no PCM during the video tail")
            };
            assert_eq!(frames.len(), MAX_PCM_FRAMES as usize);
            assert!(frames.iter().all(|sample| *sample == [0.; 2]));
        }
    }
    let path = root.path().join("broken.mp4");
    fs::write(&path, "invalid media").unwrap();
    let request = PreviewRequest {
        path: &path,
        revision: 1,
        width: 160,
        height: 90,
        scale_milli: 1000,
        max_bytes: 1024 * 1024,
        cancelled: &|| false,
    };
    assert!(viewer.prepare(&request).is_err());
    assert_eq!(viewer.prefetch(&request), Err(PreviewError::Skip));
}
