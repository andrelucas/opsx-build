//! Decisions about continuing work, never decisions about product acceptance.
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::{
    backend::StageResult, git::metadata_dir, review::Progress, ui::Ui, usage::UsageRecord,
};

#[cfg(test)]
mod tests;
mod timeout_classifier;

use timeout_classifier::{Classifier, Evidence};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Policy {
    pub max_no_progress_reviews: u32,
    pub max_recurring_finding_reviews: u32,
    pub max_requests_per_stage: u32,
    // Saved policies predating split limits used one ceiling for all stages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_apply_repair_requests: Option<u32>,
    pub max_replans_without_verified_progress: u32,
    pub max_request_seconds: u64,
    pub request_progress_grace_seconds: Option<u64>,
    pub max_active_seconds: Option<u64>,
    pub acknowledge_unresolved_requests: Vec<String>,
}

impl Default for Policy {
    fn default() -> Self {
        Self::for_worker(false)
    }
}

impl Policy {
    fn for_worker(frontier_worker: bool) -> Self {
        Self {
            max_no_progress_reviews: 2,
            max_recurring_finding_reviews: 2,
            max_requests_per_stage: 12,
            max_apply_repair_requests: Some(48),
            max_replans_without_verified_progress: 2,
            max_request_seconds: 3600,
            request_progress_grace_seconds: Some(if frontier_worker { 30 * 60 } else { 15 * 60 }),
            max_active_seconds: None,
            acknowledge_unresolved_requests: Vec::new(),
        }
    }

    pub(crate) fn load(path: Option<&Path>, frontier_worker: bool) -> Result<Self> {
        let defaults = Self::for_worker(frontier_worker);
        let Some(path) = path else {
            return Ok(defaults);
        };
        let bytes = fs::read(path)?;
        let mut policy: Self = serde_json::from_slice(&bytes)
            .with_context(|| format!("invalid operating policy {}", path.display()))?;
        let supplied: serde_json::Value = serde_json::from_slice(&bytes)?;
        // An explicit global limit, including 12, applies to every stage.
        if supplied.get("max_requests_per_stage").is_none()
            && supplied.get("max_apply_repair_requests").is_none()
        {
            policy.max_apply_repair_requests = defaults.max_apply_repair_requests;
        }
        // An explicit 900 or null must win even when selecting frontier defaults.
        if frontier_worker && supplied.get("request_progress_grace_seconds").is_none() {
            policy.request_progress_grace_seconds = defaults.request_progress_grace_seconds;
        }
        if policy.max_no_progress_reviews == 0
            || policy.max_recurring_finding_reviews == 0
            || policy.max_requests_per_stage == 0
            || policy.max_apply_repair_requests == Some(0)
            || policy.max_replans_without_verified_progress == 0
            || policy.max_request_seconds == 0
            || policy.request_progress_grace_seconds == Some(0)
            || policy.max_active_seconds == Some(0)
        {
            bail!("operating-policy limits must be positive");
        }
        Ok(policy)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Run {
    directory: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Request {
    started_at_unix_ms: u64,
    activity: String,
    context: crate::usage::UsageContext,
    backend: String,
    session: String,
    dispatches: u32,
    outcome: Option<String>,
    elapsed_ms: u64,
    reported_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    progress_extensions: Vec<ProgressExtension>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    watchdog: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProgressExtension {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    receipt: Option<PathBuf>,
    outcome: String,
    extra_seconds: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    evidence: Option<serde_json::Value>,
}

struct ActiveRequest {
    id: String,
    started: Instant,
    dispatched_at: u64,
    check_directory: Option<PathBuf>,
    repo: PathBuf,
    context: crate::usage::UsageContext,
    progress: Option<RequestProgress>,
    observed_checks: BTreeSet<PathBuf>,
    history: Option<crate::request_progress::History>,
    classifier_evidence: Option<Evidence>,
    classifier_deadline: Option<Duration>,
}

struct RequestProgress {
    receipt: Option<PathBuf>,
    outcome: String,
    valid_until: Duration,
    recheck_at: Duration,
}

#[derive(Debug, Serialize, Deserialize)]
struct Ledger {
    format_version: u32,
    policy: Policy,
    revisions: Vec<Policy>,
    active_ms: u64,
    active_time_has_gap: bool,
    requests: BTreeMap<String, Request>,
    stage_key: String,
    // The checkpoint can advance before the next request resets the counter.
    #[serde(default)]
    request_stage: Option<String>,
    stage_requests: u32,
    change: Option<String>,
    next_stage: String,
    last_verified: Option<String>,
    reviews: Vec<Progress>,
    #[serde(default)]
    incomplete_review: Option<Progress>,
    #[serde(default)]
    repeated_partial_reviews: u32,
    #[serde(default)]
    unfinished_stage: Option<String>,
    #[serde(default)]
    summary_timing: crate::run_summary::Timing,
    no_progress: u32,
    unassessable: u32,
    recurrences: BTreeMap<String, u32>,
    replans_without_progress: u32,
    unresolved: Vec<String>,
    cancellation_notes: Vec<String>,
}

impl Ledger {
    fn stage_request_limit(&self) -> u32 {
        if matches!(self.request_stage.as_deref(), Some("Apply" | "Repair"))
            && let Some(limit) = self.policy.max_apply_repair_requests
        {
            return limit;
        }
        self.policy.max_requests_per_stage
    }

    fn register_request(&mut self, usage: &UsageRecord) {
        self.stage_requests += 1;
        let request = self
            .requests
            .entry(usage.id.clone())
            .or_insert_with(|| Request {
                started_at_unix_ms: usage.started_at_unix_ms,
                activity: usage.activity.clone(),
                context: usage.context.clone(),
                backend: usage.backend.clone(),
                session: usage.session_id.clone(),
                dispatches: 0,
                outcome: None,
                elapsed_ms: 0,
                reported_cost_usd: None,
                progress_extensions: Vec::new(),
                watchdog: None,
            });
        request.dispatches += 1;
        request.outcome = None;
    }
}

/// Owned for the runner process lifetime; serialized independently of stage state.
pub struct Guard {
    classifier: Classifier,
    corpus: crate::corpus::Capture,
    directory: PathBuf,
    ledger: Mutex<Ledger>,
    active_since: Instant,
    saved_active_ms: u64,
    active_request: Mutex<Option<ActiveRequest>>,
    check_directory: Mutex<Option<PathBuf>>,
    preflight_deadline: Mutex<Option<Instant>>,
    failure: Mutex<Option<String>>,
    owner_lock: File,
}

#[derive(Debug)]
pub struct PolicyStop(String);
impl std::fmt::Display for PolicyStop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for PolicyStop {}

pub(crate) fn is_stop(error: &anyhow::Error) -> bool {
    error.downcast_ref::<PolicyStop>().is_some()
}

impl Run {
    pub(crate) fn new<U: Ui>(repo: &Path, policy: Policy, ui: &U) -> Result<Self> {
        let directory = metadata_dir(repo, ui)?
            .join("policy")
            .join(uuid::Uuid::new_v4().to_string());
        fs::create_dir_all(&directory)?;
        write(
            &directory.join("ledger.json"),
            &Ledger {
                format_version: 1,
                policy,
                revisions: Vec::new(),
                active_ms: 0,
                active_time_has_gap: false,
                requests: BTreeMap::new(),
                stage_key: String::new(),
                request_stage: None,
                stage_requests: 0,
                change: None,
                next_stage: String::new(),
                last_verified: None,
                reviews: Vec::new(),
                incomplete_review: None,
                repeated_partial_reviews: 0,
                unfinished_stage: None,
                summary_timing: crate::run_summary::Timing::start(),
                no_progress: 0,
                unassessable: 0,
                recurrences: BTreeMap::new(),
                replans_without_progress: 0,
                unresolved: Vec::new(),
                cancellation_notes: Vec::new(),
            },
        )?;
        Ok(Self { directory })
    }

    pub(crate) fn open(&self, update: Option<Policy>) -> Result<Guard> {
        let lock = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.directory.join("owner.lock"))?;
        lock.try_lock()
            .context("another process owns this operating-policy run")?;
        let mut ledger: Ledger =
            serde_json::from_slice(&fs::read(self.directory.join("ledger.json"))?)
                .context("operating-policy ledger unavailable; cannot safely reset its history")?;
        let acknowledgements = update
            .as_ref()
            .map(|policy| policy.acknowledge_unresolved_requests.clone())
            .unwrap_or_default();
        if let Some(policy) = update
            && policy != ledger.policy
        {
            ledger.revisions.push(ledger.policy.clone());
            ledger.policy = policy;
        }
        for (id, request) in &ledger.requests {
            if request.outcome.is_none() && !ledger.unresolved.contains(id) {
                ledger.unresolved.push(id.clone());
                ledger.active_time_has_gap = true;
            }
        }
        let interrupted_changes = ledger
            .requests
            .values()
            .filter(|request| request.outcome.is_none())
            .map(|request| request.context.change.clone())
            .collect::<Vec<_>>();
        for change in interrupted_changes {
            ledger.summary_timing.interrupted(change.as_deref());
        }
        for id in acknowledgements {
            if ledger.unresolved.contains(&id)
                && let Some(request) = ledger.requests.get_mut(&id)
            {
                request.outcome =
                    Some("reconciled_on_explicit_resume; cost remains unknown".into());
                ledger.unresolved.retain(|pending| *pending != id);
            }
        }
        let guard = Guard {
            classifier: Classifier::default(),
            corpus: crate::corpus::Capture::open(&self.directory),
            directory: self.directory.clone(),
            saved_active_ms: ledger.active_ms,
            ledger: Mutex::new(ledger),
            active_since: Instant::now(),
            active_request: Mutex::new(None),
            check_directory: Mutex::new(None),
            preflight_deadline: Mutex::new(None),
            failure: Mutex::new(None),
            owner_lock: lock,
        };
        guard.save()?;
        Ok(guard)
    }
}

impl Guard {
    /// Explicit maintainer correction grants another local attempt, preserving
    /// all requests, reviews, usage and unresolved backend operations.
    pub(crate) fn accept_changes(&self) -> Result<()> {
        {
            let mut ledger = self.ledger.lock().unwrap();
            if !ledger.unresolved.is_empty() {
                bail!(
                    "a backend request is still unresolved; establish that it has stopped before accepting changed inputs"
                );
            }
            ledger.stage_key.clear();
            ledger.request_stage = None;
            ledger.stage_requests = 0;
            ledger.no_progress = 0;
            ledger.unassessable = 0;
            ledger.recurrences.clear();
            ledger.replans_without_progress = 0;
            ledger.incomplete_review = None;
            ledger.repeated_partial_reviews = 0;
            ledger.unfinished_stage = None;
        }
        self.save()
    }

    fn elapsed_ms(&self) -> u64 {
        self.saved_active_ms.saturating_add(
            self.active_since
                .elapsed()
                .as_millis()
                .min(u128::from(u64::MAX)) as u64,
        )
    }

    fn save(&self) -> Result<()> {
        let mut ledger = self.ledger.lock().unwrap();
        ledger.active_ms = self.elapsed_ms();
        write(&self.directory.join("ledger.json"), &*ledger)
    }

    pub(crate) fn boundary(&self, change: Option<&str>, next_stage: &str) -> Result<()> {
        {
            let mut ledger = self.ledger.lock().unwrap();
            let known_start = !ledger
                .requests
                .values()
                .any(|request| request.context.change.as_deref() == change);
            ledger
                .summary_timing
                .boundary(change, next_stage, self.elapsed_ms(), known_start);
            if ledger.change.as_deref() != change
                || !ledger
                    .next_stage
                    .replace('-', " ")
                    .eq_ignore_ascii_case(next_stage)
            {
                ledger.unfinished_stage = None;
                ledger.incomplete_review = None;
                ledger.repeated_partial_reviews = 0;
            }
            ledger.change = change.map(str::to_owned);
            ledger.next_stage = next_stage.to_owned();
        }
        self.save()?;
        self.corpus.observe(|capture| {
            capture.event("stage_boundary", serde_json::json!({"change":change,"next_stage":next_stage,"active_elapsed_known_ms":self.elapsed_ms()}))?;
            capture.decision("stage_boundary", "observe", serde_json::json!({}))
        });
        self.check(false)
    }

    pub(crate) fn observe_check_directory(&self, directory: PathBuf) {
        self.corpus.observe(|capture| capture.scope(&directory));
        *self.check_directory.lock().unwrap() = Some(directory);
    }

    pub(crate) fn observe_agent(&self, usage: &UsageRecord, kind: &str, data: serde_json::Value) {
        let grace = self
            .ledger
            .lock()
            .unwrap()
            .policy
            .request_progress_grace_seconds;
        {
            let mut active = self.active_request.lock().unwrap();
            if let Some(request) = active.as_mut()
                && request.id == usage.id
            {
                if let Some(evidence) = &mut request.classifier_evidence {
                    evidence.observe(request.started.elapsed(), kind, &data);
                }
                if let (Some(grace), Some(history)) = (grace, request.history.as_mut()) {
                    let changed = history.observe(
                        request.started.elapsed(),
                        Duration::from_secs(grace),
                        kind,
                        &data,
                    );
                    if changed && let Some(progress) = request.progress.as_mut() {
                        progress.recheck_at = progress.recheck_at.min(request.started.elapsed());
                    }
                }
            }
        }
        self.corpus
            .observe(|capture| capture.observation(usage, kind, data));
    }

    pub(crate) fn corpus_prompt(&self, usage: &UsageRecord, prompt: &str) {
        self.corpus.observe(|capture| capture.prompt(usage, prompt));
    }

    fn corpus_review(&self, progress: &Progress) {
        self.corpus.observe(|capture| {
            capture.artifact("review_record", &progress.evidence_path)?;
            capture.event("review_progress", serde_json::to_value(progress)?)?;
            capture.decision("review_recorded", "observe", serde_json::json!({}))
        });
    }

    pub(crate) fn corpus_artifact(&self, kind: &str, path: &Path) {
        self.corpus.observe(|capture| capture.artifact(kind, path));
    }

    pub(crate) fn corpus_outcome(&self, outcome: serde_json::Value) {
        self.corpus
            .observe(|capture| capture.event("run_outcome", outcome));
    }

    pub(crate) fn before_request(&self, usage: &UsageRecord) -> Result<()> {
        self.admit_request(usage, true)
    }

    pub(crate) fn before_control_request(&self, usage: &UsageRecord) -> Result<()> {
        self.admit_request(usage, false)
    }

    fn admit_request(&self, usage: &UsageRecord, stage_dispatch: bool) -> Result<()> {
        self.check(true)?;
        let key = format!(
            "{:?}:{:?}:{:?}",
            usage.context.iteration, usage.context.change, usage.context.stage
        );
        {
            let mut ledger = self.ledger.lock().unwrap();
            if ledger.stage_key != key {
                ledger.stage_key = key;
                ledger.stage_requests = 0;
            }
            ledger.request_stage.clone_from(&usage.context.stage);
            if ledger.stage_requests >= ledger.stage_request_limit() {
                drop(ledger);
                return self.stop("request_limit", "the stage exhausted its request allowance without reaching its next durable stage result");
            }
            ledger.summary_timing.finished_at_unix_ms = None;
            ledger.summary_timing.finished_active_ms = None;
            ledger.register_request(usage);
        }
        let check_directory = self.check_directory.lock().unwrap().clone();
        let track_progress = stage_dispatch
            && matches!(usage.context.stage.as_deref(), Some("Apply" | "Repair"))
            && self
                .ledger
                .lock()
                .unwrap()
                .policy
                .request_progress_grace_seconds
                .is_some();
        *self.active_request.lock().unwrap() = Some(ActiveRequest {
            id: usage.id.clone(),
            started: Instant::now(),
            dispatched_at: crate::run_summary::now_ms(),
            history: track_progress.then(|| {
                crate::request_progress::History::new(&usage.repo, check_directory.as_deref())
            }),
            check_directory,
            repo: usage.repo.clone(),
            context: usage.context.clone(),
            progress: None,
            observed_checks: BTreeSet::new(),
            classifier_evidence: (stage_dispatch
                && self.classifier.enabled()
                && self.preflight_deadline.lock().unwrap().is_none())
            .then(Evidence::default),
            classifier_deadline: None,
        });
        self.save()?;
        self.corpus.observe(|capture| capture.start(usage));
        Ok(())
    }

    pub(crate) fn record_usage(&self, usage: &UsageRecord) {
        let mut active = self.active_request.lock().unwrap();
        if active
            .as_ref()
            .is_some_and(|request| request.id == usage.id)
        {
            self.corpus.observe(|capture| {
                capture.finish(usage, self.check_directory.lock().unwrap().as_deref())
            });
            *active = None;
        }
        drop(active);
        {
            let mut ledger = self.ledger.lock().unwrap();
            if let Some(request) = ledger.requests.get_mut(&usage.id) {
                request.session = usage.session_id.clone();
                request.outcome = Some(usage.outcome.clone());
                request.elapsed_ms = usage.elapsed_ms;
                request.reported_cost_usd = usage
                    .reported_cost_usd
                    .filter(|cost| cost.is_finite() && *cost >= 0.0);
            }
        }
        if let Err(error) = self.save() {
            *self.failure.lock().unwrap() =
                Some(format!("could not preserve policy accounting: {error:#}"));
        }
    }

    pub(crate) fn incomplete_stage(&self, result: &StageResult) -> Result<()> {
        let mut remaining = result.text.clone();
        if let Some(report) = &result.review {
            remaining.push('\n');
            remaining.push_str(&report.unfinished_work());
        }
        self.ledger.lock().unwrap().unfinished_stage = Some(remaining);
        self.save()
    }

    pub(crate) fn checkpoint_path(&self) -> PathBuf {
        self.directory
            .parent()
            .and_then(Path::parent)
            .expect("policy metadata root")
            .join("last-run.json")
    }

    pub(crate) fn change_elapsed_seconds(&self, change: &str) -> Option<u64> {
        let ledger = self.ledger.lock().unwrap();
        ledger
            .summary_timing
            .elapsed_seconds(change, self.elapsed_ms())
    }

    pub(crate) fn summary_work_started(&self) {
        let mut ledger = self.ledger.lock().unwrap();
        ledger.summary_timing.finished_at_unix_ms = None;
        ledger.summary_timing.finished_active_ms = None;
    }

    pub(crate) fn summary_context(&self, complete: bool) -> Result<crate::run_summary::Context> {
        let active_ms = self.elapsed_ms();
        let mut ledger = self.ledger.lock().unwrap();
        if complete {
            ledger
                .summary_timing
                .finished_at_unix_ms
                .get_or_insert_with(crate::run_summary::now_ms);
            ledger
                .summary_timing
                .finished_active_ms
                .get_or_insert(active_ms);
        }
        let context = crate::run_summary::Context {
            directory: self.directory.clone(),
            timing: ledger.summary_timing.clone(),
            active_ms,
            active_time_has_gap: ledger.active_time_has_gap,
            requests: ledger
                .requests
                .iter()
                .map(|(id, request)| {
                    (
                        id.clone(),
                        crate::run_summary::Request {
                            backend: request.backend.clone(),
                            context: request.context.clone(),
                            elapsed_ms: request.elapsed_ms,
                            outcome: request.outcome.clone(),
                            dispatches: request.dispatches,
                        },
                    )
                })
                .collect(),
        };
        drop(ledger);
        self.save()?;
        Ok(context)
    }

    pub(crate) fn incomplete_review(&self, mut progress: Progress) -> Result<()> {
        self.corpus_review(&progress);
        let mut ledger = self.ledger.lock().unwrap();
        let mut repeat = false;
        if let Some(previous) = &ledger.incomplete_review
            && previous.change == progress.change
        {
            if previous.id == progress.id {
                return Ok(());
            }
            repeat = progress.repeats_partial_round.as_ref() == Some(&previous.id);
            for id in &previous.closed {
                if !progress.closed.contains(id) {
                    progress.closed.push(id.clone());
                }
            }
        }
        ledger.repeated_partial_reviews = if repeat {
            ledger.repeated_partial_reviews.saturating_add(1)
        } else {
            0
        };
        for id in &progress.reopened {
            *ledger.recurrences.entry(id.clone()).or_default() += 1;
        }
        ledger.incomplete_review = Some(progress);
        drop(ledger);
        self.save()
    }

    pub(crate) fn review(&self, mut progress: Progress) -> Result<()> {
        self.corpus_review(&progress);
        let mut ledger = self.ledger.lock().unwrap();
        if ledger.reviews.iter().any(|old| old.id == progress.id) {
            return Ok(());
        }
        ledger.repeated_partial_reviews = 0;
        if let Some(pending) = ledger.incomplete_review.take()
            && pending.change == progress.change
        {
            for id in pending.closed {
                if !progress.closed.contains(&id) {
                    progress.closed.push(id);
                }
            }
        }
        let same_change = ledger
            .reviews
            .last()
            .is_some_and(|previous| previous.change == progress.change);
        if !same_change {
            ledger.no_progress = 0;
            ledger.unassessable = 0;
            ledger.recurrences.clear();
        }
        let comparable =
            progress.structured && ledger.reviews.last().is_some_and(|prior| prior.structured);
        if !comparable {
            ledger.no_progress = 0;
        }
        if progress.verdict == "Retry"
            && same_change
            && !progress.structured
            && ledger.reviews.last().is_some_and(|prior| !prior.structured)
        {
            ledger.unassessable += 1;
        } else {
            ledger.unassessable = 0;
        }
        if progress.verdict == "Retry" && same_change && comparable && progress.closed.is_empty() {
            ledger.no_progress += 1;
        } else if !progress.closed.is_empty() || progress.verdict == "Verified" {
            ledger.no_progress = 0;
        }
        for id in &progress.reopened {
            *ledger.recurrences.entry(id.clone()).or_default() += 1;
        }
        ledger.reviews.push(progress);
        drop(ledger);
        self.save()
    }

    pub(crate) fn verified(&self, milestone: String) -> Result<()> {
        let mut ledger = self.ledger.lock().unwrap();
        ledger.last_verified = Some(milestone);
        ledger.replans_without_progress = 0;
        drop(ledger);
        self.save()
    }

    pub(crate) fn before_replan(&self) -> Result<()> {
        self.check(true)?;
        let mut ledger = self.ledger.lock().unwrap();
        if ledger.replans_without_progress >= ledger.policy.max_replans_without_verified_progress {
            drop(ledger);
            return self.stop("replan_limit", "repeated decomposition has produced no independently verified milestone; reassess the recovery strategy before another rollback");
        }
        ledger.replans_without_progress += 1;
        drop(ledger);
        self.save()
    }

    pub(crate) fn with_preflight_budget<T>(
        &self,
        budget: Duration,
        review: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        *self.preflight_deadline.lock().unwrap() = Some(Instant::now() + budget);
        let result = review().and_then(|result| {
            self.check_preflight_budget()?;
            Ok(result)
        });
        *self.preflight_deadline.lock().unwrap() = None;
        result
    }

    fn check_preflight_budget(&self) -> Result<()> {
        let expired = self
            .preflight_deadline
            .lock()
            .unwrap()
            .is_some_and(|deadline| Instant::now() >= deadline);
        if expired {
            return self.stop(
                "preflight_timeout",
                "contract preflight exceeded its review budget and remains incomplete",
            );
        }
        Ok(())
    }

    #[cfg(test)]
    fn poll(&self) -> Result<()> {
        self.poll_with_ui(&crate::usage::tests::RecordingUi::default())
    }

    pub(crate) fn poll_with_ui(&self, ui: &impl Ui) -> Result<()> {
        self.check(false)?;
        self.corpus.observe(|capture| {
            capture.sample(
                self.check_directory.lock().unwrap().as_deref(),
                self.elapsed_ms(),
            )
        });
        let (limit, grace) = {
            let ledger = self.ledger.lock().unwrap();
            (
                ledger.policy.max_request_seconds,
                ledger.policy.request_progress_grace_seconds,
            )
        };
        let mut active = self.active_request.lock().unwrap();
        let Some(request) = active.as_mut() else {
            return Ok(());
        };
        let elapsed = request.started.elapsed();
        let reassess_at = request
            .progress
            .as_ref()
            .map_or(Duration::from_secs(limit), |p| p.recheck_at)
            .max(request.classifier_deadline.unwrap_or_default());
        let wait_expired = request
            .history
            .as_mut()
            .is_some_and(|h| h.poll_wait_deadlines(elapsed));
        let reassess = wait_expired || elapsed >= reassess_at;
        if let (Some(history), Some(grace)) = (request.history.as_mut(), grace) {
            history.sample(elapsed, Duration::from_secs(grace), reassess);
        }
        if !reassess
            || request
                .classifier_deadline
                .is_some_and(|deadline| elapsed < deadline)
        {
            return Ok(());
        }
        let progress_state = request
            .history
            .as_ref()
            .zip(grace)
            .map(|(history, grace)| history.state(elapsed, Duration::from_secs(grace)));
        if elapsed < Duration::from_secs(limit) {
            // The tool wait ended inside the original request allowance.
            let id = request.id.clone();
            drop(active);
            self.corpus.observe(|capture| {
                capture.decision(
                    "watchdog_reassessment",
                    "continue",
                    serde_json::json!({
                        "reason": "tool_wait_expired_within_request_allowance",
                        "evidence": progress_state,
                        "active_elapsed_known_ms": self.elapsed_ms(),
                    }),
                )
            });
            self.ledger
                .lock()
                .unwrap()
                .requests
                .get_mut(&id)
                .unwrap()
                .watchdog = progress_state;
            return self.save();
        }
        if let Some(grace) = grace
            && request.history.is_some()
            && let Some(stage @ ("Apply" | "Repair")) = request.context.stage.as_deref()
            && let Some(change) = request.context.change.as_deref()
            && let Some(directory) = &request.check_directory
            && let Some(evidence) = crate::checks::progress_evidence(
                directory,
                &request.repo,
                change,
                stage,
                request.dispatched_at,
                grace,
                &request.observed_checks,
            )
        {
            let elapsed = request.started.elapsed();
            let valid_until = elapsed.saturating_add(evidence.valid_for);
            // Notice when an active check finishes or loses its live receipt.
            let recheck_at = if evidence.outcome == "running" {
                valid_until.min(elapsed + Duration::from_secs(grace.min(5)))
            } else {
                valid_until
            };
            let new_evidence = request.progress.as_ref().is_none_or(|previous| {
                previous.receipt.as_ref() != Some(&evidence.receipt)
                    || previous.outcome != evidence.outcome
            });
            request.progress = Some(RequestProgress {
                receipt: Some(evidence.receipt.clone()),
                outcome: evidence.outcome.clone(),
                valid_until,
                recheck_at,
            });
            if !new_evidence {
                return Ok(());
            }
            request.observed_checks.insert(evidence.receipt.clone());
            let id = request.id.clone();
            drop(active);
            {
                let mut ledger = self.ledger.lock().unwrap();
                let request = ledger.requests.get_mut(&id).unwrap();
                request.watchdog = progress_state;
                request.progress_extensions.push(ProgressExtension {
                    receipt: Some(evidence.receipt.clone()),
                    outcome: evidence.outcome,
                    extra_seconds: evidence.valid_for.as_secs(),
                    evidence: None,
                });
            }
            let saved = self.save();
            self.corpus.observe(|capture| {
                capture.checks(self.check_directory.lock().unwrap().as_deref())?;
                capture.decision("watchdog_extension", "continue", serde_json::json!({"receipt":evidence.receipt,"active_elapsed_known_ms":self.elapsed_ms()}))
            });
            return saved;
        }
        if let Some(grace) = grace
            && let Some(history) = request.history.as_ref()
            && let Some(valid_until) = history.allowance(elapsed, Duration::from_secs(grace))
        {
            let changed = request.progress.as_ref().is_none_or(|previous| {
                previous.receipt.is_some() || previous.valid_until != valid_until
            });
            request.progress = Some(RequestProgress {
                receipt: None,
                outcome: "observed_work_or_check".into(),
                valid_until,
                recheck_at: valid_until,
            });
            let id = request.id.clone();
            drop(active);
            {
                let mut ledger = self.ledger.lock().unwrap();
                let request = ledger.requests.get_mut(&id).unwrap();
                request.watchdog = progress_state.clone();
                if changed {
                    request.progress_extensions.push(ProgressExtension {
                        receipt: None,
                        outcome: "observed_work_or_check".into(),
                        extra_seconds: valid_until.saturating_sub(elapsed).as_secs(),
                        evidence: progress_state.clone(),
                    });
                }
            }
            if changed {
                self.save()?;
                self.corpus.observe(|capture| capture.decision("watchdog_reassessment", "continue",
                    serde_json::json!({"evidence":progress_state,"active_elapsed_known_ms":self.elapsed_ms()})));
            }
            return Ok(());
        }
        let extended_check = request
            .progress
            .as_ref()
            .is_some_and(|p| p.receipt.is_some());
        let implementation = request.history.is_some();
        let id = request.id.clone();
        let packet = request
            .classifier_evidence
            .take()
            .map(|evidence| evidence.packet(request, elapsed, limit, progress_state.as_ref()));
        let extended = request.classifier_deadline.is_some();
        let context = request.context.clone();
        let repo = request.repo.clone();
        drop(active);
        let reason = if extended_check {
            "the active model request stopped making check progress; its stage remains incomplete"
        } else if implementation {
            "the active model request has no fresh implementation or check evidence for another reassessment; its stage remains incomplete"
        } else {
            "the active model request exceeded its time allowance; its stage is incomplete and requires diagnosis before another attempt"
        };
        self.ledger
            .lock()
            .unwrap()
            .requests
            .get_mut(&id)
            .unwrap()
            .watchdog = progress_state;
        if let Some(packet) = packet {
            let result = self.classify_timeout(ui, &repo, &context, &packet)?;
            self.check(false)?;
            let extend = self.classifier.mode == crate::cli::TimeoutClassifier::On
                && result.permits_extension();
            let note = result.description(self.classifier.mode);
            self.corpus.observe(|capture| {
                capture.decision(
                    "timeout_classifier",
                    if extend { "extend" } else { "stop" },
                    serde_json::json!({"request_id":id,"assessment":note}),
                )
            });
            if extend {
                let extra = Duration::from_secs(limit.min(900));
                if let Some(request) = self.active_request.lock().unwrap().as_mut() {
                    request.classifier_deadline = Some(elapsed.saturating_add(extra));
                }
                self.ledger
                    .lock()
                    .unwrap()
                    .requests
                    .get_mut(&id)
                    .unwrap()
                    .progress_extensions
                    .push(ProgressExtension {
                        receipt: None,
                        outcome: "timeout_classifier".into(),
                        extra_seconds: extra.as_secs(),
                        evidence: Some(serde_json::json!(note)),
                    });
                ui.warn(&format!(
                    "{note}. Continuing this request for up to {}s.",
                    extra.as_secs()
                ));
                return self.save();
            }
            let hint = if self.classifier.mode == crate::cli::TimeoutClassifier::ReportOnly
                && result.permits_extension()
            {
                " To use the classifier for future timeouts, resume with --resume --timeout-classifier on."
            } else {
                ""
            };
            return self.stop("request_timeout", &format!("{reason}. {note}.{hint}"));
        }
        if extended {
            return self.stop(
                "request_timeout",
                &format!("{reason}. The timeout classifier's one extension has elapsed."),
            );
        }
        self.stop("request_timeout", reason)
    }

    pub(crate) fn remaining_request_time(&self) -> Duration {
        let ledger = self.ledger.lock().unwrap();
        let limit = Duration::from_secs(ledger.policy.max_request_seconds);
        let grace = ledger
            .policy
            .request_progress_grace_seconds
            .map(Duration::from_secs);
        let mut remaining = self
            .active_request
            .lock()
            .unwrap()
            .as_ref()
            .map_or(limit, |request| {
                let elapsed = request.started.elapsed();
                let observed = request
                    .history
                    .as_ref()
                    .zip(grace)
                    .and_then(|(history, grace)| history.allowance(elapsed, grace))
                    .unwrap_or(Duration::ZERO);
                request
                    .progress
                    .as_ref()
                    .filter(|p| p.receipt.is_some())
                    .map_or(limit, |progress| progress.valid_until)
                    .max(observed)
                    .max(request.classifier_deadline.unwrap_or_default())
                    .saturating_sub(elapsed)
            });
        if let Some(limit) = ledger.policy.max_active_seconds {
            remaining = remaining.min(
                Duration::from_secs(limit).saturating_sub(Duration::from_millis(self.elapsed_ms())),
            );
        }
        if let Some(deadline) = *self.preflight_deadline.lock().unwrap() {
            remaining = remaining.min(deadline.saturating_duration_since(Instant::now()));
        }
        remaining
    }

    pub(crate) fn cancellation_unconfirmed(&self, reason: String) {
        let mut ledger = self.ledger.lock().unwrap();
        let pending = ledger
            .requests
            .iter()
            .filter(|(_, request)| request.outcome.is_none())
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for id in pending {
            if !ledger.unresolved.contains(&id) {
                ledger.unresolved.push(id);
            }
        }
        ledger.cancellation_notes.push(reason);
        drop(ledger);
        if let Err(error) = self.save() {
            *self.failure.lock().unwrap() = Some(error.to_string());
        }
    }

    pub(crate) fn finish_stop(&self) -> Result<()> {
        let report: serde_json::Value =
            serde_json::from_slice(&fs::read(self.directory.join("stop.json"))?)?;
        let checkpoint_path = self
            .directory
            .parent()
            .and_then(Path::parent)
            .context("policy metadata root missing")?
            .join("last-run.json");
        let checkpoint: serde_json::Value = serde_json::from_slice(&fs::read(checkpoint_path)?)?;
        {
            let mut ledger = self.ledger.lock().unwrap();
            ledger.next_stage = checkpoint["stage"].as_str().unwrap_or("unknown").to_owned();
            ledger.change = checkpoint["change"].as_str().map(str::to_owned);
        }
        self.stop(
            report["trigger"].as_str().unwrap_or("policy_stop"),
            report["reason"].as_str().unwrap_or("operating-policy stop"),
        )
    }

    fn check(&self, before_request: bool) -> Result<()> {
        self.check_preflight_budget()?;
        if let Some(failure) = self.failure.lock().unwrap().clone() {
            return self.stop("accounting_unavailable", &failure);
        }
        let ledger = self.ledger.lock().unwrap();
        let trigger = if ledger
            .policy
            .max_active_seconds
            .is_some_and(|limit| self.elapsed_ms() >= limit.saturating_mul(1000))
        {
            Some((
                "active_time_limit",
                "the run reached its selected cumulative active-time limit",
            ))
        } else if ledger.repeated_partial_reviews >= ledger.policy.max_no_progress_reviews {
            Some((
                "stalled_incomplete_review",
                "successive verifier sessions returned the same unfinished review coverage and finding scope on unchanged candidate inputs",
            ))
        } else if ledger.no_progress >= ledger.policy.max_no_progress_reviews {
            Some((
                "no_verified_progress",
                "successive repair/review rounds left retained findings unresolved without independent closure evidence",
            ))
        } else if ledger.unassessable >= ledger.policy.max_no_progress_reviews {
            Some((
                "review_evidence_gap",
                "successive repair/review rounds lack structured independent evidence to assess progress; consolidate the review evidence before another product repair",
            ))
        } else if ledger
            .recurrences
            .values()
            .any(|count| *count >= ledger.policy.max_recurring_finding_reviews)
        {
            Some((
                "recurring_findings",
                "independently closed findings repeatedly reopened; the current repair strategy is not dependable",
            ))
        } else if before_request && !ledger.unresolved.is_empty() {
            Some((
                "unresolved_request",
                "a previous runner process ended with an unresolved request; establish that its backend work has stopped before authorizing more work",
            ))
        } else {
            None
        };
        drop(ledger);
        if let Some((kind, reason)) = trigger {
            return self.stop(kind, reason);
        }
        Ok(())
    }

    fn stop<T>(&self, kind: &str, reason: &str) -> Result<T> {
        let ledger = self.ledger.lock().unwrap();
        let known_cost: f64 = ledger
            .requests
            .values()
            .filter_map(|request| request.reported_cost_usd)
            .sum();
        let unknown_cost = ledger
            .requests
            .values()
            .filter(|request| request.reported_cost_usd.is_none())
            .count();
        let latest_review = ledger.incomplete_review.as_ref().or(ledger.reviews.last());
        let open = latest_review
            .map(|review| review.open.clone())
            .unwrap_or_default();
        let action = match kind {
            "stalled_incomplete_review" if !open.is_empty() => {
                "Inspect the retained partial areas and open findings. To send an actionable finding to Repair, use --resume --direction with the finding ID and required correction. Independent Verify must still finish the outstanding coverage after Repair. To continue at Verify, explicitly raise max_no_progress_reviews with --resume --operating-policy PATH."
            }
            "stalled_incomplete_review" => {
                "Inspect the retained partial areas and what remains to examine. To continue at Verify after addressing the review obstacle, explicitly raise max_no_progress_reviews with --resume --operating-policy PATH."
            }
            "preflight_timeout" => {
                "Inspect the preflight session for the unfinished input check. Retry the bounded review once the input or runtime issue is resolved."
            }
            "review_evidence_gap" => {
                "Inspect the retained review records and reporting failure. Establish structured independent findings and closure evidence before another product repair. Missing evidence does not prove the implementation is defective or the work was wasted. Supply the reporting correction with --direction and explicitly increase the review allowance only for a justified bounded resume."
            }
            "no_verified_progress" => {
                "Inspect the retained finding IDs and repair claims. Establish the governing-rule correction and a regression that observes it, or finish independent closure if the implementation already satisfies it. Supply the changed strategy with --direction; explicitly raise the selected review allowance with --operating-policy PATH for a bounded resume."
            }
            "recurring_findings" => {
                "Inspect reopened finding histories and related paths. Correct the shared rule and add a regression that fails on the recurrence. Resume with explicit strategy guidance and a bounded policy change; do not suppress the finding."
            }
            "replan_limit" => {
                "Review the decomposition and preserved candidate before permitting more recovery. Resolve the scope/dependency decision, then explicitly increase the replan allowance if another bounded attempt is justified."
            }
            "unresolved_request" => {
                "Check the recorded backend/session identities and stop or reconcile any outstanding owned work. Use an explicit policy resume acknowledgement only after it is accounted for; do not reset the checkpoint or usage history."
            }
            _ => {
                "Inspect the recorded stage, session, outcomes and partial work. Resolve the provider/protocol, delegation or runtime problem, or provide a justified bounded limit increase with --resume --operating-policy PATH. Preserve the original inputs and acceptance gates."
            }
        };
        let report = serde_json::json!({
            "outcome": "operating-policy-stop", "trigger": kind, "reason": reason,
            "next_stage": ledger.next_stage, "change": ledger.change, "last_verified_milestone": ledger.last_verified,
            "remaining_findings": open, "reviews": ledger.reviews, "policy": ledger.policy,
            "remaining_work": latest_review.map(|review| &review.blocking_details),
            "incomplete_review": ledger.incomplete_review,
            "unfinished_stage": ledger.unfinished_stage,
            "active_elapsed_known_ms": self.elapsed_ms(), "active_time_has_gap": ledger.active_time_has_gap,
            "reported_known_cost_subtotal_usd": known_cost,
            "cost_unknown_attempts": unknown_cost, "requests": ledger.requests,
            "trend": {"no_progress_reviews": ledger.no_progress, "unassessable_review_transitions": ledger.unassessable,
                "repeated_partial_reviews": ledger.repeated_partial_reviews,
                "reopened_finding_rounds": ledger.recurrences,
                "replans_without_verified_progress": ledger.replans_without_progress, "stage_requests": ledger.stage_requests,
                "stage_request_limit": ledger.stage_request_limit()},
            "unresolved_requests": ledger.unresolved, "recommended_next_action": action,
            "cancellation_notes": ledger.cancellation_notes,
            "preserved": "checkpoint, candidate work, protected inputs, findings, check/review logs and recovery baselines",
            "uncertainty": "review classifications and closure are independent reviewer evidence; matching snapshots do not prove a defect pre-existed or that repeated checking was waste",
        });
        write(&self.directory.join("stop.json"), &report)?;
        let details = latest_review
            .map(|review| {
                review
                    .blocking_details
                    .iter()
                    .take(5)
                    .map(|finding| {
                        format!(
                            "{}: {} Sources: {}. Required correction/decision: {}",
                            finding.id,
                            finding.consequence,
                            finding.sources.join(", "),
                            finding.repair
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();
        let pending = ledger
            .incomplete_review
            .as_ref()
            .map(|review| {
                let areas = review
                    .unfinished_areas
                    .iter()
                    .map(|area| {
                        format!(
                            "{} ({:?}): {} Sources: {}. Paths: {}.",
                            area.id,
                            area.status,
                            area.limitations,
                            area.sources.join(", "),
                            area.paths.join(", ")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                format!(
                    "Unfinished independent review: {}\n{areas}\nFull retained evidence: {}",
                    review.summary,
                    review.evidence_path.display()
                )
            })
            .unwrap_or_default();
        let unfinished = ledger.unfinished_stage.as_deref().unwrap_or_default();
        let trend = format!(
            "No-progress rounds: {}/{}; unassessable review transitions: {}/{}; repeated partial reviews: {}/{}; stage requests: {}/{}; replans without independent progress: {}/{}.",
            ledger.no_progress,
            ledger.policy.max_no_progress_reviews,
            ledger.unassessable,
            ledger.policy.max_no_progress_reviews,
            ledger.repeated_partial_reviews,
            ledger.policy.max_no_progress_reviews,
            ledger.stage_requests,
            ledger.stage_request_limit(),
            ledger.replans_without_progress,
            ledger.policy.max_replans_without_verified_progress
        );
        let text = format!(
            "OPERATING POLICY STOP: {reason}\nChange {:?}; next stage {}. Last verified milestone: {}.\nRemaining findings: {}. Known active elapsed: {:.1}s; missing interval: {}. Known reported cost subtotal: ${known_cost:.4}; {unknown_cost} attempt(s) have unknown cost.\n{trend}\n{details}\n{pending}\nUnfinished stage work: {unfinished}\n{action}\nWork and evidence are preserved. Report: {}\nThis is incomplete delivery, not accepted completion or a capacity escalation.",
            ledger.change,
            ledger.next_stage,
            ledger.last_verified.as_deref().unwrap_or("none recorded"),
            open.join(", "),
            self.elapsed_ms() as f64 / 1000.0,
            ledger.active_time_has_gap,
            self.directory.join("stop.json").display()
        );
        fs::write(self.directory.join("stop.txt"), &text)?;
        self.corpus.observe(|capture| {
            capture.decision(kind, "stop", serde_json::json!({
            "reason":reason,"policy":ledger.policy,"active_elapsed_known_ms":self.elapsed_ms(),
            "no_progress_reviews":ledger.no_progress,"stage_requests":ledger.stage_requests
        }))
        });
        Err(PolicyStop(text).into())
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.corpus.close();
        let _ = self.save();
        // A fork may briefly hold a duplicate until exec closes it. End this
        // owner's lock explicitly instead of relying on the final descriptor.
        let _ = self.owner_lock.unlock();
    }
}

fn write(path: &Path, value: &impl Serialize) -> Result<()> {
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, serde_json::to_vec_pretty(value)?).with_context(|| {
        format!(
            "cannot preserve operating-policy evidence {}",
            temporary.display()
        )
    })?;
    fs::rename(temporary, path).with_context(|| {
        format!(
            "cannot finalize operating-policy evidence {}",
            path.display()
        )
    })?;
    Ok(())
}
