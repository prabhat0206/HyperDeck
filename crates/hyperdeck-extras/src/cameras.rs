use hyperdeck_core::config::{CameraSource, ConfigStore};
use hyperdeck_core::helpers::find_panel_widget;
use hyperdeck_integrations::tool_process::find_tool;
use regex::Regex;
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::sync::Notify;
use url::Url;

pub const MAX_CAMERAS: usize = 8;
pub const MAX_RUNNING: usize = 4;
pub const DEFAULT_FPS: i32 = 5;
pub const MAX_FPS: i32 = 10;
const KEEP_MS: i64 = 10_000;
const STALL_MS: i64 = 20_000;
const FRESH_MS: i64 = 5_000;
const MAX_BACKOFF_MS: i64 = 60_000;

static USERINFO_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"://[^/\s@?#]*@").unwrap());
static SECRET_PARAM_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)((?:pass(?:word)?|pwd|token|key|auth|secret)=)[^&\s]*").unwrap());

pub struct JpegSplitter {
    buf: Vec<u8>,
    max_bytes: usize,
}

impl JpegSplitter {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            buf: Vec::with_capacity(64 * 1024),
            max_bytes,
        }
    }

    pub fn push(&mut self, data: &[u8]) -> Vec<Vec<u8>> {
        if self.buf.len() + data.len() > self.max_bytes {
            self.buf.clear();
            if data.len() > self.max_bytes {
                return Vec::new();
            }
        }
        self.buf.extend_from_slice(data);
        let mut frames = Vec::new();
        loop {
            let Some(start) = find_marker(&self.buf, 0xff, 0xd8) else {
                let keep = self.buf.last().copied() == Some(0xff);
                self.buf.clear();
                if keep {
                    self.buf.push(0xff);
                }
                break;
            };
            if start > 0 {
                self.buf.drain(..start);
            }
            if self.buf.len() < 4 {
                break;
            }
            let Some(end_rel) = find_marker(&self.buf[2..], 0xff, 0xd9) else {
                break;
            };
            let size = end_rel + 4;
            frames.push(self.buf[..size].to_vec());
            self.buf.drain(..size);
        }
        frames
    }
}

fn find_marker(hay: &[u8], b0: u8, b1: u8) -> Option<usize> {
    hay.windows(2).position(|w| w[0] == b0 && w[1] == b1)
}

struct FfmpegHandle {
    ended: Arc<AtomicBool>,
    errors: Arc<Mutex<VecDeque<String>>>,
    stop: Arc<Notify>,
}

impl FfmpegHandle {
    fn stop_now(&self) {
        self.ended.store(true, Ordering::Release);
        self.stop.notify_waiters();
    }

    fn last_error(&self) -> Option<String> {
        let g = self.errors.lock().unwrap();
        if g.is_empty() {
            None
        } else {
            Some(g.iter().cloned().collect::<Vec<_>>().join(" | "))
        }
    }
}

struct Feed {
    source: CameraSource,
    run: Option<Arc<FfmpegHandle>>,
    frame: Option<Vec<u8>>,
    frame_at: i64,
    started_at: i64,
    wanted_until: i64,
    retry_at: i64,
    backoff: i64,
    generation: u64,
    frame_seq: u64,
    served: HashMap<String, u64>,
    got_frame: bool,
    state: String,
}

impl Feed {
    fn new(source: CameraSource) -> Self {
        Self {
            source,
            run: None,
            frame: None,
            frame_at: 0,
            started_at: 0,
            wanted_until: 0,
            retry_at: 0,
            backoff: 0,
            generation: 0,
            frame_seq: 0,
            served: HashMap::new(),
            got_frame: false,
            state: "starting".to_string(),
        }
    }
}

pub struct CameraFeeds {
    config: ConfigStore,
    feeds: Mutex<HashMap<String, Feed>>,
    shutdown: Arc<Notify>,
}

impl CameraFeeds {
    pub fn new(config: ConfigStore) -> Arc<Self> {
        Arc::new(Self {
            config,
            feeds: Mutex::new(HashMap::new()),
            shutdown: Arc::new(Notify::new()),
        })
    }

    pub fn stop(&self) {
        self.shutdown.notify_waiters();
        let handles: Vec<Arc<FfmpegHandle>> = {
            let mut g = self.feeds.lock().unwrap();
            let list = g.values().filter_map(|f| f.run.clone()).collect();
            g.clear();
            list
        };
        for h in handles {
            h.stop_now();
        }
    }

    pub fn frame(
        self: &Arc<Self>,
        device_id: Option<&str>,
        widget_key: Option<&str>,
        fresh: bool,
    ) -> (u16, Option<Vec<u8>>, String) {
        let now = mono_ms();
        let cfg = self.config.get();
        let Some(widget) = find_panel_widget(&cfg, device_id, widget_key, "camera") else {
            return (404, None, "unknown".to_string());
        };
        let cam_id = widget.opt_str("camera").unwrap_or("");
        let Some(source) = cfg.cameras.sources.iter().find(|s| s.id == cam_id).cloned() else {
            return (404, None, "pick".to_string());
        };

        let mut g = self.feeds.lock().unwrap();
        if !g.contains_key(cam_id) {
            if g.len() >= MAX_RUNNING {
                return (503, None, "busy".to_string());
            }
            g.insert(cam_id.to_string(), Feed::new(source));
        }
        let feed = g.get_mut(cam_id).unwrap();
        feed.wanted_until = now + KEEP_MS;
        if feed.run.is_none() && now >= feed.retry_at {
            self.start_locked(feed, cam_id, now, &cfg.cameras.ffmpeg);
        }
        if let Some(ref jpeg) = feed.frame {
            if now - feed.frame_at <= FRESH_MS {
                let asker = format!("{}\n{}", device_id.unwrap_or(""), widget_key.unwrap_or(""));
                if !fresh && feed.served.get(&asker).copied() == Some(feed.frame_seq) {
                    return (204, None, "live".to_string());
                }
                if feed.served.len() > 64 {
                    feed.served.clear();
                }
                feed.served.insert(asker, feed.frame_seq);
                return (200, Some(jpeg.clone()), "live".to_string());
            }
        }
        (503, None, feed.state.clone())
    }

    pub fn settings_saved(&self) {
        let sources: HashMap<String, CameraSource> = self
            .config
            .get()
            .cameras
            .sources
            .into_iter()
            .map(|s| (s.id.clone(), s))
            .collect();
        let mut stop = Vec::new();
        {
            let mut g = self.feeds.lock().unwrap();
            let ids: Vec<String> = g.keys().cloned().collect();
            for id in ids {
                if let Some(now) = sources.get(&id) {
                    let f = g.get_mut(&id).unwrap();
                    if now.url == f.source.url
                        && now.transport == f.source.transport
                        && now.fps == f.source.fps
                    {
                        f.source = now.clone();
                        continue;
                    }
                }
                if let Some(removed) = g.remove(&id) {
                    if let Some(run) = removed.run {
                        stop.push(run);
                    }
                }
            }
        }
        for h in stop {
            h.stop_now();
        }
    }

    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                self.tick();
                tokio::select! {
                    _ = self.shutdown.notified() => break,
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
            }
        })
    }

    fn tick(self: &Arc<Self>) {
        let now = mono_ms();
        let ffmpeg_cfg = self.config.get().cameras.ffmpeg;
        let mut stop = Vec::new();
        {
            let mut g = self.feeds.lock().unwrap();
            let ids: Vec<String> = g.keys().cloned().collect();
            for id in ids {
                let wanted_until = g.get(&id).unwrap().wanted_until;
                if now >= wanted_until {
                    if let Some(removed) = g.remove(&id) {
                        if let Some(run) = removed.run {
                            stop.push(run);
                        }
                    }
                    continue;
                }
                let feed = g.get_mut(&id).unwrap();
                if let Some(ref run) = feed.run.clone() {
                    let ended = run.ended.load(Ordering::Acquire);
                    let ref_time = if feed.got_frame {
                        feed.frame_at
                    } else {
                        feed.started_at
                    };
                    let stalled = now - ref_time > STALL_MS;
                    if !ended && !stalled {
                        continue;
                    }
                    let err_txt = run.last_error();
                    feed.state = match err_txt {
                        Some(ref s) => classify(s).to_string(),
                        None if feed.got_frame => "no-picture".to_string(),
                        None => "unreachable".to_string(),
                    };
                    tracing::info!(
                        "camera {}: {} ({})",
                        feed.source.name,
                        if ended { "ffmpeg ended" } else { "no picture for a while" },
                        mask(err_txt.as_deref().unwrap_or(""), &feed.source.url)
                    );
                    stop.push(run.clone());
                    feed.run = None;
                    feed.generation += 1;
                    feed.frame = None;
                    feed.backoff = if feed.backoff == 0 {
                        2000
                    } else {
                        (feed.backoff * 2).min(MAX_BACKOFF_MS)
                    };
                    feed.retry_at = now + feed.backoff;
                } else if now >= feed.retry_at {
                    let mut f = g.remove(&id).unwrap();
                    self.start_locked(&mut f, &id, now, &ffmpeg_cfg);
                    g.insert(id, f);
                }
            }
        }
        for h in stop {
            h.stop_now();
        }
    }

    fn start_locked(self: &Arc<Self>, feed: &mut Feed, cam_id: &str, now: i64, configured: &str) {
        let Some(ffmpeg) = find_ffmpeg(configured) else {
            feed.state = "no-ffmpeg".to_string();
            feed.retry_at = now + 10_000;
            return;
        };
        if !valid_rtsp_url(&feed.source.url) {
            feed.state = "unreachable".to_string();
            feed.retry_at = now + 10_000;
            return;
        }
        feed.started_at = now;
        if !matches!(feed.state.as_str(), "no-picture" | "unreachable" | "login") {
            feed.state = "starting".to_string();
        }
        feed.generation += 1;
        let generation = feed.generation;
        feed.got_frame = false;

        let handle = Arc::new(FfmpegHandle {
            ended: Arc::new(AtomicBool::new(false)),
            errors: Arc::new(Mutex::new(VecDeque::new())),
            stop: Arc::new(Notify::new()),
        });
        feed.run = Some(handle.clone());

        let this = Arc::downgrade(self);
        let cid = cam_id.to_string();
        let src = feed.source.clone();
        tokio::spawn(async move {
            let transport = if src.transport == "udp"
                && !src.url.to_ascii_lowercase().starts_with("rtsps:")
            {
                "udp"
            } else {
                "tcp"
            };
            let fps = src.fps.clamp(1, MAX_FPS);
            let vf = format!("fps={},scale='min(1280,iw)':-2", fps);
            let mut cmd = tokio::process::Command::new(&ffmpeg);
            cmd.args([
                "-hide_banner",
                "-nostdin",
                "-loglevel",
                "error",
                "-rtsp_transport",
                transport,
                "-i",
                &src.url,
                "-an",
                "-sn",
                "-dn",
                "-vf",
                &vf,
                "-f",
                "image2pipe",
                "-c:v",
                "mjpeg",
                "-q:v",
                "6",
                "pipe:1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

            let Ok(mut child) = cmd.spawn() else {
                handle.ended.store(true, Ordering::Release);
                return;
            };
            let mut stdout = child.stdout.take();
            let stderr = child.stderr.take();
            let err_q = handle.errors.clone();

            let err_task = tokio::spawn(async move {
                let Some(se) = stderr else { return };
                let mut reader = BufReader::new(se).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    if line.is_empty() {
                        continue;
                    }
                    let capped: String = line.chars().take(8192).collect();
                    let mut q = err_q.lock().unwrap();
                    q.push_back(capped);
                    while q.len() > 3 {
                        q.pop_front();
                    }
                }
            });

            let h_read = handle.clone();
            let out_task = tokio::spawn(async move {
                let Some(ref mut so) = stdout else { return };
                let mut split = JpegSplitter::new(4 * 1024 * 1024);
                let mut buf = vec![0u8; 64 * 1024];
                while !h_read.ended.load(Ordering::Acquire) {
                    let Ok(n) = so.read(&mut buf).await else { break };
                    if n == 0 {
                        break;
                    }
                    let frames = split.push(&buf[..n]);
                    if !frames.is_empty() {
                        if let Some(parent) = this.upgrade() {
                            let mut g = parent.feeds.lock().unwrap();
                            if let Some(f) = g.get_mut(&cid) {
                                if f.generation == generation && f.run.is_some() {
                                    f.frame = frames.into_iter().last();
                                    f.frame_at = mono_ms();
                                    f.frame_seq += 1;
                                    f.got_frame = true;
                                    f.state = "live".to_string();
                                    f.backoff = 0;
                                }
                            }
                        }
                    }
                }
            });

            tokio::select! {
                _ = handle.stop.notified() => {
                    let _ = child.kill().await;
                }
                _ = child.wait() => {}
            }
            let _ = tokio::time::timeout(Duration::from_secs(1), err_task).await;
            let _ = tokio::time::timeout(Duration::from_secs(1), out_task).await;
            handle.ended.store(true, Ordering::Release);
        });
    }
}

pub fn valid_rtsp_url(url: &str) -> bool {
    Url::parse(url.trim())
        .ok()
        .is_some_and(|u| {
            (u.scheme() == "rtsp" || u.scheme() == "rtsps")
                && u.host_str().is_some_and(|h| !h.is_empty())
        })
}

fn find_ffmpeg(configured: &str) -> Option<String> {
    let p = configured.trim().trim_matches('"');
    if !p.is_empty() {
        return Path::new(p).is_file().then(|| p.to_string());
    }
    find_tool("ffmpeg").map(|p| p.to_string_lossy().into_owned())
}

pub fn classify(err: &str) -> &'static str {
    let e = err.to_ascii_lowercase();
    if e.contains("unauthorized") || e.contains("authorization failed") || e.contains("403 forbidden")
    {
        return "login";
    }
    if e.contains("connection refused")
        || e.contains("timed out")
        || e.contains("no route to host")
        || e.contains("unreachable")
        || e.contains("could not resolve")
        || e.contains("name or service not known")
        || e.contains("no such host")
        || e.contains("failed to resolve")
        || e.contains("connection reset")
        || e.contains("i/o error")
        || e.contains("error number -138")
    {
        return "unreachable";
    }
    "no-picture"
}

pub fn mask(text: &str, url: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut s = if !url.is_empty() {
        text.replace(url, "<camera>")
    } else {
        text.to_string()
    };
    s = USERINFO_RE.replace_all(&s, "://***@").into_owned();
    s = SECRET_PARAM_RE.replace_all(&s, "${1}***").into_owned();
    if let Ok(u) = Url::parse(url) {
        if let Some(h) = u.host_str().filter(|h| h.len() >= 3) {
            s = s.replace(h, "<host>");
        }
    }
    s.chars().take(300).collect()
}

fn mono_ms() -> i64 {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    START.elapsed().as_millis() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jpeg_splitter_and_credential_masking() {
        let mut sp = JpegSplitter::new(1024 * 1024);
        let mut raw = vec![0x00, 0x01, 0xff, 0xd8, 0x11, 0x22, 0xff, 0xd9];
        raw.extend_from_slice(&[0xff, 0xd8, 0x33, 0xff, 0xd9]);
        let frames = sp.push(&raw);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0], vec![0xff, 0xd8, 0x11, 0x22, 0xff, 0xd9]);

        let masked = mask(
            "failed rtsp://admin:s3cr3t@10.0.0.9:554/stream?token=abc",
            "rtsp://admin:s3cr3t@10.0.0.9:554/stream?token=abc",
        );
        assert!(!masked.contains("s3cr3t"));
    }
}
