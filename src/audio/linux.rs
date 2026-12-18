use std::{
    io,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::Mutex,
    time::Duration,
};

use futures::{FutureExt, future::Shared};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
    task::AbortHandle,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Backend {
    Alsa,
    PipeWire,
}

pub struct LinuxAudio {
    arecord: PathBuf,
    aplay: PathBuf,
    backend: Backend,
    runtime_dir: Option<PathBuf>,
    output: Mutex<Output>,
}

#[derive(Default)]
struct Output {
    generation: u64,
    current: Option<Arc<Session>>,
}

/// A contiguous burst of audio shares a single aplay process. Cancellation
/// never waits behind the data channel, even when the child's pipe is full.
struct Session {
    tx: mpsc::Sender<Pcm>,
    stop: CancellationToken,
    worker: AbortHandle,
    completion: Shared<BoxFuture<'static, Result<(), String>>>,
}

impl Default for LinuxAudio {
    fn default() -> Self {
        Self::new()
    }
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let fallback = PathBuf::from("/usr/bin").join(name);
    fallback.is_file().then_some(fallback)
}

fn pipewire_runtime_dir() -> Option<PathBuf> {
    let rt = crate::desktop::cp0::runtime_dir_path();
    let sock = rt.join("pipewire-0");
    UnixStream::connect(&sock).ok().map(|_| rt)
}

impl LinuxAudio {
    pub fn new() -> Self {
        if let (Some(pw_cat), Some(rt)) = (find_in_path("pw-cat"), pipewire_runtime_dir()) {
            tracing::info!("Linux audio using PipeWire via {}", pw_cat.display());
            return Self {
                arecord: pw_cat.clone(),
                aplay: pw_cat,
                backend: Backend::PipeWire,
                runtime_dir: Some(rt),
                output: Mutex::default(),
            };
        }
        Self::with_programs("arecord", "aplay")
    }

    /// Supply executable paths without changing PATH or invoking a shell.
    pub fn with_programs(arecord: impl Into<PathBuf>, aplay: impl Into<PathBuf>) -> Self {
        Self {
            arecord: arecord.into(),
            aplay: aplay.into(),
            backend: Backend::Alsa,
            runtime_dir: None,
            output: Mutex::default(),
        }
    }

    async fn finish(&self, session: Arc<Session>) -> Result<(), AudioError> {
        let result = session.completion.clone().await;
        let mut output = self.output.lock().unwrap();
        if output
            .current
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(active, &session))
        {
            output.current = None;
        }
        result.map_err(AudioError::Playback)
    }
}

impl Drop for LinuxAudio {
    fn drop(&mut self) {
        if let Some(session) = &self.output.get_mut().unwrap().current {
            session.stop.cancel();
        }
    }
}

impl AudioBackend for LinuxAudio {
    fn capture_16k(&self) -> BoxStream<'static, Result<Pcm, AudioError>> {
        let (tx, rx) = mpsc::channel(QUEUE_DEPTH);
        let program = self.arecord.clone();
        let backend = self.backend;
        let runtime_dir = self.runtime_dir.clone();
        tokio::spawn(async move {
            if let Err(error) = capture(&program, backend, runtime_dir.as_deref(), &tx).await {
                let _ = tx.send(Err(error)).await;
            }
        });
        capture_stream(rx)
    }

    fn play_24k(&self, mut pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
        let generation = self.output.lock().unwrap().generation;
        Box::pin(async move {
            while !pcm.is_empty() {
                let session = {
                    let mut output = self.output.lock().unwrap();
                    if generation != output.generation {
                        return Ok(());
                    }
                    let Some(active) = &output.current else {
                        output.current = Some(Arc::new(Session::start(
                            &self.aplay,
                            self.backend,
                            self.runtime_dir.as_deref(),
                            pcm,
                        )?));
                        return Ok(());
                    };
                    active.clone()
                };
                if !session.stop.is_cancelled() {
                    match session.tx.send(pcm).await {
                        Ok(()) => return Ok(()),
                        Err(error) => pcm = error.0,
                    }
                }
                // EOF was already sent. Wait for the device to drain before
                // opening a new process, unless a flush invalidated this frame.
                self.finish(session).await?;
            }
            Ok(())
        })
    }

    fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>> {
        Box::pin(async {
            let session = {
                let mut output = self.output.lock().unwrap();
                output.generation += 1;
                let Some(active) = &output.current else {
                    return Ok(());
                };
                active.stop.cancel();
                active.clone()
            };
            self.finish(session).await
        })
    }

    fn is_playing(&self) -> bool {
        self.output
            .lock()
            .unwrap()
            .current
            .as_ref()
            .is_some_and(|s| !s.worker.is_finished())
    }
}

fn command(
    program: &Path,
    backend: Backend,
    runtime_dir: Option<&Path>,
    recording: bool,
    rate: &str,
) -> Command {
    let mut cmd = Command::new(program);
    match backend {
        Backend::Alsa => {
            cmd.args(["-f", "S16_LE", "-r", rate, "-c", "1", "-t", "raw"]);
        }
        Backend::PipeWire => {
            cmd.args([
                if recording { "--record" } else { "--playback" },
                "--rate",
                rate,
                "--channels",
                "1",
                "--format",
                "s16",
                "--raw",
                "--latency",
                if recording { "20ms" } else { "40ms" },
                "-",
            ]);
            if let Some(rt) = runtime_dir {
                cmd.env("XDG_RUNTIME_DIR", rt);
            }
        }
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    cmd
}

fn unavailable(program: &Path, error: io::Error) -> AudioError {
    AudioError::Unavailable(format!("{}: {error}", program.display()))
}

fn check_exit(status: ExitStatus) -> io::Result<()> {
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(status.to_string()))
    }
}

/// Calibrate CardputerZero's onboard ES8389 AMIC gain after PipeWire opens the capture
/// stream (PipeWire's stream-open hook otherwise resets ADCL Capture Volume to 135 / -28 dB).
/// Retries transient I2C-1 -5 errors and uses non-root `amixer -c 1`.
fn ensure_cp0_mic_gain() {
    if !crate::desktop::cp0::is_cardputerzero() {
        return;
    }
    let set = |args: &[&str]| {
        for _ in 0..5 {
            if let Ok(status) = std::process::Command::new("amixer")
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                && status.success()
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(35));
        }
    };
    // Ensure onboard AMIC routing (numid=28: 0=AMIC, numid=6: 1=Line 1P, numid=7: 2=Line 1N)
    // and sweet-spot gain: PGA 12 (+36 dB) + ADC 216 (+12.5 dB) -> quiet ambient ~40-65 RMS,
    // speech 700..5000 RMS (cleanly above DeskDive VoiceGate's 480 RMS threshold without
    // false barge-in interrupts on ambient room noise).
    set(&["-q", "-c", "1", "cset", "numid=28", "0"]);
    set(&["-q", "-c", "1", "cset", "numid=6", "1"]);
    set(&["-q", "-c", "1", "cset", "numid=7", "2"]);
    set(&["-q", "-c", "1", "cset", "numid=4", "12"]);
    set(&["-q", "-c", "1", "cset", "numid=5", "12"]);
    set(&["-q", "-c", "1", "cset", "numid=2", "216"]);
    set(&["-q", "-c", "1", "cset", "numid=3", "216"]);
}

async fn capture_once(
    program: &Path,
    backend: Backend,
    runtime_dir: Option<&Path>,
    tx: &mpsc::Sender<Result<Pcm, AudioError>>,
) -> Result<(), AudioError> {
    let mut child = command(program, backend, runtime_dir, true, "16000")
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|err| unavailable(program, err))?;
    if backend == Backend::PipeWire {
        // Apply ES8389 mic gain *after* PipeWire connects the capture node so WirePlumber
        // does not overwrite ADCL back to 135 (-28 dB). A second delayed pass covers heavy
        // system load or transient I2C-1 bus errors during stream negotiation.
        tokio::spawn(async {
            tokio::time::sleep(Duration::from_millis(150)).await;
            let _ = tokio::task::spawn_blocking(ensure_cp0_mic_gain).await;
            tokio::time::sleep(Duration::from_millis(650)).await;
            let _ = tokio::task::spawn_blocking(ensure_cp0_mic_gain).await;
        });
    }
    // Skip ~440 ms of initial PipeWire/ADC wake-up & gain-settle frames so startup never
    // false-triggers voice activity detection.
    let warmup_frames = if backend == Backend::PipeWire { 22 } else { 0 };
    // Dropping a capture stream must also interrupt a read from a silent device.
    let result = tokio::select! {
        _ = tx.closed() => Ok(()),
        result = read_frames(&mut child, warmup_frames, tx) => {
            result.map_err(|err| AudioError::Capture(err.to_string()))
        }
    };
    if child.id().is_some() {
        let _ = child.kill().await;
    }
    result
}

async fn capture(
    program: &Path,
    backend: Backend,
    runtime_dir: Option<&Path>,
    tx: &mpsc::Sender<Result<Pcm, AudioError>>,
) -> Result<(), AudioError> {
    if backend != Backend::PipeWire {
        return capture_once(program, backend, runtime_dir, tx).await;
    }
    let mut consecutive_failures = 0u32;
    loop {
        let started = std::time::Instant::now();
        match capture_once(program, backend, runtime_dir, tx).await {
            Ok(()) if tx.is_closed() => return Ok(()),
            Ok(()) => {
                // Unexpected clean EOF while still listening (e.g., PipeWire daemon reload).
                if started.elapsed() >= Duration::from_secs(5) {
                    consecutive_failures = 0;
                }
                consecutive_failures += 1;
                if consecutive_failures > 15 {
                    return Ok(());
                }
                tracing::warn!(
                    "PipeWire capture stream ended unexpectedly; reconnecting (attempt {consecutive_failures}/15)"
                );
            }
            Err(err) => {
                if tx.is_closed() {
                    return Ok(());
                }
                if started.elapsed() >= Duration::from_secs(5) {
                    consecutive_failures = 0;
                }
                consecutive_failures += 1;
                if consecutive_failures > 15 {
                    return Err(err);
                }
                tracing::warn!(
                    "PipeWire capture interrupted ({err}); reconnecting (attempt {consecutive_failures}/15)"
                );
            }
        }
        let backoff = Duration::from_millis((500 * u64::from(consecutive_failures)).min(3000));
        tokio::select! {
            _ = tx.closed() => return Ok(()),
            _ = tokio::time::sleep(backoff) => {}
        }
        // Wait briefly for PipeWire socket if systemd just restarted pipewire.service.
        for _ in 0..10 {
            if tx.is_closed() {
                return Ok(());
            }
            if pipewire_runtime_dir().is_some() {
                break;
            }
            tokio::select! {
                _ = tx.closed() => return Ok(()),
                _ = tokio::time::sleep(Duration::from_millis(300)) => {}
            }
        }
    }
}

async fn read_frames(
    child: &mut Child,
    mut skip_frames: usize,
    tx: &mpsc::Sender<Result<Pcm, AudioError>>,
) -> io::Result<()> {
    let mut stdout = child.stdout.take().unwrap();
    let mut frame = [0; CAPTURE_SAMPLES * 2];
    let mut filled = 0;
    loop {
        let read = stdout.read(&mut frame[filled..]).await?;
        filled += read;
        if filled == frame.len() || read == 0 {
            if filled >= 2 {
                if skip_frames > 0 {
                    skip_frames -= 1;
                } else {
                    let samples = frame[..filled]
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|bytes| i16::from_le_bytes(*bytes))
                        .collect();
                    tx.send(Ok(samples))
                        .await
                        .map_err(|_| io::ErrorKind::BrokenPipe)?;
                }
            }
            if read == 0 {
                if !filled.is_multiple_of(2) {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                return check_exit(child.wait().await?);
            }
            filled = 0;
        }
    }
}

impl Session {
    fn start(
        program: &Path,
        backend: Backend,
        runtime_dir: Option<&Path>,
        first: Pcm,
    ) -> Result<Self, AudioError> {
        let mut child = command(program, backend, runtime_dir, false, "24000")
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|err| unavailable(program, err))?;
        let (tx, rx) = mpsc::channel(QUEUE_DEPTH);
        let stop = CancellationToken::new();
        let cancelled = stop.clone();
        let task = tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = cancelled.cancelled() => child.kill().await,
                result = write_frames(&mut child, first, rx) => {
                    if result.is_err() && child.id().is_some() {
                        let _ = child.kill().await;
                    }
                    result
                }
            }
        });
        let worker = task.abort_handle();
        let completion = async move {
            task.await
                .map_err(|err| err.to_string())?
                .map_err(|err| err.to_string())
        }
        .boxed()
        .shared();
        Ok(Self {
            tx,
            stop,
            worker,
            completion,
        })
    }
}

async fn write_frames(
    child: &mut Child,
    mut frame: Pcm,
    mut rx: mpsc::Receiver<Pcm>,
) -> io::Result<()> {
    // Allow two 20 ms packet intervals before signalling EOF to aplay.
    const IDLE: Duration = Duration::from_millis(40);
    // Keep the pipe in Child until a normal EOF. Cancelling this future must
    // signal the player before closing its pipe can trigger a device drain.
    let stdin = child.stdin.as_mut().unwrap();
    let mut buffer = [0; 4096];
    loop {
        for samples in frame.chunks(buffer.len() / 2) {
            for (sample, bytes) in samples.iter().zip(buffer.as_chunks_mut::<2>().0.iter_mut()) {
                *bytes = sample.to_le_bytes();
            }
            stdin.write_all(&buffer[..samples.len() * 2]).await?;
        }
        frame = match timeout(IDLE, rx.recv()).await {
            Ok(Some(next)) => next,
            Ok(None) => break,
            Err(_) => {
                // A sender may have committed a packet between timeout and close.
                rx.close();
                let Some(next) = rx.recv().await else { break };
                next
            }
        };
    }
    drop(child.stdin.take());
    check_exit(child.wait().await?)
}
