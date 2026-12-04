//! Persistent whisper worker pool.
//!
//! One pool worker is a long-lived task with its own endpoint/model/engine
//! profile and its own queue of transcription jobs. A remote worker submits
//! to `.whisper-subs` and returns as soon as the follower task is started; a
//! native worker processes whisper.cpp jobs sequentially on a blocking
//! thread, so `WHISPER_JOBS` bounds local inference instead of racing every
//! screen through the CPU at once.
//!
//! Each pool worker still shares the transcript worker's cache, control-port
//! attach, and polling code: the pool changes where work runs, not how a
//! transcript is stored or attached.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, Mutex};
use tracing::{info, warn};

use crate::config::{TranscriptConfig, WhisperWorker};
use crate::core::orchestrator::Orchestrator;
use crate::services::transcript::{TranscriptWorker, WhisperJob};

/// How often a remote-worker cleanup task checks whether the follower for a
/// finished job has exited.
const FOLLOWER_CLEANUP_INTERVAL: Duration = Duration::from_secs(5);

enum ActiveKind {
    Queued,
    Remote { client: Arc<TranscriptWorker> },
    Native,
}

struct ActiveJob {
    id: u64,
    kind: ActiveKind,
}

/// The persistent worker pool. `None` from [`WhisperWorkerPool::spawn`] means
/// zero jobs were requested, and the caller keeps the one-job path.
pub struct WhisperWorkerPool {
    specs: Vec<WhisperWorker>,
    clients: Vec<Arc<TranscriptWorker>>,
    senders: Vec<mpsc::UnboundedSender<WhisperJob>>,
    active: Mutex<HashMap<(u32, String), ActiveJob>>,
    next_id: AtomicU64,
    next_worker: AtomicUsize,
}

impl WhisperWorkerPool {
    /// Build and start the pool. `None` when no worker count was configured.
    pub fn spawn(base: Arc<TranscriptWorker>) -> Option<Arc<Self>> {
        let specs = worker_specs_with_env(base.config());
        if specs.is_empty() {
            return None;
        }

        let mut clients = Vec::with_capacity(specs.len());
        let mut senders = Vec::with_capacity(specs.len());
        let mut receivers = Vec::with_capacity(specs.len());
        for spec in &specs {
            clients.push(TranscriptWorker::with_config(
                spec.config_for(base.config()),
                base.config_dir(),
            ));
            let (tx, rx) = mpsc::unbounded_channel::<WhisperJob>();
            senders.push(tx);
            receivers.push(rx);
        }

        let pool = Arc::new(Self {
            specs: specs.clone(),
            clients: clients.clone(),
            senders: senders.clone(),
            active: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            next_worker: AtomicUsize::new(0),
        });

        for (index, receiver) in receivers.into_iter().enumerate() {
            let worker_pool = Arc::clone(&pool);
            let client = clients[index].clone();
            tokio::spawn(run_worker(worker_pool, index, client, receiver));
        }

        info!(
            jobs = specs.len(),
            workers = ?specs.iter().map(|w| w.id.clone()).collect::<Vec<_>>(),
            "launched {} whisper job(s)",
            specs.len()
        );
        Some(pool)
    }

    /// The worker profiles this pool is running.
    pub fn specs(&self) -> &[WhisperWorker] {
        &self.specs
    }

    /// Number of persistent worker jobs.
    pub fn worker_count(&self) -> usize {
        self.specs.len()
    }

    /// Queue one job. Existing work for the same screen/url is never
    /// duplicated: a replay of the same stream is ignored until the stop event
    /// clears the active entry.
    pub async fn enqueue(&self, mut job: WhisperJob) -> bool {
        let key = (job.screen, job.url.clone());
        let worker = self.next_worker.fetch_add(1, Ordering::SeqCst) % self.specs.len();
        job.id = self.next_id.fetch_add(1, Ordering::SeqCst);

        let mut active = self.active.lock().await;
        if active.contains_key(&key) {
            return false;
        }
        active.insert(
            key.clone(),
            ActiveJob {
                id: job.id,
                kind: ActiveKind::Queued,
            },
        );
        if self.senders[worker].send(job).is_err() {
            active.remove(&key);
            return false;
        }
        true
    }

    /// Cancel work for a screen/url and tell its worker to cancel a remote
    /// task. Native inference cannot be aborted mid-model safely; removing
    /// the active entry stops duplicate work from being queued.
    pub async fn cancel(&self, screen: u32, url: &str) {
        let key = (screen, url.to_string());
        let active = self.active.lock().await.remove(&key);
        let Some(active) = active else {
            return;
        };
        match active.kind {
            ActiveKind::Remote { client } => client.cancel(screen, url).await,
            ActiveKind::Native => {
                warn!(
                    screen,
                    url,
                    "native whisper job cannot be aborted mid-inference; its transcript may still land"
                );
                // The run continues, so the record stays open: closing it as
                // cancelled would contradict the transcript that lands later.
                self.clients[0].record_finish_url(screen, url, None, None);
            }
            ActiveKind::Queued => {}
        }
    }

    /// Jobs for streams already present in every screen queue. Duplicates
    /// across screens are collapsed by URL, and already-cached streams are
    /// skipped because there is nothing to transcribe.
    pub async fn previous_stream_jobs(
        &self,
        orchestrator: &Orchestrator,
        config: &TranscriptConfig,
    ) -> Vec<WhisperJob> {
        let limit = config.transcribe_previous_limit as usize;
        let cache_client = self.clients[0].clone();
        let queues = orchestrator.get_queue();
        let queues = queues.lock().await;
        let mut sources = Vec::new();
        for (screen, queue) in queues.get_all_queues() {
            for source in queue.sources() {
                sources.push((*screen, source.url.clone()));
            }
        }
        Self::previous_jobs_from_sources(sources, limit, |url| {
            cache_client.cached_srt(url).is_some()
        })
    }

    /// Build previous-stream jobs from `(screen, url)` sources: skip sources
    /// with no audio, collapse duplicate URLs across screens, and skip URLs that
    /// already have a cached transcript.
    fn previous_jobs_from_sources<I, F>(sources: I, limit: usize, cached: F) -> Vec<WhisperJob>
    where
        I: IntoIterator<Item = (u32, String)>,
        F: Fn(&str) -> bool,
    {
        let mut seen = HashSet::new();
        let mut jobs = Vec::new();
        for (screen, url) in sources {
            if limit > 0 && jobs.len() >= limit {
                break;
            }
            if !TranscriptWorker::transcribable_url(&url)
                || cached(&url)
                || !seen.insert(url.clone())
            {
                continue;
            }
            jobs.push(WhisperJob {
                id: 0,
                screen,
                url,
                position_ms: None,
            });
        }
        jobs
    }

    async fn is_active_id(&self, key: &(u32, String), id: u64) -> bool {
        self.active
            .lock()
            .await
            .get(key)
            .is_some_and(|active| active.id == id)
    }

    async fn mark_kind(&self, key: &(u32, String), id: u64, kind: ActiveKind) {
        let mut active = self.active.lock().await;
        if active.get(key).is_some_and(|active| active.id == id) {
            active.get_mut(key).expect("checked above").kind = kind;
        }
    }

    async fn remove_if_id(&self, key: &(u32, String), id: u64) {
        let mut active = self.active.lock().await;
        if active.get(key).is_some_and(|active| active.id == id) {
            active.remove(key);
        }
    }
}

/// One persistent worker task. It owns one receiver, so one native worker can
/// run one model pass at a time while remote workers keep their queue busy.
async fn run_worker(
    pool: Arc<WhisperWorkerPool>,
    index: usize,
    client: Arc<TranscriptWorker>,
    mut jobs: mpsc::UnboundedReceiver<WhisperJob>,
) {
    while let Some(job) = jobs.recv().await {
        let key = (job.screen, job.url.clone());
        if !pool.is_active_id(&key, job.id).await {
            continue;
        }
        let spec = pool.specs[index].clone();

        if spec.is_native() {
            if let Some(path) = client.cached_srt(&job.url) {
                // A cache hit is a real outcome for the history log: the
                // transcript existed, nothing was transcribed.
                client.record_cached_attach(job.screen, &job.url, &path);
                client.attach_cached(job.screen, &path).await;
                pool.remove_if_id(&key, job.id).await;
                continue;
            }
            pool.mark_kind(&key, job.id, ActiveKind::Native).await;
            Arc::clone(&client).run_native_job(job.clone()).await;
            pool.remove_if_id(&key, job.id).await;
            continue;
        }

        if client.handle(job.screen, &job.url, job.position_ms).await {
            pool.mark_kind(
                &key,
                job.id,
                ActiveKind::Remote {
                    client: Arc::clone(&client),
                },
            )
            .await;

            let cleanup_pool = Arc::clone(&pool);
            let cleanup_client = Arc::clone(&client);
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(FOLLOWER_CLEANUP_INTERVAL).await;
                    if !cleanup_client.has_follower(job.screen, &job.url).await {
                        break;
                    }
                }
                cleanup_pool.remove_if_id(&key, job.id).await;
            });
        } else {
            pool.remove_if_id(&key, job.id).await;
        }
    }
}

/// The configured worker specs for this process. Environment overrides mirror
/// the shell pattern: `WHISPER_JOBS`, `WHISPER_WORKER_1/2`, and
/// `WHISPER_MODEL_1/2`. Config `whisper_workers` entries come first, so an
/// explicit profile list can be extended by environment workers.
pub fn worker_specs(config: &TranscriptConfig) -> Vec<WhisperWorker> {
    if config.whisper_jobs == 0 {
        return Vec::new();
    }
    rotate_workers(config, config.whisper_workers.clone(), config.whisper_jobs)
}

/// The configured specs plus the environment overrides used by deployment
/// scripts: `WHISPER_JOBS`, `WHISPER_WORKER_1/2`, and `WHISPER_MODEL_1/2`.
pub fn worker_specs_with_env(config: &TranscriptConfig) -> Vec<WhisperWorker> {
    let requested = env_u32("WHISPER_JOBS").unwrap_or(config.whisper_jobs);
    if requested == 0 {
        return Vec::new();
    }
    let mut base = config.whisper_workers.clone();
    for index in 1..=2 {
        base.extend(env_worker(index));
    }
    rotate_workers(config, base, requested)
}

/// Cycle the base profiles across the requested job count, exactly like the
/// shell loop alternates `W1/MODEL1` and `W2/MODEL2`.
fn rotate_workers(
    config: &TranscriptConfig,
    mut base: Vec<WhisperWorker>,
    requested: u32,
) -> Vec<WhisperWorker> {
    if base.is_empty() {
        base = default_workers(config);
    }

    let mut specs = Vec::with_capacity(requested as usize);
    for index in 0..requested as usize {
        let template = base[index % base.len()].clone();
        specs.push(WhisperWorker {
            id: format!("whisper-worker-{}-{}", template_id(&template), index),
            ..template
        });
    }
    specs
}

/// Default pair of workers matching the `run_whisper W1/MODEL1` /
/// `run_whisper W2/MODEL2` pattern. Without environment overrides both
/// workers use the configured profile.
fn default_workers(config: &TranscriptConfig) -> Vec<WhisperWorker> {
    let native = config.native();
    let backend = if native { "native" } else { "remote" }.to_string();
    let primary_url = env_string("WHISPER_WORKER_1")
        .or_else(|| env_string("WHISPER_WORKER_2"))
        .unwrap_or_else(|| config.api_url.clone());
    let secondary_url = env_string("WHISPER_WORKER_2").unwrap_or_else(|| primary_url.clone());
    let primary_model = env_string("WHISPER_MODEL_1")
        .or_else(|| env_string("WHISPER_MODEL_2"))
        .unwrap_or_else(|| {
            if native {
                config.whisper_model.clone()
            } else {
                config.model.clone()
            }
        });
    let secondary_model = env_string("WHISPER_MODEL_2").unwrap_or_else(|| primary_model.clone());

    vec![
        WhisperWorker {
            id: "primary".to_string(),
            backend: backend.clone(),
            url: primary_url,
            model: primary_model,
            engine: Some(config.engine.clone()),
            capture: config.capture.clone(),
            whisper_model: config.whisper_model.clone(),
            model_dir: config.model_dir.clone(),
        },
        WhisperWorker {
            id: "secondary".to_string(),
            backend,
            url: secondary_url,
            model: secondary_model,
            engine: Some(config.engine.clone()),
            capture: config.capture.clone(),
            whisper_model: config.whisper_model.clone(),
            model_dir: config.model_dir.clone(),
        },
    ]
}

/// `whisper-worker-0` fallback when a configured worker has no id.
fn template_id(worker: &WhisperWorker) -> String {
    let id = worker.id.trim();
    if id.is_empty() {
        "unnamed".to_string()
    } else {
        id.to_string()
    }
}

fn env_worker(index: usize) -> Option<WhisperWorker> {
    let url = env_string(&format!("WHISPER_WORKER_{index}"));
    let model = env_string(&format!("WHISPER_MODEL_{index}"));
    let backend = env_string(&format!("WHISPER_BACKEND_{index}"));
    let engine = env_string(&format!("WHISPER_ENGINE_{index}"));
    let capture = env_string(&format!("WHISPER_CAPTURE_{index}"));
    if url.is_none()
        && model.is_none()
        && backend.is_none()
        && engine.is_none()
        && capture.is_none()
    {
        return None;
    }

    Some(WhisperWorker {
        id: format!("env-{index}"),
        backend: backend.unwrap_or_else(|| "remote".to_string()),
        url: url.unwrap_or_default(),
        model: model.unwrap_or_default(),
        engine,
        capture: capture.unwrap_or_default(),
        whisper_model: env_string(&format!("WHISPER_NATIVE_MODEL_{index}")).unwrap_or_default(),
        model_dir: env_string(&format!("WHISPER_NATIVE_MODEL_DIR_{index}")).unwrap_or_default(),
    })
}

fn env_string(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn env_u32(name: &str) -> Option<u32> {
    env_string(name).and_then(|value| value.parse::<u32>().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(jobs: u32) -> TranscriptConfig {
        let mut config = TranscriptConfig::default();
        config.whisper_jobs = jobs;
        config
    }

    #[test]
    fn explicit_workers_alternate_like_the_shell_pattern() {
        let mut config = config(4);
        config.whisper_workers = vec![
            WhisperWorker {
                id: "w1".into(),
                backend: "remote".into(),
                url: "http://w1".into(),
                model: "small".into(),
                ..Default::default()
            },
            WhisperWorker {
                id: "w2".into(),
                backend: "remote".into(),
                url: "http://w2".into(),
                model: "base".into(),
                ..Default::default()
            },
        ];

        let specs = worker_specs(&config);
        assert_eq!(specs.len(), 4);
        assert_eq!(specs[0].url, "http://w1");
        assert_eq!(specs[1].url, "http://w2");
        assert_eq!(specs[2].url, "http://w1");
        assert_eq!(specs[3].url, "http://w2");
        assert_eq!(specs[0].model, "small");
        assert_eq!(specs[1].model, "base");
    }

    #[test]
    fn zero_jobs_keeps_the_one_job_path() {
        assert!(worker_specs(&config(0)).is_empty());
    }

    #[test]
    fn native_worker_overrides_the_local_model_profile() {
        let mut config = config(1);
        config.backend = "native".into();
        let worker = WhisperWorker {
            id: "native".into(),
            backend: "native".into(),
            model: "ggml-large.bin".into(),
            capture: "download".into(),
            ..Default::default()
        };

        let profile = worker.config_for(&config);
        assert!(profile.native());
        assert_eq!(profile.whisper_model, "ggml-large.bin");
        assert_eq!(profile.capture, "download");
    }

    #[test]
    fn remote_worker_overrides_the_endpoint_and_model() {
        let config = config(1);
        let worker = WhisperWorker {
            id: "remote".into(),
            backend: "remote".into(),
            url: "http://whisper-two".into(),
            model: "base".into(),
            engine: Some(String::new()),
            ..Default::default()
        };

        let profile = worker.config_for(&config);
        assert!(!profile.native());
        assert_eq!(profile.api_url, "http://whisper-two");
        assert_eq!(profile.model, "base");
        assert_eq!(profile.engine, "");
    }

    #[test]
    fn previous_streams_dedupe_urls_across_screens_and_skip_unusable_sources() {
        let jobs = WhisperWorkerPool::previous_jobs_from_sources(
            vec![
                (1, "https://one".to_string()),
                (2, "https://one".to_string()),
                (2, "rtmp://no-audio".to_string()),
                (3, "https://two".to_string()),
            ],
            0,
            |_| false,
        );

        let urls: Vec<(u32, String)> = jobs.into_iter().map(|job| (job.screen, job.url)).collect();
        assert_eq!(
            urls,
            vec![
                (1, "https://one".to_string()),
                (3, "https://two".to_string())
            ]
        );
    }

    #[test]
    fn previous_streams_skip_cached_and_honor_the_limit() {
        let sources = vec![
            (1, "https://cached".to_string()),
            (1, "https://fresh".to_string()),
            (2, "https://fresh".to_string()),
            (2, "https://later".to_string()),
        ];

        let all = WhisperWorkerPool::previous_jobs_from_sources(sources.clone(), 0, |url| {
            url == "https://cached"
        });
        let all_urls: Vec<String> = all.into_iter().map(|job| job.url).collect();
        assert_eq!(all_urls, vec!["https://fresh", "https://later"]);

        let limited = WhisperWorkerPool::previous_jobs_from_sources(sources, 1, |url| {
            url == "https://cached"
        });
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].url, "https://fresh");
    }
}
