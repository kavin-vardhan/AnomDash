use crate::{overlay, sessions, video};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Deserialize)]
pub struct GenerateRequest {
    pub sessions: Vec<String>,
    pub video: bool,
    pub masks: bool,
    pub previews: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Progress {
    pub session: String,
    pub step: String,
    pub state: String,
    pub done: u32,
    pub total: u32,
    pub message: String,
}

pub static CANCEL: AtomicBool = AtomicBool::new(false);
pub static BUSY: AtomicBool = AtomicBool::new(false);

struct QueuedTask {
    session: String,
    video: bool,
    masks: bool,
    previews: bool,
    quality: video::VideoQuality,
    auto: bool,
}

static QUEUE: OnceLock<Mutex<VecDeque<QueuedTask>>> = OnceLock::new();

fn queue() -> &'static Mutex<VecDeque<QueuedTask>> {
    QUEUE.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn p(session: &str, step: &str, state: &str, done: u32, total: u32, message: impl Into<String>) -> Progress {
    Progress { session: session.to_string(), step: step.to_string(), state: state.to_string(), done, total, message: message.into() }
}

struct Throttle {
    last: Mutex<Instant>,
}

impl Throttle {
    fn new() -> Self {
        Throttle { last: Mutex::new(Instant::now() - Duration::from_secs(1)) }
    }
    fn ready(&self, force: bool) -> bool {
        let mut l = self.last.lock().unwrap();
        if force || l.elapsed() >= Duration::from_millis(120) {
            *l = Instant::now();
            true
        } else {
            false
        }
    }
}

struct BusyGuard;

impl Drop for BusyGuard {
    fn drop(&mut self) {
        BUSY.store(false, Ordering::SeqCst);
    }
}

pub fn enqueue(
    req: GenerateRequest,
    quality: video::VideoQuality,
    auto: bool,
    emit: impl Fn(Progress) + Send + Sync + 'static,
) {
    if req.sessions.is_empty() || (!req.video && !req.masks && !req.previews) {
        return;
    }
    {
        let mut q = queue().lock().unwrap_or_else(|e| e.into_inner());
        for s in &req.sessions {
            emit(p(s, "all", "queued", 0, 0, if auto { "Auto-generating…" } else { "Waiting" }));
            q.push_back(QueuedTask {
                session: s.clone(),
                video: req.video,
                masks: req.masks,
                previews: req.previews,
                quality,
                auto,
            });
        }
    }
    if BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    CANCEL.store(false, Ordering::SeqCst);
    std::thread::spawn(move || {
        let mut guard = Some(BusyGuard);
        loop {
            let next = { queue().lock().unwrap_or_else(|e| e.into_inner()).pop_front() };
            let Some(task) = next else {
                drop(guard.take());
                let more = { !queue().lock().unwrap_or_else(|e| e.into_inner()).is_empty() };
                if more && !BUSY.swap(true, Ordering::SeqCst) {
                    guard = Some(BusyGuard);
                    continue;
                }
                emit(p("*", "all", "done", 0, 0, "Finished"));
                return;
            };
            let s = &task.session;
            if CANCEL.load(Ordering::SeqCst) {
                emit(p(s, "all", "cancelled", 0, 0, "Cancelled"));
                continue;
            }
            let session = PathBuf::from(s);
            let mut errors: Vec<String> = Vec::new();
            let mut notes: Vec<String> = Vec::new();

            if task.masks {
                if task.auto && !sessions::has_pending_masks(&session) {
                } else {
                    emit(p(s, "masks", "running", 0, 1, "Releasing target masks"));
                    match sessions::release_masks(&session) {
                        Ok(n) => notes.push(format!("{n} masks")),
                        Err(e) => errors.push(e),
                    }
                }
            }

            if task.video && !CANCEL.load(Ordering::SeqCst) {
                let spec = sessions::video_spec(&session);
                let th = Throttle::new();
                let sref = s.clone();
                let emit_ref = &emit;
                let progress = move |done: u32, total: u32| {
                    if th.ready(done >= total) {
                        emit_ref(p(&sref, "video", "running", done, total, "Encoding 30 fps video"));
                    }
                };
                emit(p(s, "video", "running", 0, 0, "Encoding 30 fps video"));
                let job = video::VideoJob {
                    frames_dir: spec.frames_dir,
                    out_path: spec.out_path,
                    fps: spec.fps,
                    quality: task.quality,
                };
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| video::encode_mp4(&job, &progress, &CANCEL))) {
                    Ok(Ok(r)) => {
                        notes.push(format!("video {} frames", r.frames));
                        let mut st = sessions::read_state(&session);
                        st.video = serde_json::to_value(&r).ok();
                        let _ = sessions::write_state(&session, &st);
                    }
                    Ok(Err(e)) => {
                        if e != "cancelled" {
                            errors.push(format!("Video: {e}"));
                        }
                    }
                    Err(_) => {
                        errors.push("Video: unexpected encoder error".to_string());
                    }
                }
            }

            if task.previews && !CANCEL.load(Ordering::SeqCst) {
                let th = Throttle::new();
                let sref = s.clone();
                let emit_ref = &emit;
                let progress = move |done: u32, total: u32| {
                    if th.ready(done >= total) {
                        emit_ref(p(&sref, "previews", "running", done, total, "Drawing labelled previews"));
                    }
                };
                emit(p(s, "previews", "running", 0, 0, "Drawing labelled previews"));
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| overlay::render_outlines(&session, &sessions::preview_dir(&session), &progress, &CANCEL))) {
                    Ok(Ok(r)) => {
                        notes.push(format!("{} previews", r.images_written));
                        let mut st = sessions::read_state(&session);
                        st.previews = serde_json::to_value(&r).ok();
                        let _ = sessions::write_state(&session, &st);
                    }
                    Ok(Err(e)) => {
                        if e != "cancelled" {
                            errors.push(format!("Previews: {e}"));
                        }
                    }
                    Err(_) => {
                        errors.push("Previews: unexpected preview error".to_string());
                    }
                }
            }

            if CANCEL.load(Ordering::SeqCst) {
                emit(p(s, "all", "cancelled", 0, 0, "Cancelled"));
            } else if errors.is_empty() {
                emit(p(s, "all", "done", 1, 1, notes.join(" · ")));
            } else {
                emit(p(s, "all", "error", 0, 0, errors.join(" · ")));
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::{Arc, Mutex};

    #[test]
    fn sequential_auto_generate_runs_three_times() {
        let base = std::env::temp_dir().join(format!("anomdash_gen3_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let events = Arc::new(Mutex::new(Vec::<Progress>::new()));
        for run in 0..3u32 {
            let sess = base.join(format!("session_test_{run}"));
            let frames = sess.join("Actual_Frames");
            fs::create_dir_all(&frames).unwrap();
            for i in 0..4u32 {
                let mut img = image::RgbImage::new(64, 64);
                for px in img.pixels_mut() {
                    *px = image::Rgb([(run * 50 + i * 20) as u8, 120, 200]);
                }
                img.save(frames.join(format!("frame_{i:05}.jpg"))).unwrap();
            }
            fs::write(
                sess.join("annotation.json"),
                r#"{"session_id":"s","video":{"path":"","frames_dir":"Actual_Frames","fps":10,"target_fps":30,"total_frames":4},"anomalies":[]}"#,
            )
            .unwrap();
            fs::write(sess.join("labels.jsonl"), "").unwrap();
            let ev = events.clone();
            enqueue(
                GenerateRequest {
                    sessions: vec![sess.to_string_lossy().to_string()],
                    video: true,
                    masks: false,
                    previews: true,
                },
                video::VideoQuality::VisuallyLossless,
                true,
                move |pr| {
                    ev.lock().unwrap().push(pr);
                },
            );
            let start = Instant::now();
            while BUSY.load(Ordering::SeqCst) {
                assert!(start.elapsed() < Duration::from_secs(30), "worker hung on run {run}");
                std::thread::sleep(Duration::from_millis(25));
            }
            let mp4 = sess.join(format!("Video_Clip\\session_test_{run}.mp4"));
            assert!(mp4.is_file(), "missing mp4 on run {run}: {:?}", events.lock().unwrap());
        }
        let _ = fs::remove_dir_all(&base);
    }
}
