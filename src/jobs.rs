//! Background job runner: one job at a time, cooperative stop, log ring buffer.
use anyhow::{Result, anyhow};
use parking_lot::Mutex;
use serde::Serialize;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Called only after a finished MBTiles file has been checked in `publish`.
pub type PublishHook = Arc<dyn Fn(&Path) -> Result<()> + Send + Sync>;

#[derive(Debug, thiserror::Error)]
#[error("工作已停止")]
pub struct Stopped;

#[derive(Default)]
struct Shared {
    log: Mutex<VecDeque<String>>,
    seq: AtomicU64,
    done: AtomicU64,
    total: AtomicU64,
    cleaned_sources: Mutex<Vec<String>>,
}

/// Handle given to running work: logging, progress and stop checks.
#[derive(Clone)]
pub struct Ctx {
    stop: Arc<AtomicBool>,
    shared: Arc<Shared>,
    echo: bool,
    on_ready: Option<PublishHook>,
}

impl Ctx {
    pub fn detached() -> Ctx {
        Ctx {
            stop: Arc::new(AtomicBool::new(false)),
            shared: Arc::default(),
            echo: true,
            on_ready: None,
        }
    }
    pub fn with_publish_hook(mut self, hook: PublishHook) -> Self {
        self.on_ready = Some(hook);
        self
    }
    /// Register a verified `publish` MBTiles file with the running tile service.
    pub fn release_to_service(&self, path: &Path) -> Result<()> {
        if let Some(hook) = &self.on_ready {
            hook(path)?;
        }
        Ok(())
    }
    pub fn check(&self) -> Result<()> {
        if self.stop.load(Ordering::Relaxed) {
            Err(anyhow!(Stopped))
        } else {
            Ok(())
        }
    }
    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
    pub fn log(&self, msg: &str) {
        let line = format!("{} {msg}", chrono::Local::now().format("%H:%M:%S"));
        if self.echo {
            eprintln!("{line}");
        }
        let mut l = self.shared.log.lock();
        l.push_back(line);
        while l.len() > 600 {
            l.pop_front();
        }
        self.shared.seq.fetch_add(1, Ordering::Relaxed);
    }
    pub fn progress(&self, done: u64, total: u64) {
        self.shared.done.store(done, Ordering::Relaxed);
        self.shared.total.store(total, Ordering::Relaxed);
    }
    pub fn cleaned_source(&self, path: &Path) {
        self.shared
            .cleaned_sources
            .lock()
            .push(path.display().to_string());
    }
}

#[derive(Serialize, Clone, Default)]
pub struct JobStatus {
    pub running: bool,
    pub kind: String,
    pub state: String,
    pub result: Option<String>,
    pub error: Option<String>,
    pub log: Vec<String>,
    pub seq: u64,
    pub done: u64,
    pub total: u64,
    pub cleaned_sources: Vec<String>,
    #[serde(rename = "startedAt")]
    pub started_at: Option<String>,
}

#[derive(Default)]
struct Inner {
    ctx: Option<Ctx>,
    status: JobStatus,
}

#[derive(Clone, Default)]
pub struct Jobs {
    inner: Arc<Mutex<Inner>>,
}

impl Jobs {
    pub fn start<F>(&self, kind: &str, f: F) -> Result<()>
    where
        F: FnOnce(&Ctx) -> Result<String> + Send + 'static,
    {
        let mut g = self.inner.lock();
        if g.status.running {
            return Err(anyhow!("已有工作進行中，請先停止或等待完成。"));
        }
        let ctx = Ctx {
            stop: Arc::new(AtomicBool::new(false)),
            shared: Arc::default(),
            echo: true,
            on_ready: None,
        };
        g.ctx = Some(ctx.clone());
        g.status = JobStatus {
            running: true,
            kind: kind.into(),
            state: "running".into(),
            started_at: Some(chrono::Local::now().to_rfc3339()),
            ..Default::default()
        };
        drop(g);
        let me = self.clone();
        let kind = kind.to_string();
        std::thread::Builder::new()
            .name(format!("job-{kind}"))
            .spawn(move || {
                ctx.log(&format!("開始：{kind}"));
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&ctx)));
                let mut g = me.inner.lock();
                g.status.running = false;
                match r {
                    Ok(Ok(msg)) => {
                        ctx.log(&format!("完成：{msg}"));
                        g.status.state = "done".into();
                        g.status.result = Some(msg);
                    }
                    Ok(Err(e)) if e.is::<Stopped>() || ctx.stopped() => {
                        ctx.log("已停止。已完成的圖磚會保留，下次可續做。");
                        g.status.state = "stopped".into();
                    }
                    Ok(Err(e)) => {
                        let msg = format!("{e:#}");
                        ctx.log(&format!("錯誤：{msg}"));
                        g.status.state = "error".into();
                        g.status.error = Some(msg);
                    }
                    Err(p) => {
                        let msg = p
                            .downcast_ref::<String>()
                            .cloned()
                            .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                            .unwrap_or_else(|| "panic".into());
                        ctx.log(&format!("內部錯誤：{msg}"));
                        g.status.state = "error".into();
                        g.status.error = Some(msg);
                    }
                }
            })?;
        Ok(())
    }

    pub fn stop(&self) -> bool {
        let g = self.inner.lock();
        match (&g.ctx, g.status.running) {
            (Some(c), true) => {
                c.stop.store(true, Ordering::Relaxed);
                c.log("收到停止要求…");
                true
            }
            _ => false,
        }
    }

    pub fn status(&self) -> JobStatus {
        let g = self.inner.lock();
        let mut s = g.status.clone();
        if let Some(c) = &g.ctx {
            s.log = c.shared.log.lock().iter().cloned().collect();
            s.seq = c.shared.seq.load(Ordering::Relaxed);
            s.done = c.shared.done.load(Ordering::Relaxed);
            s.total = c.shared.total.load(Ordering::Relaxed);
            s.cleaned_sources = c.shared.cleaned_sources.lock().clone();
        }
        s
    }
}
