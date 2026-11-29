//! Runs the real helper with a simulated microphone and a scripted speech
//! engine, and checks that no recording remains on any way out.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

struct Run {
    root: PathBuf,
    runtime: PathBuf,
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

fn temp_dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("gv-it-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("runtime")).unwrap();
    d
}

fn engine_script(root: &Path, body: &str) -> PathBuf {
    let path = root.join("engine");
    let script = format!(
        "#!/bin/sh\nwhile [ $# -gt 0 ]; do [ \"$1\" = -f ] && audio=$2; shift; done\nroot={}\n{body}\n",
        root.display()
    );
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn start(root: PathBuf, engine: &Path) -> Run {
    let loud = (0..16_000).map(|i| if i % 2 == 0 { 20_000i16 } else { -20_000 }).collect();
    start_with(root, engine, loud)
}

/// A square wave of `amplitude` for `ms` milliseconds.
fn tone(amplitude: i16, ms: usize) -> Vec<i16> {
    (0..ms * 16).map(|i| if (i / 20) % 2 == 0 { amplitude } else { -amplitude }).collect()
}

/// Starts the helper with a simulated microphone playing `mic`.
fn start_with(root: PathBuf, engine: &Path, mic_samples: Vec<i16>) -> Run {
    let runtime = root.join("runtime");
    let mic = root.join("mic.raw");
    std::fs::write(&mic, mic_samples.iter().flat_map(|s| s.to_le_bytes()).collect::<Vec<u8>>()).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_glissando-voice"))
        .args(["--model", "unused", "--engine"])
        .arg(engine)
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("GLISSANDO_VOICE_TEST_INPUT", &mic)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdin = child.stdin.take().unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    Run { root, runtime, child, stdin: Some(stdin), stdout }
}

impl Run {
    fn read_line(&mut self) -> String {
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        line.trim_end().to_string()
    }

    /// Lets the helper hear speech.
    fn speak(&mut self) {
        let mut levels = 0;
        while levels < 5 {
            let line = self.read_line();
            assert!(!line.is_empty() && !line.starts_with("error"), "{line:?}");
            levels += line.starts_with("level ") as u32;
        }
    }

    /// Lets the helper hear speech, then sends `command`.
    fn speak_then(&mut self, command: &str) {
        self.speak();
        writeln!(self.stdin.as_mut().unwrap(), "{command}").unwrap();
    }

    /// The first line with `prefix`, or an empty string at end of output.
    fn line_starting(&mut self, prefix: &str) -> String {
        loop {
            let line = self.read_line();
            if line.starts_with(prefix) || line.is_empty() {
                return line;
            }
        }
    }

    fn assert_no_audio_left(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let left: Vec<_> = std::fs::read_dir(&self.runtime).unwrap().flatten().map(|e| e.path()).collect();
        assert!(left.is_empty(), "{left:?}");
        std::fs::remove_dir_all(&self.root).unwrap();
    }
}

#[test]
fn engine_reads_the_audio_of_an_unnamed_file() {
    let root = temp_dir("success");
    let engine = engine_script(
        &root,
        "wc -c < \"$audio\" > \"$root/size\"\nls -A \"$root/runtime\" > \"$root/listing\"\necho hello",
    );
    let mut run = start(root.clone(), &engine);
    run.speak_then("stop");
    assert_eq!(run.line_starting("text"), "text hello");
    let size: usize = std::fs::read_to_string(root.join("size")).unwrap().trim().parse().unwrap();
    assert!(size > 44, "{size}");
    assert_eq!(std::fs::read_to_string(root.join("listing")).unwrap(), "");
    run.assert_no_audio_left();
}

#[test]
fn failing_engine_leaves_nothing() {
    let root = temp_dir("failure");
    let engine = engine_script(&root, "echo broken >&2\nexit 3");
    let mut run = start(root, &engine);
    run.speak_then("stop");
    assert!(run.line_starting("error").contains("broken"));
    run.assert_no_audio_left();
}

#[test]
fn missing_engine_leaves_nothing() {
    let root = temp_dir("missing");
    let engine = root.join("no-such-engine");
    let mut run = start(root, &engine);
    run.speak_then("stop");
    assert!(run.line_starting("error").starts_with("error"));
    run.assert_no_audio_left();
}

#[test]
fn losing_the_keyboard_does_not_transcribe() {
    let root = temp_dir("closed");
    let marker = root.join("engine-ran");
    let engine = engine_script(&root, "touch \"$root/engine-ran\"");
    let mut run = start(root, &engine);
    run.speak();
    drop(run.stdin.take());
    assert_eq!(run.line_starting("text"), "");
    assert!(!marker.exists(), "nobody can receive the text");
    run.assert_no_audio_left();
}

#[test]
fn cancelling_leaves_nothing() {
    let root = temp_dir("cancel");
    let marker = root.join("engine-ran");
    let engine = engine_script(&root, "touch \"$root/engine-ran\"");
    let mut run = start(root, &engine);
    run.speak_then("cancel");
    assert_eq!(run.line_starting("text"), "");
    assert!(!marker.exists(), "cancelling must not transcribe");
    run.assert_no_audio_left();
}

#[test]
fn killing_the_helper_during_transcription_leaves_nothing() {
    let root = temp_dir("killed");
    let started = root.join("started");
    let engine = engine_script(
        &root,
        "echo $$ > \"$root/started.tmp\"\nmv \"$root/started.tmp\" \"$root/started\"\nwhile :; do :; done",
    );
    let mut run = start(root, &engine);
    run.speak_then("stop");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !started.exists() {
        assert!(Instant::now() < deadline, "the engine did not start");
        std::thread::sleep(Duration::from_millis(10));
    }
    let pid = std::fs::read_to_string(&started).unwrap();
    let cmdline = format!("/proc/{}/cmdline", pid.trim());
    run.assert_no_audio_left();
    // A killed process that nobody has reaped yet has an empty command line.
    let deadline = Instant::now() + Duration::from_secs(5);
    while std::fs::read(&cmdline).is_ok_and(|c| !c.is_empty()) {
        assert!(Instant::now() < deadline, "the engine outlived the helper");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn quiet_speech_over_quiet_background_is_transcribed() {
    // Levels measured on the FLX1s: background about -50 dBFS; the voice here
    // is -38 dBFS, below the fixed threshold that used to hear nothing.
    let root = temp_dir("quiet");
    let engine = engine_script(&root, "echo quiet words");
    let mut mic = tone(100, 1000);
    mic.extend(tone(400, 1500));
    mic.extend(tone(100, 2500));
    let mut run = start_with(root, &engine, mic);
    assert_eq!(run.line_starting("text"), "text quiet words");
    run.assert_no_audio_left();
}

#[test]
fn speech_from_a_very_quiet_microphone_is_transcribed() {
    // Levels reported from an FLX1: background below -64 dBFS, speech about
    // -55 dBFS, 25 dB below the FLX1s.
    let root = temp_dir("very-quiet");
    let engine = engine_script(&root, "echo very quiet words");
    let mut mic = tone(15, 1000);
    mic.extend(tone(60, 1500));
    mic.extend(tone(15, 2500));
    let mut run = start_with(root, &engine, mic);
    assert_eq!(run.line_starting("text"), "text very quiet words");
    run.assert_no_audio_left();
}

#[test]
fn background_alone_does_not_run_the_engine() {
    let root = temp_dir("silence");
    let marker = root.join("engine-ran");
    let engine = engine_script(&root, "touch \"$root/engine-ran\"");
    let mut run = start_with(root, &engine, tone(100, 9000));
    assert_eq!(run.line_starting("text"), "text", "an empty transcript");
    assert!(!marker.exists());
    run.assert_no_audio_left();
}

#[test]
fn stop_transcribes_what_the_detector_missed() {
    let root = temp_dir("stopped");
    let engine = engine_script(&root, "echo whispered");
    let mut run = start_with(root, &engine, tone(100, 5000));
    for _ in 0..10 {
        assert!(run.read_line().starts_with(|c: char| c.is_ascii_lowercase()));
    }
    writeln!(run.stdin.as_mut().unwrap(), "stop").unwrap();
    assert_eq!(run.line_starting("text"), "text whispered");
    run.assert_no_audio_left();
}

#[test]
fn a_muted_microphone_is_reported() {
    // Reported from an FLX1: every level 0.00 for the whole recording.
    let root = temp_dir("muted");
    let marker = root.join("engine-ran");
    let engine = engine_script(&root, "touch \"$root/engine-ran\"");
    let mut run = start_with(root, &engine, vec![0; 16 * 9000]);
    assert_eq!(run.line_starting("silent"), "silent");
    assert!(!marker.exists());
    run.assert_no_audio_left();
}
