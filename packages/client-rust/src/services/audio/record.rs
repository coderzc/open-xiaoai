use std::future::Future;
use std::process::Stdio;
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::sync::{watch, Mutex};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use crate::base::AppError;

use super::config::{AudioConfig, AUDIO_CONFIG};

#[derive(PartialEq)]
enum State {
    Idle,
    Recording,
}

const A113_CAPTURE_BITS_PER_SAMPLE: u16 = 32;
const IO_TIMEOUT: Duration = Duration::from_secs(1);
const RESTART_DELAY: Duration = Duration::from_secs(1);

struct RecorderInner {
    state: State,
    stop_tx: Option<watch::Sender<bool>>,
    arecord_child: Arc<Mutex<Option<Child>>>,
    read_thread: Option<JoinHandle<()>>,
}

pub struct AudioRecorder {
    inner: Mutex<RecorderInner>,
}

static INSTANCE: LazyLock<AudioRecorder> = LazyLock::new(AudioRecorder::new);

impl AudioRecorder {
    fn new() -> Self {
        Self {
            inner: Mutex::new(RecorderInner {
                state: State::Idle,
                stop_tx: None,
                arecord_child: Arc::new(Mutex::new(None)),
                read_thread: None,
            }),
        }
    }

    pub fn instance() -> &'static Self {
        &INSTANCE
    }

    pub async fn stop_recording(&self) -> Result<(), AppError> {
        let mut inner = self.inner.lock().await;
        if inner.state == State::Idle
            && inner.read_thread.is_none()
            && inner.arecord_child.lock().await.is_none()
        {
            return Ok(());
        }

        cleanup_inner(&mut inner).await;
        if inner.state != State::Idle {
            return Err("failed to stop recording cleanly".into());
        }
        Ok(())
    }

    pub async fn start_recording<F, Fut>(
        &self,
        on_stream: F,
        config: Option<AudioConfig>,
    ) -> Result<(), AppError>
    where
        F: Fn(Vec<u8>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), AppError>> + Send + 'static,
    {
        let mut inner = self.inner.lock().await;
        if inner.state == State::Recording {
            let stopping = inner.stop_tx.as_ref().is_some_and(|tx| *tx.borrow());
            let alive = inner
                .read_thread
                .as_ref()
                .is_some_and(|handle| !handle.is_finished());
            if !stopping && alive {
                return Ok(());
            }
            cleanup_inner(&mut inner).await;
            if inner.state != State::Idle {
                return Err("previous recording is still stopping".into());
            }
        }

        let requested_config = config.unwrap_or_else(|| (*AUDIO_CONFIG).clone());
        let capture_config = capture_config_for_recording(&requested_config);
        let mut initial_child = spawn_arecord(&capture_config)?;
        let initial_stdout = initial_child.stdout.take().unwrap();
        *inner.arecord_child.lock().await = Some(initial_child);

        let (stop_tx, mut stop_rx) = watch::channel(false);
        let arecord_child = inner.arecord_child.clone();

        let read_thread = tokio::spawn(async move {
            let bytes_per_sample = (capture_config.bits_per_sample.max(8) / 8) as usize;
            let bytes_per_frame = bytes_per_sample * capture_config.channels.max(1) as usize;
            let target_frames = capture_config.buffer_size.max(1) as usize;
            let read_frames = capture_config.period_size.max(1) as usize;
            let target_size = target_frames * bytes_per_frame;
            let read_size = read_frames * bytes_per_frame;

            let mut accumulated_data = Vec::with_capacity(target_size * 2);
            let mut buffer = vec![0u8; read_size];
            let mut stdout_opt = Some(initial_stdout);

            loop {
                let mut stdout = match stdout_opt.take() {
                    Some(stdout) => stdout,
                    None => match spawn_arecord(&capture_config).map_err(|err| err.to_string()) {
                        Ok(mut child) => {
                            let stdout = child.stdout.take().unwrap();
                            let mut guard = arecord_child.lock().await;
                            if *stop_rx.borrow() {
                                let _ = timeout(IO_TIMEOUT, child.kill()).await;
                                break;
                            }
                            *guard = Some(child);
                            drop(guard);
                            println!("✅ 录音进程已重新拉起");
                            stdout
                        }
                        Err(err) => {
                            println!("❌ 重新拉起录音进程失败: {err}");
                            tokio::select! {
                                biased;
                                _ = stop_rx.changed() => {
                                    if *stop_rx.borrow() {
                                        break;
                                    }
                                }
                                _ = tokio::time::sleep(RESTART_DELAY) => {}
                            }
                            continue;
                        }
                    },
                };

                accumulated_data.clear();
                let mut stopped = false;

                loop {
                    tokio::select! {
                        biased;
                        _ = stop_rx.changed() => {
                            if *stop_rx.borrow() {
                                stopped = true;
                                break;
                            }
                        }
                        res = timeout(IO_TIMEOUT, stdout.read(&mut buffer)) => {
                            match res {
                                Ok(Ok(size)) if size > 0 => {
                                    accumulated_data.extend_from_slice(&buffer[..size]);
                                    while accumulated_data.len() >= target_size {
                                        let data_to_send =
                                            accumulated_data.drain(..target_size).collect::<Vec<u8>>();
                                        let data_to_send = transform_stream_chunk(
                                            data_to_send,
                                            &requested_config,
                                            &capture_config,
                                        );
                                        if !data_to_send.is_empty() {
                                            tokio::select! {
                                                biased;
                                                _ = stop_rx.changed() => {
                                                    if *stop_rx.borrow() {
                                                        stopped = true;
                                                        break;
                                                    }
                                                }
                                                _ = on_stream(data_to_send) => {}
                                            }
                                            if stopped {
                                                break;
                                            }
                                        }
                                    }
                                    if stopped {
                                        break;
                                    }
                                }
                                _ => break,
                            }
                        }
                    }
                }

                drop(stdout);
                let mut child_cleared = kill_stored_child(&arecord_child).await;
                while !child_cleared {
                    if stopped || *stop_rx.borrow() {
                        break;
                    }
                    println!("⚠️ 等待旧录音进程退出，1s 后重试...");
                    tokio::select! {
                        biased;
                        _ = stop_rx.changed() => {
                            if *stop_rx.borrow() {
                                stopped = true;
                                break;
                            }
                        }
                        _ = tokio::time::sleep(RESTART_DELAY) => {}
                    }
                    child_cleared = kill_stored_child(&arecord_child).await;
                }

                if stopped || *stop_rx.borrow() {
                    break;
                }

                println!("⚠️ 录音进程异常退出，1s 后自动重启...");
                tokio::select! {
                    biased;
                    _ = stop_rx.changed() => {
                        if *stop_rx.borrow() {
                            break;
                        }
                    }
                    _ = tokio::time::sleep(RESTART_DELAY) => {}
                }
            }
        });

        inner.stop_tx = Some(stop_tx);
        inner.read_thread = Some(read_thread);
        inner.state = State::Recording;
        Ok(())
    }
}

async fn kill_stored_child(arecord_child: &Mutex<Option<Child>>) -> bool {
    let mut guard = arecord_child.lock().await;
    if let Some(child) = guard.as_mut() {
        let _ = timeout(IO_TIMEOUT, child.kill()).await;
        if child.try_wait().ok().flatten().is_some() {
            *guard = None;
        }
    }
    guard.is_none()
}

async fn cleanup_inner(inner: &mut RecorderInner) {
    if let Some(stop_tx) = inner.stop_tx.as_ref() {
        let _ = stop_tx.send(true);
    }

    if let Some(read_thread) = inner.read_thread.as_mut() {
        if !read_thread.is_finished() && timeout(IO_TIMEOUT, &mut *read_thread).await.is_err() {
            read_thread.abort();
            let _ = timeout(IO_TIMEOUT, &mut *read_thread).await;
        }
        if read_thread.is_finished() {
            inner.read_thread = None;
        }
    }

    let child_cleared = kill_stored_child(&inner.arecord_child).await;
    if inner.read_thread.is_none() && child_cleared {
        inner.stop_tx = None;
        inner.state = State::Idle;
    }
}

fn capture_config_for_recording(requested: &AudioConfig) -> AudioConfig {
    let mut capture = requested.clone();
    if requested.bits_per_sample == 16 {
        capture.bits_per_sample = A113_CAPTURE_BITS_PER_SAMPLE;
    }
    capture
}

fn transform_stream_chunk(
    chunk: Vec<u8>,
    requested: &AudioConfig,
    capture: &AudioConfig,
) -> Vec<u8> {
    if requested.bits_per_sample != 16 || capture.bits_per_sample != A113_CAPTURE_BITS_PER_SAMPLE {
        return chunk;
    }
    convert_a113_s32_to_s16(&chunk)
}

fn convert_a113_s32_to_s16(chunk: &[u8]) -> Vec<u8> {
    if chunk.len() % 4 != 0 {
        return Vec::new();
    }

    let frame_count = chunk.len() / 4;
    let mut out = vec![0u8; frame_count * 2];

    for frame in 0..frame_count {
        let base = frame * 4;
        let sample = i32::from_le_bytes([
            chunk[base],
            chunk[base + 1],
            chunk[base + 2],
            chunk[base + 3],
        ]);
        // A113 PDM data lives in lower 24 bits of S32_LE: shift by 8 (not 16).
        let mapped = (sample >> 8).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        let out_base = frame * 2;
        out[out_base..out_base + 2].copy_from_slice(&mapped.to_le_bytes());
    }

    out
}

fn spawn_arecord(config: &AudioConfig) -> Result<Child, AppError> {
    let child = Command::new("arecord")
        .args([
            "--quiet",
            "-t",
            "raw",
            "-D",
            &config.pcm,
            "-f",
            &format!("S{}_LE", config.bits_per_sample),
            "-r",
            &config.sample_rate.to_string(),
            "-c",
            &config.channels.to_string(),
            "--buffer-size",
            &config.buffer_size.to_string(),
            "--period-size",
            &config.period_size.to_string(),
        ])
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(child)
}
