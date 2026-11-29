//! glissando-voice: local speech-to-text helper for the keyboard.
//!
//! Records from the default audio source with a system tool (parecord,
//! pw-record or arecord), stops on silence or on request, and transcribes
//! with a local whisper.cpp model. Audio only ever lives in memory and in an
//! unnamed private file in `$XDG_RUNTIME_DIR` (tmpfs), so no failure path and
//! no signal can leave a recording behind.
//!
//! Protocol (one line per message on stdout):
//!   `listening` · `level <0..1>` · `processing` · `text <utf8>` · `error <msg>`
//!   · `silent` (the microphone delivered only digital silence)
//! stdin: `stop` (or EOF) ends recording and transcribes; `cancel` aborts.

use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const RATE: u32 = 16_000;

fn say(msg: &str) {
    let mut o = std::io::stdout().lock();
    let _ = writeln!(o, "{msg}");
    let _ = o.flush();
}

fn recorders() -> Vec<Vec<String>> {
    let r = RATE.to_string();
    vec![
        ["parecord", "--raw", "--format=s16le", &format!("--rate={r}"), "--channels=1", "--latency-msec=40"]
            .iter()
            .map(|s| s.to_string())
            .collect(),
        ["pw-record", "--format", "s16", "--rate", &r, "--channels", "1", "-"].iter().map(|s| s.to_string()).collect(),
        ["arecord", "-q", "-f", "S16_LE", "-r", &r, "-c", "1", "-t", "raw"].iter().map(|s| s.to_string()).collect(),
    ]
}

/// Speech is at least this far (+9.5 dB) above the quietest window heard
/// so far. On the FLX1s the background varies by up to 2.5 times.
const ABOVE_FLOOR: f64 = 3.0;
/// The quietest window counts as at least this loud (about -70 dBFS), so a
/// moment of digital silence does not turn every sound into speech. It is
/// far below the background of real microphones: on an FLX1 the room gives
/// about -64 dBFS and speech at arm's length about -55 dBFS, 25 dB below the
/// FLX1s. Whisper recognises speech that quiet as well as loud speech.
const FLOOR_MIN: f64 = 0.0003;
/// A window this loud (-20 dBFS) is speech whatever came before.
const LOUD: f64 = 0.1;
/// Consecutive loud windows that start speech, so a click or a cough alone
/// does not.
const ONSET_WINDOWS: u32 = 2;
/// Sound in the first moments is the tap on the screen.
const IGNORE_START: Duration = Duration::from_millis(300);
const END_SILENCE: Duration = Duration::from_millis(1600);
const NO_SPEECH_TIMEOUT: Duration = Duration::from_secs(8);

/// Decides from the loudness of successive 100 ms windows when speech has
/// started and when it has ended. Loudness is judged against the background
/// heard during this recording rather than against a fixed level, because
/// phone microphones differ by tens of decibels.
#[derive(Default)]
struct Endpointer {
    floor: Option<f64>,
    loud_run: u32,
    speech: bool,
    quiet_since: Option<Duration>,
}

impl Endpointer {
    fn threshold(&self) -> f64 {
        self.floor.map_or(LOUD, |f| (f.max(FLOOR_MIN) * ABOVE_FLOOR).min(LOUD))
    }

    /// Takes the RMS (0..1) of the next window, or `None` when no audio
    /// arrived, and returns whether to keep recording.
    fn feed(&mut self, rms: Option<f64>, elapsed: Duration) -> bool {
        let loud = match rms {
            Some(r) => {
                let loud = r >= self.threshold() && elapsed > IGNORE_START;
                self.floor = Some(self.floor.map_or(r, |f| f.min(r)));
                loud
            }
            None => false,
        };
        if loud {
            self.loud_run += 1;
            if self.loud_run >= ONSET_WINDOWS {
                self.speech = true;
            }
            self.quiet_since = None;
            return true;
        }
        self.loud_run = 0;
        if self.speech {
            let since = *self.quiet_since.get_or_insert(elapsed);
            return elapsed - since <= END_SILENCE;
        }
        elapsed <= NO_SPEECH_TIMEOUT
    }
}

/// Level for the keyboard's meter: -60..-20 dBFS mapped to 0..1, so that a
/// quiet voice still moves it visibly.
fn meter_level(rms: f64) -> f64 {
    if rms <= 0.0 {
        return 0.0;
    }
    ((20.0 * rms.log10() + 60.0) / 40.0).clamp(0.0, 1.0)
}

/// Peak at or below this (about -72 dBFS) is no sound at all: the FLX1s
/// microphone in a quiet room peaks at about 300.
const SILENT_PEAK: u16 = 8;

fn is_digital_silence(samples: &[i16]) -> bool {
    samples.iter().all(|s| s.unsigned_abs() <= SILENT_PEAK)
}

fn rms(samples: &[i16]) -> Option<f64> {
    if samples.is_empty() {
        return None;
    }
    Some((samples.iter().map(|&x| (x as f64).powi(2)).sum::<f64>() / samples.len() as f64).sqrt() / 32768.0)
}

/// Starts `cmd` and copies its samples into `samples` until `done` is set.
/// Returns the recorder once it has delivered audio: some tools start
/// fine and then exit or stay silent (pw-record on FuriOS, where PipeWire
/// runs beside PulseAudio without a microphone, prints 24 bytes and exits).
fn start_recorder(
    cmd: &[String],
    samples: &Arc<Mutex<Vec<i16>>>,
    done: &Arc<AtomicBool>,
) -> Option<std::process::Child> {
    let mut child = Command::new(&cmd[0])
        .args(&cmd[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut out = child.stdout.take()?;
    let ended = Arc::new(AtomicBool::new(false));
    let (s2, d2, e2) = (samples.clone(), done.clone(), ended.clone());
    std::thread::spawn(move || {
        let mut buf = [0u8; 3200];
        let mut carry: Option<u8> = None;
        while !d2.load(Ordering::Relaxed) {
            match out.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let mut bytes: Vec<u8> = carry.take().into_iter().collect();
                    bytes.extend_from_slice(&buf[..n]);
                    if bytes.len() % 2 == 1 {
                        carry = bytes.pop();
                    }
                    let mut s = s2.lock().unwrap();
                    s.extend(bytes.chunks(2).map(|c| i16::from_le_bytes([c[0], c[1]])));
                }
            }
        }
        e2.store(true, Ordering::Relaxed);
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && !ended.load(Ordering::Relaxed) {
        if samples.lock().unwrap().len() >= (RATE / 10) as usize {
            return Some(child);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
    None
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    if let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.to_path_buf())) {
        for p in [dir.join(name), dir.join("../libexec/glissando").join(name)] {
            if p.exists() {
                return Some(p);
            }
        }
    }
    std::env::var_os("PATH")?.to_str()?.split(':').map(|d| Path::new(d).join(name)).find(|p| p.exists())
}

/// Model search: --model, then `voice/` in the glissando data directories.
pub fn find_model(name: &str) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(d) = std::env::var_os("GLISSANDO_DATA_DIR") {
        dirs.push(PathBuf::from(d));
    }
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    dirs.push(
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/share"))
            .join("glissando"),
    );
    for d in std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into()).split(':') {
        dirs.push(Path::new(d).join("glissando"));
    }
    for d in dirs {
        let v = d.join("voice");
        if !name.is_empty() && v.join(name).is_file() {
            return Some(v.join(name));
        }
        if let Ok(rd) = std::fs::read_dir(&v) {
            let mut models: Vec<PathBuf> =
                rd.flatten().map(|e| e.path()).filter(|p| p.extension().map(|x| x == "bin").unwrap_or(false)).collect();
            models.sort();
            if let Some(m) = models.into_iter().next() {
                return Some(m);
            }
        }
    }
    None
}

/// Stores the recording in a file that never has a name. The keyboard kills
/// this helper when focus changes during transcription, so removing a named
/// file afterwards would not be enough.
fn spool_wav(dir: &Path, samples: &[i16]) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true);
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut opts, libc::O_TMPFILE | libc::O_EXCL);
    let file = opts.open(dir)?;
    write_wav(&file, samples)?;
    Ok(file)
}

/// The path through which another process of this user can open `file`
/// while this process is alive.
fn proc_path(file: &std::fs::File) -> PathBuf {
    let fd = std::os::fd::AsRawFd::as_raw_fd(file);
    PathBuf::from(format!("/proc/{}/fd/{fd}", std::process::id()))
}

fn write_wav(out: impl Write, samples: &[i16]) -> std::io::Result<()> {
    let mut f = std::io::BufWriter::new(out);
    let data = (samples.len() * 2) as u32;
    f.write_all(b"RIFF")?;
    f.write_all(&(36 + data).to_le_bytes())?;
    f.write_all(b"WAVEfmt ")?;
    f.write_all(&16u32.to_le_bytes())?;
    f.write_all(&1u16.to_le_bytes())?;
    f.write_all(&1u16.to_le_bytes())?;
    f.write_all(&RATE.to_le_bytes())?;
    f.write_all(&(RATE * 2).to_le_bytes())?;
    f.write_all(&2u16.to_le_bytes())?;
    f.write_all(&16u16.to_le_bytes())?;
    f.write_all(b"data")?;
    f.write_all(&data.to_le_bytes())?;
    for s in samples {
        f.write_all(&s.to_le_bytes())?;
    }
    f.flush()
}

/// Phrases Whisper is known to invent on silence or noise (subtitle credits
/// from its training data). Sentences containing them are dropped.
const HALLUCINATIONS: &[&str] = &[
    "редактор субтитров",
    "корректор а.",
    "субтитры сделал",
    "субтитры создавал",
    "продолжение следует",
    "спасибо за просмотр",
    "подписывайтесь на канал",
    "thank you for watching",
    "thanks for watching",
    "subtitles by",
    "please subscribe",
    "untertitel im auftrag",
    "untertitel von",
    "untertitelung",
    "vielen dank für's zuschauen",
    "amara.org",
];

fn drop_hallucinations(text: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut start = 0;
    let bytes: Vec<(usize, char)> = text.char_indices().collect();
    for (i, c) in &bytes {
        if matches!(c, '.' | '!' | '?' | '…') {
            out.push(&text[start..i + c.len_utf8()]);
            start = i + c.len_utf8();
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    // Credits like "А.Синецкая" contain dots: judge by the whole text first.
    let lower = text.to_lowercase();
    if HALLUCINATIONS.iter().any(|h| lower.contains(h))
        && HALLUCINATIONS.iter().any(|h| lower.trim_start().starts_with(h))
    {
        return String::new();
    }
    out.into_iter()
        .filter(|s| {
            let l = s.to_lowercase();
            !HALLUCINATIONS.iter().any(|h| l.contains(h))
        })
        .collect::<Vec<_>>()
        .join("")
        .trim()
        .to_string()
}

/// Remove whisper.cpp annotations such as "[BLANK_AUDIO]" or "(music)".
pub fn clean_transcript(raw: &str) -> String {
    let mut out = String::new();
    let mut depth = 0;
    for c in raw.chars() {
        match c {
            '[' | '(' => depth += 1,
            ']' | ')' if depth > 0 => depth -= 1,
            c if depth == 0 => out.push(c),
            _ => {}
        }
    }
    drop_hallucinations(&out.split_whitespace().collect::<Vec<_>>().join(" "))
}

struct Args {
    lang: String,
    model: Option<PathBuf>,
    engine: Option<PathBuf>,
    max_seconds: u64,
    threads: usize,
    /// Test mode: read 16 kHz mono s16le samples from this file instead of a microphone.
    input: Option<PathBuf>,
}

const USAGE: &str = "\
usage: glissando-voice [options]
Records one utterance from the microphone and prints the recognized text.
Started by the glissando keyboard; there is no need to run it by hand.

  --lang LANG         speech language, or auto (default)
  --model PATH        whisper model file
  --engine PATH       whisper-cli binary
  --max-seconds N     stop recording after N seconds (default 30)
  --threads N         recognition threads
  --input PATH        read 16 kHz mono s16le samples instead of the microphone
  --check             exit 0 when a model and an engine are installed
  -h, --help          show this help";

fn parse_args() -> Args {
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let input = std::env::var_os("GLISSANDO_VOICE_TEST_INPUT").map(PathBuf::from);
    let mut a = Args { lang: "auto".into(), model: None, engine: None, max_seconds: 30, threads, input };
    let v: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < v.len() {
        let next = v.get(i + 1).cloned().unwrap_or_default();
        match v[i].as_str() {
            "--lang" | "--model" | "--engine" | "--max-seconds" | "--threads" | "--input" if i + 1 >= v.len() => {
                eprintln!("glissando-voice: {} needs a value\n{USAGE}", v[i]);
                std::process::exit(2);
            }
            "--lang" => a.lang = next,
            "--model" => a.model = Some(next.into()),
            "--engine" => a.engine = Some(next.into()),
            "--max-seconds" => a.max_seconds = next.parse().unwrap_or(30),
            "--threads" => a.threads = next.parse().unwrap_or(4),
            "--input" => a.input = Some(next.into()),
            "--check" => {
                // Exit 0 when a model and an engine are installed.
                let ok = find_model("").is_some() && find_in_path("whisper-cli").is_some();
                std::process::exit(if ok { 0 } else { 1 });
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            other => {
                // Never fall through to recording on a mistyped option.
                eprintln!("glissando-voice: unknown option {other}\n{USAGE}");
                std::process::exit(2);
            }
        }
        i += 2;
    }
    a
}

fn main() {
    let args = parse_args();
    let Some(model) = args.model.clone().or_else(|| find_model("")) else {
        say("error no speech model installed");
        std::process::exit(1);
    };
    let Some(engine) = args.engine.clone().or_else(|| find_in_path("whisper-cli")) else {
        say("error whisper-cli not found");
        std::process::exit(1);
    };
    // Control messages from the keyboard.
    let (ctl_tx, ctl_rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(l) => {
                    let _ = ctl_tx.send(l.trim().to_string());
                }
                Err(_) => break,
            }
        }
        // The keyboard is gone, so nobody can receive the text.
        let _ = ctl_tx.send("cancel".into());
    });
    // Start a recorder.
    let done = Arc::new(AtomicBool::new(false));
    let mut samples: Arc<Mutex<Vec<i16>>> = Arc::new(Mutex::new(Vec::new()));
    let mut rec = None;
    if let Some(f) = &args.input {
        // Simulated microphone for tests: real-time playback of a raw file.
        let data = std::fs::read(f).unwrap_or_default();
        let s2 = samples.clone();
        let d2 = done.clone();
        std::thread::spawn(move || {
            for chunk in data.chunks(3200) {
                if d2.load(Ordering::Relaxed) {
                    return;
                }
                s2.lock()
                    .unwrap()
                    .extend(chunk.chunks(2).filter(|c| c.len() == 2).map(|c| i16::from_le_bytes([c[0], c[1]])));
                std::thread::sleep(Duration::from_millis(100));
            }
        });
    } else {
        for cmd in recorders() {
            // Each attempt gets its own buffer: a failed recorder's reader
            // may still be running.
            let attempt = Arc::new(Mutex::new(Vec::new()));
            if let Some(c) = start_recorder(&cmd, &attempt, &done) {
                samples = attempt;
                rec = Some(c);
                break;
            }
        }
        if rec.is_none() {
            say("error no audio recorder delivered sound (parecord, pw-record or arecord)");
            std::process::exit(1);
        }
    }
    say("listening");
    let start = Instant::now();
    let mut last_level = 0usize;
    let mut endpointer = Endpointer::default();
    let mut cancelled = false;
    let mut stopped = false;
    loop {
        std::thread::sleep(Duration::from_millis(100));
        match ctl_rx.try_recv() {
            Ok(c) if c == "cancel" => {
                cancelled = true;
                break;
            }
            Ok(_) => {
                stopped = true;
                break;
            }
            Err(_) => {}
        }
        let (window, n) = {
            let s = samples.lock().unwrap();
            (rms(&s[last_level.min(s.len())..]), s.len())
        };
        last_level = n;
        say(&format!("level {:.2}", window.map_or(0.0, meter_level)));
        if !endpointer.feed(window, start.elapsed()) {
            break;
        }
        if start.elapsed() > Duration::from_secs(args.max_seconds) {
            break;
        }
    }
    done.store(true, Ordering::Relaxed);
    if let Some(mut r) = rec {
        let _ = r.kill();
        let _ = r.wait();
    }
    // The reader thread is not joined: a stuck recorder must not block us.
    if cancelled {
        return;
    }
    let audio = std::mem::take(&mut *samples.lock().unwrap());
    // A real microphone always picks up some noise. Samples that stay at
    // digital zero mean a muted or unrouted input, which no threshold fixes.
    if !endpointer.speech && is_digital_silence(&audio) {
        say("silent");
        return;
    }
    // A tap on stop means the user has spoken, even if too quietly for the
    // detector: let the speech engine decide.
    if !(endpointer.speech || stopped) || audio.len() < (RATE / 2) as usize {
        say("text ");
        return;
    }
    say("processing");
    let dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let wav = match spool_wav(&dir, &audio) {
        Ok(f) => f,
        Err(e) => {
            say(&format!("error {e}"));
            return;
        }
    };
    drop(audio);
    let threads = args.threads.max(1).to_string();
    let helper = std::process::id() as libc::pid_t;
    let mut engine_command = Command::new(&engine);
    // The audio lives only as long as this process: without this the engine
    // would outlive a killed helper and go on reading it.
    // SAFETY: prctl is async-signal-safe and touches no shared state.
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(&mut engine_command, move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            // The helper may have died just before the call above.
            if libc::getppid() != helper {
                libc::_exit(1);
            }
            Ok(())
        });
    }
    let result = engine_command
        .args(["-m"])
        .arg(&model)
        .args(["-f"])
        .arg(proc_path(&wav))
        // Greedy decoding: ~25 % faster than beam search on phone CPUs.
        .args(["-l", &args.lang, "-nt", "-np", "-sns", "-bs", "1", "-bo", "1", "-t", &threads])
        .stdin(Stdio::null())
        .output();
    drop(wav);
    match result {
        Ok(o) if o.status.success() => say(&format!("text {}", clean_transcript(&String::from_utf8_lossy(&o.stdout)))),
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr);
            let last = err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("");
            say(&format!("error speech engine failed ({}): {last}", o.status))
        }
        Err(e) => say(&format!("error {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcript_cleanup() {
        assert_eq!(clean_transcript(" [BLANK_AUDIO]\n Привет,  мир! (music)\n"), "Привет, мир!");
        assert_eq!(clean_transcript(" Редактор субтитров А.Синецкая Корректор А.Егорова"), "");
        assert_eq!(clean_transcript("Hello there. Thanks for watching!"), "Hello there.");
    }

    /// Feeds 100 ms windows and returns how many were taken before the
    /// endpointer stopped, and whether it heard speech.
    fn run(windows: &[Option<f64>]) -> (usize, bool) {
        let mut e = Endpointer::default();
        for (i, w) in windows.iter().enumerate() {
            if !e.feed(*w, Duration::from_millis(100 * (i as u64 + 1))) {
                return (i + 1, e.speech);
            }
        }
        (windows.len(), e.speech)
    }

    fn phrase(noise: f64, voice: f64) -> Vec<Option<f64>> {
        // Background with the usual jitter, 2 s of speech, then background.
        let jitter = [1.0, 1.4, 0.9, 1.8, 1.1, 1.3];
        let mut w: Vec<Option<f64>> = (0..10).map(|i| Some(noise * jitter[i % 6])).collect();
        w.extend((0..20).map(|_| Some(voice)));
        w.extend((0..90).map(|i| Some(noise * jitter[i % 6])));
        w
    }

    #[test]
    fn hears_a_quiet_voice_over_a_quiet_background() {
        // Measured on the FLX1s: background around 0.003, far below the old
        // fixed threshold of 0.015.
        let (n, speech) = run(&phrase(0.003, 0.01));
        assert!(speech);
        assert!((45..=50).contains(&n), "stops 1.6 s after speech: {n}");
    }

    #[test]
    fn hears_speech_from_a_very_quiet_microphone() {
        // Reported from an FLX1: background below 0.0006 (-64 dBFS), speech
        // 0.0015..0.004 (-56..-48 dBFS).
        let (n, speech) = run(&phrase(0.00045, 0.0017));
        assert!(speech);
        assert!((45..=50).contains(&n), "stops 1.6 s after speech: {n}");
        assert!(!run(&phrase(0.00045, 0.00045)).1, "its background alone");
    }

    #[test]
    fn background_jitter_is_not_speech() {
        let (n, speech) = run(&phrase(0.003, 0.003));
        assert!(!speech);
        assert_eq!(n, 81, "gives up after 8 s");
    }

    #[test]
    fn loud_background_needs_a_louder_voice() {
        assert!(!run(&phrase(0.02, 0.03)).1, "below the loud level and the floor margin");
        assert!(run(&phrase(0.02, 0.06)).1);
    }

    #[test]
    fn loud_speech_from_the_first_moment() {
        let mut w = vec![Some(0.6); 10];
        w.extend(vec![None; 30]);
        let (n, speech) = run(&w);
        assert!(speech);
        assert!(n < 30, "missing audio counts as silence: {n}");
    }

    #[test]
    fn a_single_click_is_not_speech() {
        let mut w = vec![Some(0.003); 10];
        w.push(Some(0.5));
        w.extend(vec![Some(0.003); 80]);
        assert!(!run(&w).1);
    }

    #[test]
    fn digital_silence() {
        assert!(is_digital_silence(&[]));
        assert!(is_digital_silence(&[0, 1, -2, 8, -8]));
        assert!(!is_digital_silence(&[0, 0, 300, 0]));
    }

    #[test]
    fn meter_is_logarithmic() {
        assert_eq!(meter_level(0.0), 0.0);
        assert!((meter_level(0.001) - 0.0).abs() < 1e-9);
        assert!((meter_level(0.01) - 0.5).abs() < 1e-9);
        assert!((meter_level(0.1) - 1.0).abs() < 1e-9);
        assert!(meter_level(0.003) > 0.2, "background shows");
        assert!(meter_level(0.009) - meter_level(0.003) > 0.2, "a quiet voice moves it");
    }

    #[test]
    fn finds_model_file_not_directory() {
        let d = std::env::temp_dir().join(format!("gv-models-{}", std::process::id()));
        std::fs::create_dir_all(d.join("voice")).unwrap();
        std::fs::write(d.join("voice/ggml-base-q8_0.bin"), b"x").unwrap();
        // SAFETY: test-only, single threaded at this point.
        unsafe { std::env::set_var("GLISSANDO_DATA_DIR", &d) };
        assert_eq!(find_model("").unwrap(), d.join("voice/ggml-base-q8_0.bin"));
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn wav_header() {
        let d = std::env::temp_dir().join(format!("gv-spool-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let f = spool_wav(&d, &[0, 1, -1]).unwrap();
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0, "the audio file must have no name");
        let b = std::fs::read(proc_path(&f)).unwrap();
        assert_eq!(&b[0..4], b"RIFF");
        assert_eq!(b.len(), 44 + 6);
        std::fs::remove_dir_all(d).unwrap();
    }
}
