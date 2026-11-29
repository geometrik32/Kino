//! Required by the Windows release job after staging libmpv and FFmpeg.

use std::process::Command;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use kino_mpv::{Mpv, PlayOptions, PlayerEvent, Session};

fn make_video(dir: &std::path::Path) -> Option<String> {
    let path = dir.join("test.mkv");
    let status = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x180:rate=25:duration=6",
        ])
        .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=6"])
        .args(["-f", "lavfi", "-i", "sine=frequency=880:duration=6"])
        .args(["-map", "0:v", "-map", "1:a", "-map", "2:a"])
        .args(["-c:v", "libx264", "-c:a:0", "ac3", "-c:a:1", "aac"])
        .args(["-metadata:s:a:0", "language=rus", "-metadata:s:a:1", "language=eng"])
        .arg(&path)
        .status()
        .ok()?;
    status.success().then(|| path.to_string_lossy().into_owned())
}

#[test]
#[ignore = "requires libmpv and FFmpeg; run explicitly on the Windows release runner"]
fn plays_mkv_with_two_audio_tracks_and_reports_events() {
    Mpv::new(&[("vo", "null"), ("ao", "null")]).expect("libmpv must be loadable");
    let dir = std::env::temp_dir().join(format!("kino-mpv-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let url = make_video(&dir).expect("FFmpeg must produce the test video");

    let (tx, rx) = mpsc::channel();
    let session = Session::start(
        PlayOptions {
            url,
            title: "Тест".into(),
            start: 2.0,
            audio: Some(1),
            subtitle: None,
            next: Some("S01E02".into()),
            ..PlayOptions::default()
        },
        true,
        move |e| {
            let _ = tx.send(e);
        },
    )
    .expect("start");

    let mut loaded = false;
    let mut first_position = None;
    let mut video_aspect = None;
    let mut ended = false;
    let mut playback_started = false;
    let mut switched_audio = false;
    let deadline = Instant::now() + Duration::from_secs(20);
    while let Ok(e) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        match e {
            PlayerEvent::Loaded { duration, audio, .. } => {
                loaded = true;
                assert!(duration.unwrap() > 5.9);
                assert_eq!(audio.len(), 2);
                assert_eq!(audio[0].language.as_deref(), Some("rus"));
                assert_eq!(audio[1].language.as_deref(), Some("eng"));
            }
            PlayerEvent::Seeked if loaded && !playback_started => {
                playback_started = true;
                session.set_audio(Some(0));
            }
            PlayerEvent::Position { position, .. } => {
                first_position.get_or_insert(position);
                if video_aspect.is_none() {
                    video_aspect = session.video_aspect();
                }
            }
            PlayerEvent::Tracks { audio: Some(0), .. } if playback_started => switched_audio = true,
            PlayerEvent::Ended => {
                ended = true;
                break;
            }
            PlayerEvent::Error(e) => panic!("{e}"),
            _ => {}
        }
    }
    assert!(loaded, "file was not opened");
    assert!((video_aspect.expect("display aspect was not reported") - 16.0 / 9.0).abs() < 0.001);
    assert!(playback_started, "playback did not reach the start event");
    assert!(switched_audio, "the selected audio track change was not reported");
    // Resumed near the requested second, not from the beginning.
    assert!(first_position.unwrap() >= 1.9, "started at {first_position:?}");
    assert!(ended, "never reached the end");
    drop(session);
    let _ = std::fs::remove_dir_all(&dir);
}
