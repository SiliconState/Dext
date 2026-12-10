use crate::provider::RequestContract;
use crate::streaming::{ProviderStreamParser, SseDecoder};
use crate::{
    Agent, AgentEvent, Block, Usage, build_compacted_history, millis_u64,
    render_compaction_evidence, sha256_hex_str, summarize_inline,
};
use anyhow::{Context as _, Result, bail};
use futures_util::StreamExt as _;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(crate) fn prefix_digest(prefix: &[crate::Message]) -> Option<String> {
    struct BoundedHash {
        hash: Sha256,
        remaining: usize,
    }
    impl std::io::Write for BoundedHash {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.remaining = self
                .remaining
                .checked_sub(bytes.len())
                .ok_or_else(|| std::io::Error::other("compaction prefix exceeds its byte limit"))?;
            self.hash.update(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = BoundedHash {
        hash: Sha256::new(),
        remaining: 4 * 1024 * 1024,
    };
    serde_json::to_writer(&mut writer, prefix).ok()?;
    Some(
        writer
            .hash
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    )
}

pub(crate) fn background_default() -> bool {
    crate::env_flag_default("DEXT_BACKGROUND_COMPACT", true)
}

pub(crate) fn parse_background_choice(value: &str) -> Result<bool> {
    match value.to_ascii_lowercase().as_str() {
        "on" => Ok(true),
        "off" => Ok(false),
        _ => bail!("background compaction requires on|off"),
    }
}

#[derive(Default)]
pub(crate) struct BackgroundState {
    pub(crate) enabled: bool,
    pub(crate) history_epoch: u64,
    pub(crate) config_epoch: u64,
    pub(crate) job: Option<BackgroundJob>,
    pub(crate) cooldown: Option<Instant>,
    pub(crate) last_prefix: Option<String>,
    pub(crate) retirement_usage_pending: bool,
    pub(crate) next_job: u64,
}

pub(crate) struct BackgroundJob {
    pub(crate) worker: SummaryWorker,
    pub(crate) id: String,
    pub(crate) session: String,
    pub(crate) turn: String,
    pub(crate) history_epoch: u64,
    pub(crate) config_epoch: u64,
    pub(crate) config_digest: String,
    pub(crate) prefix_digest: String,
    pub(crate) split: usize,
    pub(crate) preserved: Vec<crate::Message>,
    pub(crate) before_chars: usize,
    pub(crate) terminal_emitted: bool,
}

pub(crate) enum SummaryTransport {
    Http {
        client: reqwest::Client,
        request: reqwest::Request,
    },
    Acp(crate::agy_acp::AcpSummaryRequest),
}

pub(crate) struct SummaryRequest {
    pub(crate) transport: SummaryTransport,
    pub(crate) contract: RequestContract,
    pub(crate) first_byte: Duration,
    pub(crate) idle: Duration,
    pub(crate) provider: String,
    pub(crate) model: String,
    pub(crate) pricing: crate::UsagePricing,
    pub(crate) pricing_override: bool,
    pub(crate) override_wire_cost: bool,
    pub(crate) input_tokens: u64,
    pub(crate) speculative: bool,
}

#[derive(Default)]
pub(crate) struct SummaryAccounting {
    pub(crate) usage: Usage,
    pub(crate) inflight: Usage,
    pub(crate) inflight_open: bool,
    pub(crate) accounted: bool,
    pub(crate) unknown: bool,
    pub(crate) retries: Vec<(u32, u64, String)>,
}

struct NotifyOnDrop(Arc<tokio::sync::Notify>);

impl Drop for NotifyOnDrop {
    fn drop(&mut self) {
        self.0.notify_waiters();
    }
}

pub(crate) struct SummaryWorker {
    pub(crate) task: tokio::task::JoinHandle<Result<String>>,
    cancel: Arc<AtomicBool>,
    cancel_notify: Arc<tokio::sync::Notify>,
    done: Arc<tokio::sync::Notify>,
    pub(crate) accounting: Arc<Mutex<SummaryAccounting>>,
    pub(crate) started: Instant,
}

impl Drop for SummaryWorker {
    fn drop(&mut self) {
        self.request_cancel();
        self.task.abort();
    }
}

impl SummaryWorker {
    pub(crate) fn request_cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.cancel_notify.notify_waiters();
    }

    #[cfg(test)]
    pub(crate) fn cancellation_requested(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn fixture(
        future: impl std::future::Future<Output = Result<String>> + Send + 'static,
        accounting: SummaryAccounting,
    ) -> Self {
        let done = Arc::new(tokio::sync::Notify::new());
        let guard = NotifyOnDrop(done.clone());
        Self {
            task: tokio::spawn(async move {
                let _guard = guard;
                future.await
            }),
            cancel: Arc::new(AtomicBool::new(false)),
            cancel_notify: Arc::new(tokio::sync::Notify::new()),
            done,
            accounting: Arc::new(Mutex::new(accounting)),
            started: Instant::now(),
        }
    }

    pub(crate) fn spawn(request: SummaryRequest, deadline: Option<Duration>) -> Self {
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_notify = Arc::new(tokio::sync::Notify::new());
        let done = Arc::new(tokio::sync::Notify::new());
        let accounting = Arc::new(Mutex::new(SummaryAccounting::default()));
        let stop = cancel.clone();
        let stop_notify = cancel_notify.clone();
        let done_guard = NotifyOnDrop(done.clone());
        let counts = accounting.clone();
        let task = tokio::spawn(async move {
            let _done_guard = done_guard;
            let compute = request.compute(&counts, &stop, &stop_notify);
            tokio::pin!(compute);
            let timeout = async {
                match deadline {
                    Some(deadline) => tokio::time::sleep(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::pin!(timeout);
            loop {
                let notified = stop_notify.notified();
                if stop.load(Ordering::SeqCst) {
                    counts.lock().unwrap_or_else(|e| e.into_inner()).unknown = true;
                    bail!("summary cancelled");
                }
                tokio::select! {
                    biased;
                    _ = notified => continue,
                    _ = &mut timeout => {
                        counts.lock().unwrap_or_else(|e| e.into_inner()).unknown = true;
                        bail!("summary deadline exceeded");
                    }
                    result = &mut compute => return result,
                }
            }
        });
        Self {
            task,
            cancel,
            cancel_notify,
            done,
            accounting,
            started: Instant::now(),
        }
    }
}

fn summary_rate_limited(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    message.contains("429") || message.contains("rate_limit") || message.contains("rate limit")
}

impl SummaryRequest {
    #[cfg(test)]
    pub(crate) fn http_request(&self) -> &reqwest::Request {
        match &self.transport {
            SummaryTransport::Http { request, .. } => request,
            SummaryTransport::Acp(_) => panic!("expected HTTP summary transport"),
        }
    }

    async fn compute(
        &self,
        accounting: &Mutex<SummaryAccounting>,
        cancel: &AtomicBool,
        cancel_notify: &tokio::sync::Notify,
    ) -> Result<String> {
        for attempt in 1..=crate::MAX_STREAM_ATTEMPTS {
            let result = self.attempt(accounting, cancel, cancel_notify).await;
            match result {
                Ok((text, stop)) => {
                    let incomplete = if self.contract == RequestContract::AcpStdio {
                        match stop.as_deref() {
                            Some("end_turn") => None,
                            Some("max_tokens") => Some("output_token_limit"),
                            Some(reason) => bail!("agy summary ended without completing: {reason}"),
                            None => bail!("agy summary result missing stop reason"),
                        }
                    } else {
                        crate::chatgpt_incomplete_reason(self.contract, stop.as_deref())
                    };
                    if let Some(reason) = incomplete {
                        if reason == "content_filter" || attempt == crate::MAX_STREAM_ATTEMPTS {
                            bail!(
                                "summary response was incomplete ({reason}) after {attempt} attempts"
                            );
                        }
                        accounting
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .retries
                            .push((
                                attempt,
                                0,
                                format!("incomplete summary response ({reason})"),
                            ));
                        continue;
                    }
                    if text.trim().is_empty() {
                        bail!("summary response had no text blocks");
                    }
                    return Ok(text);
                }
                Err(error) => {
                    {
                        let mut accounting = accounting.lock().unwrap_or_else(|e| e.into_inner());
                        accounting.unknown |= accounting.inflight_open;
                    }
                    let message = crate::stream_error_body(&error);
                    let plan = crate::orchestrator::classify_stream_error(&message);
                    // Speculation must not compete with a rate-limited foreground request.
                    if !plan.retry
                        || attempt == crate::MAX_STREAM_ATTEMPTS
                        || (self.speculative && summary_rate_limited(&message))
                    {
                        return Err(error);
                    }
                    let wait = 1u64 << (attempt - 1);
                    accounting
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .retries
                        .push((
                            attempt,
                            wait,
                            format!("{} summary stream error", plan.label()),
                        ));
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                }
            }
        }
        unreachable!()
    }

    fn price(&self, mut usage: Usage) -> Usage {
        if usage.total_tokens() > 0 && (self.override_wire_cost || usage.cost_usd.is_none()) {
            let pricing = crate::openai_long_context_pricing_with_override_state(
                &self.provider,
                &self.model,
                usage,
                self.pricing,
                self.pricing_override,
            );
            let pricing = if self.contract == RequestContract::AnthropicMessages {
                crate::usage::anthropic_long_context_pricing_with_override_state(
                    &self.model,
                    usage,
                    pricing,
                    self.pricing_override,
                )
            } else {
                pricing
            };
            usage.cost_usd = Some(pricing.estimate(usage));
        }
        usage
    }

    fn record_usage(&self, usage: Usage, accounting: &Mutex<SummaryAccounting>) {
        let usage = self.price(usage);
        let mut accounting = accounting.lock().unwrap_or_else(|e| e.into_inner());
        if !accounting.accounted {
            accounting.usage.add(usage);
            accounting.inflight = Usage::default();
            accounting.inflight_open = false;
        }
    }

    fn observe_usage(&self, usage: Usage, accounting: &Mutex<SummaryAccounting>) {
        let usage = self.price(usage);
        let mut accounting = accounting.lock().unwrap_or_else(|e| e.into_inner());
        if !accounting.accounted {
            accounting.inflight = usage;
        }
    }

    async fn attempt(
        &self,
        accounting: &Mutex<SummaryAccounting>,
        cancel: &AtomicBool,
        cancel_notify: &tokio::sync::Notify,
    ) -> Result<(String, Option<String>)> {
        accounting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .inflight_open = true;
        let (client, request) = match &self.transport {
            SummaryTransport::Acp(acp) => {
                let (text, mut usage, stop) =
                    crate::agy_acp::run_acp_summary(acp, cancel, cancel_notify).await?;
                if usage.total_tokens() == 0 {
                    accounting.lock().unwrap_or_else(|e| e.into_inner()).unknown = true;
                }
                let blocks = vec![Block::Text { text: text.clone() }];
                crate::Agent::fill_missing_usage_metrics(&mut usage, self.input_tokens, &blocks);
                self.record_usage(usage, accounting);
                return Ok((text, stop));
            }
            SummaryTransport::Http { client, request } => (client, request),
        };
        let request = request
            .try_clone()
            .ok_or_else(|| anyhow::anyhow!("summary request body is not cloneable"))?;
        let response = tokio::time::timeout(self.first_byte, client.execute(request)).await??;
        let status = response.status();
        if !status.is_success() {
            let text = crate::read_provider_error_body(response, self.idle)
                .await
                .unwrap_or_default();
            bail!("summary {}", crate::http_status_error(status, &text));
        }
        if !self.contract.is_responses() {
            let value = crate::read_provider_json_body(response, self.idle).await?;
            let mut usage = if self.contract == RequestContract::AnthropicMessages {
                Usage::parse(&value["usage"])
            } else {
                let parsed = Usage::parse_openai(&value["usage"]);
                if parsed.total_tokens() > 0 {
                    parsed
                } else {
                    Usage::parse_openai_timings(&value["timings"]).unwrap_or_default()
                }
            };
            if usage.total_tokens() == 0 {
                accounting.lock().unwrap_or_else(|e| e.into_inner()).unknown = true;
            }
            let text = if self.contract == RequestContract::AnthropicMessages {
                value["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|block| {
                        (block["type"] == "text")
                            .then(|| block["text"].as_str())
                            .flatten()
                    })
                    .collect::<String>()
            } else {
                crate::openai_summary_text_from_response(&value)?
            };
            let blocks = vec![Block::Text { text: text.clone() }];
            crate::Agent::fill_missing_usage_metrics(&mut usage, self.input_tokens, &blocks);
            self.record_usage(usage, accounting);
            return Ok((text, None));
        }
        let mut decoder = SseDecoder::new(crate::streaming::sse_event_cap(self.contract));
        let mut parser = ProviderStreamParser::new(self.contract, false);
        let mut stream = response.bytes_stream();
        let mut bytes = 0usize;
        let mut observed = Usage::default();
        let result: Result<_> = async {
            while let Some(chunk) = tokio::time::timeout(self.idle, stream.next()).await? {
                let chunk = chunk?;
                bytes = bytes.saturating_add(chunk.len());
                if bytes > crate::PROVIDER_JSON_BODY_CAP {
                    bail!("summary stream exceeded byte limit");
                }
                for frame in decoder.push(&chunk)? {
                    let parsed = parser.push_frame(frame);
                    observed = parser.known_usage();
                    self.observe_usage(observed, accounting);
                    parsed?;
                }
            }
            for frame in decoder.finish()? {
                let parsed = parser.push_frame(frame);
                observed = parser.known_usage();
                self.observe_usage(observed, accounting);
                parsed?;
            }
            parser.finish()
        }
        .await;
        if result.is_err() {
            self.record_usage(observed, accounting);
            accounting.lock().unwrap_or_else(|e| e.into_inner()).unknown = true;
        }
        let parsed = result?;
        let mut usage = parsed.usage;
        if usage.total_tokens() == 0 {
            accounting.lock().unwrap_or_else(|e| e.into_inner()).unknown = true;
        }
        crate::Agent::fill_missing_usage_metrics(&mut usage, self.input_tokens, &parsed.blocks);
        self.record_usage(usage, accounting);
        let text = parsed
            .blocks
            .into_iter()
            .filter_map(|block| match block {
                Block::Text { text } | Block::PartialStream { text } => Some(text),
                _ => None,
            })
            .collect::<String>();
        Ok((text, parsed.stop_reason))
    }
}

impl Agent {
    pub(crate) fn emit_background_compaction_setting(&mut self) {
        self.sink.emit(AgentEvent::BackgroundCompactionSetting {
            enabled: self.background.enabled,
        });
    }

    pub(crate) fn background_compaction_status(&self) -> String {
        let state = if self.background.enabled { "on" } else { "off" };
        let suspended = if self.background.enabled && self.budget_cap.is_some() {
            "; speculation suspended by budget"
        } else if self.background.enabled && !self.hooks.pre_request.is_empty() {
            "; speculation suspended by pre-request hooks"
        } else {
            ""
        };
        format!("background compaction: {state}{suspended}; regular compaction remains available")
    }

    pub(crate) fn apply_background_compaction_override(
        &mut self,
        choice: Option<bool>,
    ) -> Result<()> {
        if let Some(enabled) = choice {
            self.background.enabled = enabled;
            if self.session_enabled {
                self.save_latest_session()
                    .context("persisting startup background compaction setting")?;
            }
        }
        Ok(())
    }

    pub(crate) async fn configure_background_compaction(
        &mut self,
        choice: Option<bool>,
    ) -> Result<String> {
        if let Some(enabled) = choice {
            let previous = self.background.enabled;
            self.background.enabled = enabled;
            if !enabled {
                self.background.history_epoch = self.background.history_epoch.wrapping_add(1);
                self.background.config_epoch = self.background.config_epoch.wrapping_add(1);
                if self.background.job.is_some() {
                    self.background.cooldown = Some(Instant::now());
                }
                self.settle_background("disabled").await;
                self.background.retirement_usage_pending = self.session_enabled;
            } else if !previous {
                self.background.last_prefix = None;
            }
            if self.session_enabled
                && let Err(error) = self.save_latest_session()
            {
                // Never leave newly enabled speculation active after a failed setting save.
                self.background.enabled = previous && enabled;
                return Err(anyhow::anyhow!(
                    self.privacy
                        .redact_text(&format!(
                            "persisting background compaction setting: {error:#}"
                        ))
                        .text
                ));
            }
            self.background.retirement_usage_pending = false;
        }
        self.emit_background_compaction_setting();
        Ok(self.background_compaction_status())
    }

    pub(crate) fn history_pairs_closed(history: &[crate::Message]) -> bool {
        let mut uses = std::collections::HashMap::new();
        let mut results = std::collections::HashMap::new();
        for block in history.iter().flat_map(|message| &message.content) {
            match block {
                Block::ToolUse { id, .. } => *uses.entry(id).or_insert(0usize) += 1,
                Block::ToolResult { tool_use_id, .. } => {
                    *results.entry(tool_use_id).or_insert(0usize) += 1
                }
                _ => {}
            }
        }
        uses == results
    }

    pub(crate) fn background_config_digest(&self) -> String {
        sha256_hex_str(&json!({
            "route": self.provider_route_identity(), "root": self.sandbox_root,
            "background_compact": self.background.enabled,
            "model": self.compact_summary_model(), "context": self.context_mode,
            "effort": self.thinking_effort, "reasoning": self.reasoning_mode,
            "privacy": self.privacy.mode_label(), "threshold": self.active_compact_threshold_chars(),
            "budget": self.budget_cap, "approval": self.approval_profile,
            "sandbox": self.sandbox_profile,
        }).to_string())
    }

    pub(crate) fn background_event(
        &mut self,
        job: &BackgroundJob,
        phase: &str,
        reason: &str,
        wait_ms: u64,
        after_chars: Option<usize>,
    ) {
        let known = {
            let accounting = job
                .worker
                .accounting
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            !(accounting.unknown || accounting.inflight_open)
        };
        self.sink.emit(AgentEvent::BackgroundCompaction {
            version: 1,
            session_id: job.session.clone(),
            session_epoch: job.history_epoch,
            job_id: job.id.clone(),
            origin_turn_id: job.turn.clone(),
            phase: phase.into(),
            blocking: phase == "waiting",
            reason: reason.into(),
            elapsed_ms: millis_u64(job.worker.started.elapsed()),
            wait_ms,
            before_chars: job.before_chars,
            after_chars,
            usage_known: known,
        });
        self.append_latest_log("background_compaction", &format!("job={} phase={phase} reason={reason} elapsed_ms={} wait_ms={wait_ms} before={} after={after_chars:?}", job.id, millis_u64(job.worker.started.elapsed()), job.before_chars));
    }

    pub(crate) fn account_background(&mut self, job: &BackgroundJob) {
        let accounting = job
            .worker
            .accounting
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut accounting = accounting;
        if accounting.accounted {
            return;
        }
        if !job.worker.task.is_finished() {
            accounting.unknown = true;
        }
        let mut known = accounting.usage;
        known.add(accounting.inflight);
        accounting.accounted = true;
        self.session_usage.add(known);
        self.sink.emit(AgentEvent::UsageUpdate {
            turn: Usage::default(),
            session: self.session_usage,
        });
        if accounting.unknown || accounting.inflight_open {
            self.append_latest_log("summary_usage_unknown", &job.id);
        }
    }

    pub(crate) fn invalidate_background(&mut self, reason: &str) {
        if self.background.job.is_some() {
            self.append_latest_log("background_invalidate", reason);
        }
        self.background.history_epoch = self.background.history_epoch.wrapping_add(1);
        self.background.config_epoch = self.background.config_epoch.wrapping_add(1);
        if let Some(mut job) = self.background.job.take() {
            job.worker.request_cancel();
            job.worker.task.abort();
            if !job.terminal_emitted {
                self.background_event(&job, "cancelled", reason, 0, None);
                job.terminal_emitted = true;
            }
            self.background.job = Some(job);
            self.background.cooldown = Some(std::time::Instant::now());
        }
    }

    pub(crate) fn retire_background_session(&mut self, reason: &str) -> Result<()> {
        self.invalidate_background(reason);
        if let Some(job) = self.background.job.take() {
            self.account_background(&job);
            self.background.retirement_usage_pending = self.session_enabled;
        }
        if self.background.retirement_usage_pending {
            self.save_latest_session()
                .context("persisting retired summary usage before session change")?;
            self.background.retirement_usage_pending = false;
        }
        self.background.last_prefix = None;
        Ok(())
    }

    pub(crate) async fn settle_background(&mut self, reason: &str) {
        if let Some(mut job) = self.background.job.take() {
            job.worker.request_cancel();
            if tokio::time::timeout(std::time::Duration::from_millis(100), &mut job.worker.task)
                .await
                .is_err()
            {
                job.worker.task.abort();
                let _ = (&mut job.worker.task).await;
            }
            self.account_background(&job);
            if !job.terminal_emitted {
                self.background_event(&job, "cancelled", reason, 0, None);
            }
        }
    }

    pub(crate) async fn background_wakeup(&self) {
        let Some(job) = self.background.job.as_ref() else {
            std::future::pending::<()>().await;
            return;
        };
        loop {
            let done = job.worker.done.notified();
            if job.worker.task.is_finished() || self.interrupt.load(Ordering::SeqCst) {
                return;
            }
            tokio::select! {
                biased;
                _ = done => return,
                _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
            }
        }
    }

    pub(crate) fn background_eligible(&self, job: &BackgroundJob) -> bool {
        self.background.enabled
            && job.session == self.session_id
            && job.history_epoch == self.background.history_epoch
            && job.config_epoch == self.background.config_epoch
            && job.config_digest == self.background_config_digest()
            && self.history.len() >= job.split
            && prefix_digest(&self.history[..job.split])
                .is_some_and(|digest| digest == job.prefix_digest)
            && Self::compact_split_is_pair_safe(&self.history, job.split)
    }

    pub(crate) async fn service_background(&mut self, wait: bool) -> bool {
        let Some(mut job) = self.background.job.take() else {
            return false;
        };
        let interrupted = self.interrupt.load(Ordering::SeqCst);
        if interrupted || !self.background_eligible(&job) {
            // Consume the idle interrupt before yielding. A later interrupt must not be cleared here.
            if !wait && interrupted {
                self.interrupt.store(false, Ordering::SeqCst);
            }
            job.worker.request_cancel();
            let _ =
                tokio::time::timeout(std::time::Duration::from_millis(100), &mut job.worker.task)
                    .await;
            if !job.worker.task.is_finished() {
                job.worker.task.abort();
                let _ = (&mut job.worker.task).await;
            }
            self.account_background(&job);
            if !job.terminal_emitted {
                self.background_event(&job, "discarded", "invalidated", 0, None);
            }
            self.background.cooldown = Some(std::time::Instant::now());
            return false;
        }
        if !wait && !job.worker.task.is_finished() {
            self.background.job = Some(job);
            return false;
        }
        let waiting = std::time::Instant::now();
        if wait && !job.worker.task.is_finished() {
            self.background_event(&job, "waiting", "headroom", 0, None);
        }
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(25));
        let deadline = tokio::time::sleep(std::time::Duration::from_secs(10));
        tokio::pin!(deadline);
        let result = loop {
            if self.interrupt.load(Ordering::SeqCst) {
                job.worker.request_cancel();
                if tokio::time::timeout(std::time::Duration::from_millis(100), &mut job.worker.task)
                    .await
                    .is_err()
                {
                    job.worker.task.abort();
                    let _ = (&mut job.worker.task).await;
                }
                break Err(anyhow::anyhow!("summary wait interrupted"));
            }
            tokio::select! {
                result = &mut job.worker.task => break result.map_err(anyhow::Error::from).and_then(|value| value),
                _ = &mut deadline => { job.worker.task.abort(); let _ = (&mut job.worker.task).await; break Err(anyhow::anyhow!("headroom wait timed out")); }
                _ = tick.tick() => {}
            }
        };
        self.account_background(&job);
        let wait_ms = if wait {
            millis_u64(waiting.elapsed())
        } else {
            0
        };
        self.background.cooldown = Some(std::time::Instant::now());
        let summary = match result {
            Ok(summary) => self.privacy.redact_text(&summary).text,
            Err(error) => {
                self.background_event(
                    &job,
                    "failed",
                    &summarize_inline(&self.privacy.redact_text(&error.to_string()).text, 160),
                    wait_ms,
                    None,
                );
                return false;
            }
        };
        self.background_event(&job, "ready", "computed", wait_ms, None);
        if !self.background_eligible(&job) || self.interrupt.load(Ordering::SeqCst) {
            self.background_event(&job, "discarded", "stale", wait_ms, None);
            return false;
        }
        let candidate =
            build_compacted_history(&summary, job.preserved.clone(), &self.history[job.split..]);
        let chars = self.history_chars_for(&candidate);
        if chars >= self.history_chars() || !Self::history_pairs_closed(&candidate) {
            self.background_event(&job, "discarded", "not_useful_or_unpaired", wait_ms, None);
            return false;
        }
        let before = self.history.len();
        let old = std::mem::replace(&mut self.history, candidate);
        if self.session_enabled
            && let Err(error) = self.save_session_to_path(&self.latest_session_path)
        {
            self.history = old;
            self.background_event(
                &job,
                "failed",
                &format!(
                    "persist: {}",
                    summarize_inline(&self.privacy.redact_text(&error.to_string()).text, 120)
                ),
                wait_ms,
                None,
            );
            return false;
        }
        self.reset_agy_session();
        self.background.history_epoch = self.background.history_epoch.wrapping_add(1);
        self.sink.emit(AgentEvent::HistoryContextUpdated {
            chars: self.history_chars(),
            tokens: Some(self.estimated_context_tokens_from_history()),
        });
        self.sink.emit(AgentEvent::CompactEnd {
            before,
            after: self.history.len(),
            summary: summary.clone(),
            job_id: Some(job.id.clone()),
            background: true,
        });
        self.background_event(
            &job,
            "applied",
            "installed",
            wait_ms,
            Some(self.history_chars()),
        );
        self.post_compact_hooks(&summary);
        true
    }

    pub(crate) fn start_background(&mut self, turn: &str) -> Result<()> {
        let threshold = self.active_compact_threshold_chars();
        if !self.background.enabled
            || self.background.job.is_some()
            || !self.hooks.pre_request.is_empty()
            || self.interrupt.load(Ordering::SeqCst)
            || self.history_chars() < threshold.saturating_mul(4) / 5
            || self.history_chars() >= threshold
            || self
                .background
                .cooldown
                .is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(30))
            || self.budget_cap.is_some()
        {
            return Ok(());
        }
        let Some(split) = self.find_compact_split() else {
            return Ok(());
        };
        if !Self::history_pairs_closed(&self.history[..split]) {
            return Ok(());
        }
        let Some(prefix_digest) = prefix_digest(&self.history[..split]) else {
            return Ok(());
        };
        if self.background.last_prefix.as_ref() == Some(&prefix_digest) {
            return Ok(());
        }
        let (input, preserved) = self.split_compaction_inputs(&self.history[..split]);
        if input.is_empty() {
            return Ok(());
        }
        let evidence = render_compaction_evidence(
            &self.history[..split],
            &self.work_ledger,
            &self.provider_health,
        );
        let mut request = self.prepare_summary_request(&input, &evidence)?;
        request.speculative = true;
        self.background.next_job = self.background.next_job.wrapping_add(1);
        let job = BackgroundJob {
            worker: SummaryWorker::spawn(request, Some(std::time::Duration::from_secs(60))),
            id: format!(
                "bg-{}-{}-{}",
                self.session_id, self.background.history_epoch, self.background.next_job
            ),
            session: self.session_id.clone(),
            turn: turn.into(),
            history_epoch: self.background.history_epoch,
            config_epoch: self.background.config_epoch,
            config_digest: self.background_config_digest(),
            prefix_digest: prefix_digest.clone(),
            split,
            preserved,
            before_chars: self.history_chars(),
            terminal_emitted: false,
        };
        self.background.last_prefix = Some(prefix_digest);
        self.background_event(&job, "running", "soft_threshold", 0, None);
        self.background.job = Some(job);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loopback_request(
        responses: Vec<(u16, String)>,
    ) -> (SummaryRequest, std::thread::JoinHandle<()>) {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 1024];
                while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                    let count = stream.read(&mut buffer).unwrap();
                    assert!(count > 0);
                    request.extend_from_slice(&buffer[..count]);
                }
                write!(stream, "HTTP/1.1 {status} Fixture\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        let client = reqwest::Client::new();
        let request = client.get(format!("http://{address}")).build().unwrap();
        (
            SummaryRequest {
                transport: SummaryTransport::Http { client, request },
                contract: RequestContract::OpenAiResponses,
                first_byte: Duration::from_secs(5),
                idle: Duration::from_secs(5),
                provider: "test".into(),
                model: "test-model".into(),
                pricing: crate::UsagePricing::default(),
                pricing_override: false,
                override_wire_cost: false,
                input_tokens: 1,
                speculative: false,
            },
            server,
        )
    }

    #[tokio::test]
    async fn failed_attempt_keeps_unknown_billing_after_successful_retry() {
        let body = concat!(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"summary\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":5,\"output_tokens\":4}}}\n\n"
        );
        let (request, server) = loopback_request(vec![
            (503, "upstream temporarily unavailable".into()),
            (200, body.into()),
        ]);
        let accounting = Mutex::new(SummaryAccounting::default());
        let cancel = AtomicBool::new(false);
        let notify = tokio::sync::Notify::new();
        assert_eq!(
            request
                .compute(&accounting, &cancel, &notify)
                .await
                .unwrap(),
            "summary"
        );
        let accounting = accounting.lock().unwrap();
        assert_eq!(accounting.usage.input, 5);
        assert_eq!(accounting.usage.output, 4);
        assert!(!accounting.inflight_open);
        assert!(
            accounting.unknown,
            "a successful retry cannot prove earlier billing"
        );
        assert_eq!(accounting.retries.len(), 1);
        server.join().unwrap();
    }

    #[tokio::test]
    async fn malformed_terminal_preserves_usage_decoded_before_validation_failure() {
        let body = "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{}],\"usage\":{\"input_tokens\":17,\"output_tokens\":9}}}\n\n";
        let (request, server) = loopback_request(vec![(200, body.into())]);
        let accounting = Mutex::new(SummaryAccounting::default());
        let cancel = AtomicBool::new(false);
        let notify = tokio::sync::Notify::new();
        assert!(
            request
                .attempt(&accounting, &cancel, &notify)
                .await
                .is_err()
        );
        let accounting = accounting.lock().unwrap();
        assert_eq!(accounting.usage.input, 17);
        assert_eq!(accounting.usage.output, 9);
        assert!(accounting.unknown);
        assert!(!accounting.inflight_open);
        server.join().unwrap();
    }

    #[test]
    fn model_review_summary_pricing_applies_haiku_tier_per_request() {
        let (mut request, server) = loopback_request(Vec::new());
        server.join().unwrap();
        request.contract = RequestContract::AnthropicMessages;
        request.provider = "anthropic".to_string();
        request.model = "claude-haiku-5-5".to_string();
        request.pricing = crate::usage::anthropic_pricing(&request.model).unwrap();
        request.override_wire_cost = true;
        for (tokens, multiplier) in [(100_000, 1.0), (100_001, 5.0)] {
            let usage = Usage {
                cache_read: tokens,
                output: 1000,
                ..Usage::default()
            };
            let expected = request.pricing.estimate(usage) * multiplier;
            assert!((request.price(usage).cost_usd.unwrap() - expected).abs() < 1e-12);
            request.pricing_override = true;
            assert_eq!(
                request.price(usage).cost_usd,
                Some(request.pricing.estimate(usage))
            );
            request.pricing_override = false;
        }
        request.contract = RequestContract::OpenAiChatCompletions;
        let usage = Usage {
            input: 100_001,
            ..Usage::default()
        };
        assert_eq!(
            request.price(usage).cost_usd,
            Some(request.pricing.estimate(usage))
        );
    }

    #[tokio::test]
    async fn model_review_summary_worker_prices_haiku_attempts_before_aggregating() {
        let response = |input, cached| {
            json!({
            "content": [{"type": "text", "text": "summary"}],
            "usage": {"input_tokens": input, "cache_read_input_tokens": cached, "output_tokens": 1000},
        }).to_string()
        };
        let (mut request, server) = loopback_request(vec![
            (200, response(20_000, 40_000)),
            (200, response(20_000, 40_000)),
            (200, response(60_000, 40_001)),
        ]);
        request.contract = RequestContract::AnthropicMessages;
        request.provider = "anthropic".to_string();
        request.model = "claude-haiku-5-5".to_string();
        request.pricing = crate::usage::anthropic_pricing(&request.model).unwrap();
        request.override_wire_cost = true;
        let accounting = Mutex::new(SummaryAccounting::default());
        let cancel = AtomicBool::new(false);
        let notify = tokio::sync::Notify::new();
        let mut expected = 0.0;
        for (input, cache_read, multiplier) in [
            (20_000, 40_000, 1.0),
            (20_000, 40_000, 1.0),
            (60_000, 40_001, 5.0),
        ] {
            assert_eq!(
                request
                    .attempt(&accounting, &cancel, &notify)
                    .await
                    .unwrap()
                    .0,
                "summary"
            );
            expected += request.pricing.estimate(Usage {
                input,
                cache_read,
                output: 1000,
                ..Usage::default()
            }) * multiplier;
            let accounting = accounting.lock().unwrap();
            assert!((accounting.usage.cost_usd.unwrap() - expected).abs() < 1e-12);
            assert!(!accounting.inflight_open);
        }
        server.join().unwrap();
    }

    #[test]
    fn speculative_rate_limit_detection_covers_http_and_stream_errors() {
        for message in ["HTTP 429", "RATE_LIMIT_EXCEEDED", "rate limit reached"] {
            assert!(summary_rate_limited(message));
        }
        assert!(!summary_rate_limited("server_error"));
    }
}
